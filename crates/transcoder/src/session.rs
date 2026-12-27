//! Transcode session lifecycle — a tokio port of `server/services/iptvRemux.ts`.
//!
//! A [`Session`] owns one ffmpeg child (`tokio::process::Command` with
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

/// Serving a pre-encoded title as a session (see the module's own docs). A
/// child module so it can build a [`Session`]; the logic lives with the rest
/// of the feature under `preencode/`.
#[path = "preencode/session_hook.rs"]
mod preencode_hook;
mod publication;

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
/// the one-shot extraction at start (see [`SessionManager::spawn_session_subtitles`]),
/// served by the same `{segment}` asset route as the segments, and loaded by the
/// player as a `<track>`. Passes [`is_safe_segment_name`] (alnum + `.`).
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
    /// An extraction for this session is still running.
    pending: std::sync::atomic::AtomicBool,
}

impl SessionSubs {
    fn ready(&self) -> Vec<Offer> {
        let ready = self.ready.lock().unwrap_or_else(|e| e.into_inner()).clone();
        crate::subs::offer::in_household_order(ready)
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

/// A file's entry in `image_reads`, removed however its reading ends.
struct ImageRead {
    reads: Arc<std::sync::Mutex<std::collections::HashSet<String>>>,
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
    /// can decode (see [`is_vaapi_hw_decodable`]). `None` → software decode.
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
    /// (which AVKit renders as a live stream). See [`crate::vod_manifest`].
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
    /// [`SessionManager::spawn_session_subtitles`]); the language/forced flags
    /// are kept on the session so native manifests can advertise the rendition
    /// (see [`SessionManager::native_master`]).
    pub subtitle: Option<SidecarSubtitle>,
    /// EVERY text subtitle stream of the source (probe order). All of them are
    /// offered: from the subtitle cache before `start` returns when the file
    /// was prepared before, else by one detached extraction pass (see
    /// [`SessionManager::spawn_session_subtitles`]). `subtitle` above stays
    /// the single track older clients are told about.
    pub subtitle_tracks: Vec<TextStream>,
    /// Source audio tracks (from the file probe, in probe order) — the metadata
    /// the native master needs to NAME/tag each alternate-audio rendition. The
    /// plan's `extra_audio` carries only indices/ops; the language + title come
    /// from here (see [`SessionManager::spawn_audio_renditions`] and
    /// [`audio_renditions`]). Empty for a single-audio title or the web path.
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
    image_reads: Arc<std::sync::Mutex<std::collections::HashSet<String>>>,
    /// When a viewer without a session last asked for a file's tracks.
    image_asked: Arc<std::sync::Mutex<HashMap<String, std::time::Instant>>>,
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
            image_reads: Arc::new(std::sync::Mutex::new(std::collections::HashSet::new())),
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
    /// bounded). Consumed by [`run_keyframe_warmer`] to prioritize the show the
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
    /// off. Paths are compared lexically (see [`path_within_roots`]).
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

    /// Spawn one ffmpeg child for a session directory. Shared by `start` and the
    /// supervisor respawn path so the argument vector is computed identically.
    /// The child's stderr is drained into `tracing::warn` (tagged by session id)
    /// on a detached task so a full pipe buffer never stalls ffmpeg — mirroring
    /// `proc.stderr.on('data', …)` in iptvRemux.ts.
    #[allow(clippy::too_many_arguments)]
    async fn spawn_child(
        &self,
        session_id: &str,
        opts_input: &str,
        plan: &TranscodePlan,
        dir: &PathBuf,
        start_secs: u64,
        keyframe_secs: Option<f64>,
        fill_missing_ts: bool,
        source_codec: Option<&str>,
        source_profile: Option<&str>,
        source_odd_size: bool,
        start_millis: u32,
        source_avg_kbps: Option<u32>,
        client_max_kbps: Option<u32>,
        media_kind: &str,
        start_number: u64,
        hls_secs: Option<f64>,
    ) -> Result<Child, StartError> {
        let dir_str = dir.to_string_lossy();
        // Full-hardware VAAPI decode is gated on: the resolved encoder being
        // VAAPI, the boot probe having confirmed the VPP+encode chain
        // (`vaapi_hw_decode`), the SOURCE codec being one the iGPU can decode
        // — `-hwaccel_output_format vaapi` hard-fails with no software fallback
        // on an undecodable codec/profile (e.g. MPEG-4/DivX or H.264 High 10) —
        // and the plan being a video re-encode without subtitle burn-in. The
        // shared helper is also what the CPU-cap accounting keys on, so they
        // cannot drift.
        let hw_decode = self.uses_full_hw_pipeline(plan, source_codec, source_profile);
        let mut args = ffmpeg_args_for(&ArgSpec {
            plan,
            input: opts_input,
            session_dir: &dir_str,
            start_secs,
            keyframe_secs,
            fill_missing_ts,
            encoder: self.encoder,
            hw_decode,
            source_codec,
            media_kind,
            start_number,
            source_avg_kbps,
            client_max_kbps,
            source_odd_size,
            start_millis,
        });
        if let Some(hls_secs) = hls_secs {
            crate::args::set_hls_time(&mut args, hls_secs);
        }
        let mut cmd = match launch::command(Tool::Ffmpeg, &self.ffmpeg_bin, &args) {
            Ok(cmd) => cmd,
            Err(e) => {
                tracing::warn!(error = %e, "ffmpeg pass not started");
                return Err(StartError::Spawn(e.to_string()));
            }
        };
        cmd.current_dir(dir)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        let mut child = spawn_retrying_etxtbsy(&mut cmd)
            .await
            .map_err(|e| StartError::Spawn(e.to_string()))?;

        if let Some(stderr) = child.stderr.take() {
            let converts_dv = matches!(
                plan,
                TranscodePlan::Transcode {
                    video: crate::plan::VideoOp::EncodeDolbyVision { .. },
                    ..
                }
            );
            let id = session_id.to_string();
            let tail = Arc::new(StderrTail::default());
            let child_tail = tail.clone();
            let reader = tokio::spawn(async move {
                use tokio::io::{AsyncBufReadExt, BufReader};
                let mut lines = BufReader::new(stderr).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let trimmed = line.trim();
                    if !trimmed.is_empty() {
                        tracing::warn!(session = %id, "ffmpeg: {trimmed}");
                        child_tail.note(trimmed);
                        if converts_dv && vulkan_init_failed(trimmed) {
                            child_tail.missing_vulkan.store(true, Ordering::Relaxed);
                        }
                    }
                }
            });
            // Replaces the previous child's entry: the verdict the supervisor
            // reads belongs to this child alone.
            self.stderr_watch
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(session_id.to_string(), StderrWatch { reader, tail });
        }
        Ok(child)
    }

    /// Put the session's subtitle tracks in place, without ever making `start`
    /// wait for ffmpeg.
    ///
    /// * The file was prepared before (a manifest in [`crate::subcache`]):
    ///   every offered track is written into the session dir NOW, so each
    ///   exists before `start` returns and the native master can advertise it
    ///   from 0:00.
    /// * Otherwise ONE detached extraction writes all the text streams in a
    ///   single niced ffmpeg pass (the container is demuxed once), publishes
    ///   each track as it lands and stores the manifest for the next play. It
    ///   is a separate process from the live transcode, started and reaped by
    ///   its own task: a slow or failed pass only means the title plays
    ///   without selectable subtitles for now.
    ///
    /// Every file is written to a `.partial` sibling and renamed, so a track
    /// either is complete or 404s. That matters twice: the asset route stamps
    /// these `immutable`, so a half-written file would stay half-written in
    /// the player's cache; and AVPlayer will not start an item while a
    /// rendition it selected is unavailable (The Polar Express, 2026-11-22:
    /// 42 s extraction, never started), so the master lists a track only once
    /// its file exists (see `advertisable_subtitles`).
    ///
    /// `legacy` is the one track older clients are told about; its cues are
    /// also published under the original `subtitles.vtt` name.
    async fn spawn_session_subtitles(
        &self,
        session_id: &str,
        input: &str,
        dir: &std::path::Path,
        legacy: Option<&SidecarSubtitle>,
        streams: &[TextStream],
    ) -> Arc<SessionSubs> {
        let subs = Arc::new(SessionSubs::default());
        let mut streams = streams.to_vec();
        // A caller that only names the single track still gets it.
        if let Some(l) = legacy
            && !streams.iter().any(|s| s.index == l.source_index)
        {
            streams.push(TextStream {
                index: l.source_index,
                language: l.language.clone(),
                title: None,
                forced: l.forced,
                sdh: false,
            });
        }
        let legacy_key = legacy.map(|l| crate::subs::embedded::key(l.source_index));
        let cache_root = self.tmp_root.join(crate::subcache::SUBCACHE_DIRNAME);
        let source = PathBuf::from(input);

        let cached = crate::subcache::load_manifest(&cache_root, &source).await;
        if let Some(manifest) = &cached {
            for track in manifest.offered() {
                if crate::subs::offer::is_valid_key(&track.key)
                    && publish_file(dir, &track_file_name(&track.key), track.vtt.as_bytes()).await
                {
                    subs.add(Offer::of(track));
                }
            }
            // The single-track file keeps its old contract: published whenever
            // the stream was extracted, even with no cue in it.
            if let Some(track) = manifest.tracks.iter().find(|t| {
                Some(&t.key) == legacy_key.as_ref()
                    && !t.vtt.is_empty()
                    && t.sync.offered(&t.source)
            }) {
                publish_file(dir, SIDECAR_SUBTITLE_NAME, track.vtt.as_bytes()).await;
            }
            // Prepared, or at least every stream already had its quick pass.
            let covered = streams
                .iter()
                .all(|s| manifest.tracks.iter().any(|t| t.key == s.key()));
            if manifest.complete || covered {
                tracing::debug!(session = %session_id, tracks = subs.ready().len(), "subtitles served from cache");
                return subs;
            }
            // Only what is missing: a stream that never converts must not have
            // the others read again on every play.
            streams.retain(|s| !manifest.tracks.iter().any(|t| t.key == s.key()));
        } else if let Some(l) = legacy
            && let Some(vtt) = crate::subcache::load(&cache_root, &source, l.source_index).await
        {
            // An entry from before whole manifests were cached: that one track
            // is available now; the pass below adds the rest.
            let stream = streams.iter().find(|s| s.index == l.source_index);
            if publish_file(dir, SIDECAR_SUBTITLE_NAME, vtt.as_bytes()).await
                && let Some(stream) = stream
            {
                let track = crate::subs::embedded::track_from_vtt(stream, vtt);
                if track.offered()
                    && publish_file(dir, &track_file_name(&track.key), track.vtt.as_bytes()).await
                {
                    subs.add(Offer::of(&track));
                }
            }
        }

        // Nothing to extract. Checked only after the cache: a file without a
        // text stream can still have prepared tracks (read from images, from a
        // file beside it, or transcribed).
        if streams.is_empty() {
            return subs;
        }

        // One output per stream. The single-track file is ffmpeg's LAST output
        // and keeps its `subtitles.vtt.partial` name.
        streams.sort_by_key(|s| Some(s.key()) == legacy_key);
        let outputs: Vec<(i64, PathBuf)> = streams
            .iter()
            .map(|s| {
                let name = if Some(s.key()) == legacy_key {
                    SIDECAR_SUBTITLE_NAME.to_string()
                } else {
                    track_file_name(&s.key())
                };
                (s.index, dir.join(format!("{name}.partial")))
            })
            .collect();
        let made_from = crate::subcache::source_identity(&source).await;
        subs.pending.store(true, Ordering::Release);
        let guard = PendingGuard(subs.clone());
        let ffmpeg_bin = self.ffmpeg_bin.clone();
        let input = input.to_string();
        let dir = dir.to_path_buf();
        let id = session_id.to_string();
        let shared = subs.clone();
        let task = tokio::spawn(async move {
            let _guard = guard;
            let done =
                crate::subs::embedded::extract_outputs(&ffmpeg_bin, &input, &outputs, &dir, None)
                    .await;
            let mut tracks = Vec::with_capacity(streams.len());
            let mut offers = Vec::with_capacity(streams.len());
            for ((stream, (_, partial)), ok) in streams.iter().zip(&outputs).zip(done) {
                let document = match ok {
                    true => tokio::fs::read_to_string(partial).await.ok(),
                    false => None,
                };
                let Some(document) = document else {
                    let _ = tokio::fs::remove_file(partial).await;
                    tracks.push((stream.index, crate::subs::embedded::failed_track(stream)));
                    continue;
                };
                let track = crate::subs::embedded::track_from_vtt(stream, document);
                let is_legacy = Some(&track.key) == legacy_key.as_ref();
                // Atomic publish: the complete file becomes visible in one
                // rename. A failed rename leaves the `.partial` behind (never
                // served), so the worst case is "no subtitles", never a
                // truncated track.
                let published = if is_legacy {
                    tokio::fs::rename(partial, dir.join(SIDECAR_SUBTITLE_NAME))
                        .await
                        .is_ok()
                        && (!track.offered()
                            || publish_file(
                                &dir,
                                &track_file_name(&track.key),
                                track.vtt.as_bytes(),
                            )
                            .await)
                } else if track.offered() {
                    tokio::fs::rename(partial, dir.join(track_file_name(&track.key)))
                        .await
                        .is_ok()
                } else {
                    let _ = tokio::fs::remove_file(partial).await;
                    false
                };
                if published && track.offered() {
                    offers.push((stream.index, Offer::of(&track)));
                }
                if !published && (is_legacy || track.offered()) {
                    tracing::warn!(session = %id, key = %track.key, "subtitle track extracted but could not be published");
                }
                tracks.push((stream.index, track));
            }
            // Listed and cached in the container's stream order, whatever
            // order ffmpeg was given the outputs in.
            offers.sort_by_key(|(index, _)| *index);
            tracks.sort_by_key(|(index, _)| *index);
            for (_, offer) in offers {
                shared.add(offer);
            }
            let tracks = tracks.into_iter().map(|(_, track)| track).collect();
            let tracks = crate::subs::embedded::converted(tracks);
            tracing::debug!(session = %id, tracks = shared.ready().len(), "subtitle tracks extracted");
            // Keep the cues so the next play of this file has them before the
            // player reads the master. Never replaces a completed manifest.
            let Some(made_from) = made_from else {
                return;
            };
            crate::subcache::merge_manifest(
                &cache_root,
                &source,
                crate::subs::Manifest {
                    tracks,
                    complete: false,
                    rule: 0,
                },
                made_from,
            )
            .await;
        });
        self.track_sidecar(session_id, task);
        subs
    }

    /// Identity key for grant coalescing: a new grant matching a live session's
    /// (owner, device, media kind/id, sub, source path) is the same logical
    /// playback — the same title the same principal is already streaming on
    /// the same device — regardless of resume offset. The offset decides
    /// reuse-vs-supersede inside [`start`].
    ///
    /// [`start`]: SessionManager::start
    fn coalesce_key(opts: &StartOpts) -> String {
        // \u{1} (SOH) cannot appear in a filesystem path or these id fields, so
        // it is an unambiguous, collision-free field separator.
        format!(
            "{}\u{1}{}\u{1}{}\u{1}{}\u{1}{}\u{1}{}",
            opts.owner.as_deref().unwrap_or(""),
            // Devices start side by side: no one waits at another's gate.
            opts.device.as_deref().unwrap_or(""),
            opts.media_kind,
            opts.media_id,
            opts.sub,
            opts.input_path,
        )
    }

    /// Find a live session for the same coalesce identity as `opts`. Returns its
    /// id and whether it is the SAME playback — same resume offset, plan and
    /// bitrate cap (`true` → a duplicate to reuse; `false` → a stale session at
    /// another offset, or one built for other options, to supersede).
    /// Only heartbeat-fresh sessions (within the idle window) qualify, so we
    /// never hand back one the sweeper is about to reap.
    async fn find_owner_title_session(&self, opts: &StartOpts) -> Option<(SessionId, bool)> {
        let now = now_secs();
        let sessions = self.sessions.lock().await;
        sessions.iter().find_map(|(id, s)| {
            let same_title = s.info_kind == opts.media_kind
                && s.info_id == opts.media_id
                && s.sub == opts.sub
                && s.owner.as_deref() == opts.owner.as_deref()
                // Another device's session is neither joined nor superseded.
                && s.device == opts.device
                && s.input_path == opts.input_path
                // Its last holder has left: it is being torn down.
                && s.holders > 0
                && now.saturating_sub(s.last_seen) <= IDLE_TIMEOUT.as_secs();
            same_title.then(|| {
                let same_playback = s.requested_start_secs == opts.start_secs
                    && s.plan == opts.plan
                    && s.client_max_kbps == opts.client_max_kbps;
                (id.clone(), same_playback)
            })
        })
    }

    /// Start a session. Acquires a concurrency permit (mapping a cap hit to
    /// [`StartError::Busy`] → 503 transcoder_busy), creates the tmpdir, spawns
    /// ffmpeg, and registers the session. Returns the session id.
    ///
    /// Duplicate / rapid-retry grants are COALESCED: a per-identity gate
    /// serializes same-title starts, and inside it a grant that matches a live
    /// session at the same resume offset reuses that session (no second slot),
    /// while one at a DIFFERENT offset supersedes the stale session (stops it so
    /// its slot frees) before starting fresh. This is what turns a re-tap of a
    /// still-draining CPU-capped title from a 503 into instant playback.
    ///
    /// All of this is within ONE device (`StartOpts::device`). A grant from
    /// another device of the account neither reuses nor supersedes: it starts
    /// a session of its own, and when no slot is free it is refused with
    /// [`StartError::Busy`] while the first device plays on. Grants that name
    /// no device share among themselves.
    ///
    /// Each grant that reuses a session is one more HOLDER of it, because a
    /// retry cannot be told from a second player (a second browser of the
    /// account names no device): both are handed the same id, and a stop from
    /// one must not end playback on the other (see [`release`](Self::release)).
    pub async fn start(&self, opts: StartOpts) -> Result<SessionId, StartError> {
        self.start_grant(opts, false, None).await
    }

    pub(crate) async fn start_grant(
        &self,
        opts: StartOpts,
        force_reencode: bool,
        deadline: Option<tokio::time::Instant>,
    ) -> Result<SessionId, StartError> {
        // Defense-in-depth path confinement (§ audit 1-3). When media roots are
        // configured, the source path MUST lexically resolve (incl. `..`) under
        // one of them. principal_layer already gates WHO may call grant; this
        // bounds WHAT ffmpeg may be pointed at even for an authorized caller, so
        // a crafted source_path cannot read arbitrary container files. Checked
        // before acquiring a permit so a rejected request consumes no slot.
        if !self.is_source_path_allowed(&opts.input_path) {
            return Err(StartError::Forbidden(opts.input_path.clone()));
        }

        // Remember this title's directory so the keyframe warmer prioritizes it
        // (and its sibling episodes — a season folder) over the rest of the
        // library. Makes the NEXT episode of what you're watching a VOD scrubber
        // instead of a "live"/stalling EVENT playlist.
        if let Some(parent) = std::path::Path::new(&opts.input_path).parent() {
            self.note_hot_dir(parent.to_path_buf()).await;
        }

        // Grant coalescing / supersede (CPU-cap relief). Acquire the per-identity
        // gate FIRST so two SIMULTANEOUS grants for the same title can't both
        // race past the cap: the second blocks here until the first has
        // registered its session, then coalesces onto it below.
        let gate = {
            let mut gates = self.start_gates.lock().await;
            gates
                .entry(Self::coalesce_key(&opts))
                .or_insert_with(|| Arc::new(Mutex::new(())))
                .clone()
        };
        let _gate = match deadline {
            Some(until) => tokio::time::timeout_at(until, gate.lock())
                .await
                .map_err(|_| StartError::PlanningTimeout)?,
            None => gate.lock().await,
        };
        if deadline.is_some_and(|d| tokio::time::Instant::now() >= d) {
            return Err(StartError::PlanningTimeout);
        }

        match self.find_owner_title_session(&opts).await {
            // Same title, offset and options → duplicate/retry: reuse the live session.
            // The client gets the same manifest and we burn no second (scarce,
            // CPU-capped) slot — the fix for the "temporarily unavailable" 503 a
            // re-tap of a still-draining title produced.
            Some((existing, true)) => {
                // A session stopped since the lookup is not joined: the grant
                // starts a fresh one below.
                if let Some(holders) = self.join(&existing).await {
                    tracing::info!(
                        session = %existing,
                        media_kind = %opts.media_kind,
                        media_id = opts.media_id,
                        holders,
                        "coalescing duplicate grant onto live session (no new slot)"
                    );
                    return Ok(existing);
                }
            }
            // Same title, DIFFERENT offset or options → the prior session is stale
            // (the user re-opened at a new resume point or changed Quality, or another
            // client needs another plan; its abandoned client otherwise
            // lingers until the 30s idle reap). Stop it so its slot frees for the
            // fresh start instead of the new grant 503ing against the single CPU
            // slot the dead session still pins.
            Some((stale, false)) => {
                tracing::info!(
                    session = %stale,
                    media_kind = %opts.media_kind,
                    media_id = opts.media_id,
                    "superseding stale same-title session at a new resume offset"
                );
                self.stop(&stale).await;
            }
            None => {}
        }

        // Pre-encoded hit: the title is already on disk under the exact argv
        // this session would run, so serve it — no ffmpeg, and no permit, so a
        // full house can never refuse it. `None` (feature off, or any miss)
        // falls through to the live path below unchanged.
        // A decode recovery requests new bytes. Its H.264/AAC plan also
        // supersedes the failed copy in the identity check above.
        if !force_reencode && let Some(session_id) = self.try_start_preencoded(&opts).await {
            return Ok(session_id);
        }

        // A stored result or a verified DV copy needs no conversion. Only
        // the live DV plan requires libplacebo, including on the CPU path.
        if matches!(
            opts.plan,
            TranscodePlan::Transcode {
                video: crate::plan::VideoOp::EncodeDolbyVision { .. },
                ..
            }
        ) {
            let limit = tokio::time::Instant::now() + Duration::from_secs(2);
            let until = deadline.map_or(limit, |d| d.min(limit));
            if !tokio::time::timeout_at(until, self.dolby_vision_available())
                .await
                .map_err(|_| StartError::PlanningTimeout)?
            {
                return Err(StartError::DolbyVisionUnsupported);
            }
        }
        if deadline.is_some_and(|d| tokio::time::Instant::now() >= d) {
            return Err(StartError::PlanningTimeout);
        }

        // Charge the stricter CPU cap for every session that does REAL work on
        // the CPU. Two rules, both load-based (not encoder-family-based):
        //
        // * A copy-remux (most local titles — they transcode only because the
        //   container/audio isn't browser-safe) uses ~no CPU regardless of
        //   encoder, so it counts against the global cap alone. Without this,
        //   a box with no HW encoder throttled the household to ONE stream and
        //   a second title 503'd.
        // * A video re-encode charges the CPU cap UNLESS it runs the full-HW
        //   VAAPI pipeline (GPU decode + VPP + encode). Keying on the encoder
        //   family alone under-counted: a VAAPI-encode session whose
        //   decode/tone-map/scale run in software (probe failed, source codec or
        //   profile not HW-safe, subtitle burn) still hammers the CPU — a 4K HDR
        //   software decode+tonemap saturates cores even though `-c:v` is
        //   h264_vaapi.
        let cpu_charge = opts.plan.reencodes_video()
            && !self.uses_full_hw_pipeline(
                &opts.plan,
                opts.source_codec.as_deref(),
                opts.source_profile.as_deref(),
            );
        let permit = self
            .limiter
            .try_acquire(cpu_charge)
            .map_err(StartError::Busy)?;

        let now = now_secs();
        let session_id = format!(
            "tx:{}:{}:{}:{}-{}",
            sanitize(&opts.media_kind),
            opts.media_id,
            sanitize(&opts.sub),
            now,
            START_SEQ.fetch_add(1, Ordering::Relaxed),
        );
        // Defensive same-key handling: the sequence suffix makes a collision
        // unreachable, but if one ever appears anyway, fully stop (kill + reap
        // + dir removal) the previous session BEFORE creating the dir — two
        // encoders must never share a session dir.
        if self.sessions.lock().await.contains_key(&session_id) {
            tracing::warn!(session = %session_id, "session id collision; stopping previous session");
            self.stop(&session_id).await;
        }
        let dir = self.tmp_root.join(sanitize(&session_id));
        tokio::fs::create_dir_all(&dir)
            .await
            .map_err(|e| StartError::Io(e.to_string()))?;

        if let Some(room) = opts.plan.room() {
            let wav = dir.join(crate::args::ROOM_IMPULSES_NAME);
            tokio::fs::write(wav, room.impulse_wav())
                .await
                .map_err(|e| StartError::Io(e.to_string()))?;
        }

        // Subtitles (best-effort): cached tracks are written now; anything
        // else comes from ONE detached, niced ffmpeg pass that is not the live
        // stream's process, so it can never hold a video segment open (the
        // stall that killed inline extraction). `start` never waits on it.
        let subs = self
            .spawn_session_subtitles(
                &session_id,
                &opts.input_path,
                &dir,
                opts.subtitle.as_ref(),
                &opts.subtitle_tracks,
            )
            .await;

        // Trick-play thumbnails (TRANSCODER_TRICKPLAY, default ON since S5):
        // a detached one-shot samples the source into tiny all-keyframe segments
        // for AVPlayer's scrubbing preview. Re-encode only — the synthesized VOD
        // media playlist + uniform keyframe grid is what makes the master's
        // rendition coherent (a copy-remux session has no encoder to add one
        // cheaply). See [`crate::trickplay`].
        if crate::trickplay::enabled() && opts.plan.reencodes_video() {
            self.spawn_trickplay_thumbs(&session_id, &opts.input_path, &dir);
        }

        // Alternate-audio renditions (experimental; TRANSCODER_ALT_AUDIO, default
        // OFF): for each EXTRA audio track the plan selected, a detached one-shot
        // segments that track into its own `audio_{n}.m3u8` rendition beside the
        // segments — the URI the native master advertises. The primary stays
        // muxed in-band, so the main stream is untouched; a failed pass just
        // drops that one language from the picker. Native + multi-track only
        // (empty `extra_audio` otherwise). See [`crate::trickplay`].
        // Skip the passes entirely on a resumed session: the from-0 renditions
        // would not align with the -ss video variant's re-stamped PTS, so the
        // native master suppresses the group (alt_audio_advertisable) and the
        // segments would just be wasted CPU on the NAS.
        if crate::trickplay::alt_audio_enabled()
            && alt_audio_advertisable(opts.start_secs)
            && let TranscodePlan::Transcode { extra_audio, .. } = &opts.plan
        {
            self.spawn_audio_renditions(&session_id, &opts.input_path, &dir, extra_audio);
        }

        // Native full-timeline VOD alignment (see `grid_start`); off the grid,
        // a raw `-ss` + start_number 0 matching the on-disk (EVENT) fallback.
        let grid = self
            .grid_start(
                &opts.plan,
                &opts.input_path,
                opts.duration_secs,
                opts.start_secs,
            )
            .await;
        let (eff_start, eff_start_number, keyframe_secs, hls_secs) =
            grid.as_ref().map_or((opts.start_secs, 0, None, None), |g| {
                (g.secs, g.number, g.keyframe_secs, g.hls_secs)
            });

        let child = self
            .spawn_child(
                &session_id,
                &opts.input_path,
                &opts.plan,
                &dir,
                eff_start,
                keyframe_secs,
                false,
                opts.source_codec.as_deref(),
                opts.source_profile.as_deref(),
                opts.source_odd_size,
                0,
                opts.source_avg_kbps,
                opts.client_max_kbps,
                &opts.media_kind,
                eff_start_number,
                hls_secs,
            )
            .await
            .inspect_err(|_| self.abort_sidecars(&session_id))?;

        // Alternate-audio renditions for an `alt_audio` (hls.js) client: ONE
        // detached pass segments every extra track, seeked to the same `eff`
        // and stamped with the same ts offset as the main child, so hls.js
        // lines them up with the video even on a resumed session. Best-effort
        // like the passes above: a failure leaves only the in-band primary.
        if let TranscodePlan::Transcode { alt_audio, .. } = &opts.plan
            && !alt_audio.is_empty()
        {
            let args = crate::trickplay::audio_renditions_args(
                &opts.input_path,
                &dir.to_string_lossy(),
                alt_audio,
                crate::args::input_seek(eff_start, 0, keyframe_secs),
                crate::args::ALT_AUDIO_TS_OFFSET_SECS,
            );
            self.spawn_one_shot(&session_id, &dir, args, "web audio rendition");
        }

        let (ctl_tx, ctl_rx) = mpsc::unbounded_channel();
        let session = Session {
            info_kind: opts.media_kind,
            info_id: opts.media_id,
            sub: opts.sub,
            dir,
            started_at: now,
            last_seen: now,
            start_secs: eff_start,
            requested_start_secs: opts.start_secs,
            holders: 1,
            crash_junctions: Vec::new(),
            whole_title_playlist_served: false,
            finished: false,
            max_served_segment: None,
            announced: Default::default(),
            tolerant: false,
            repair_resume_secs: None,
            start_millis: 0,
            keyframe_secs,
            hls_secs,
            playlist_start_secs: None,
            backfill_segment: None,
            on_grid: grid.is_some(),
            start_number: eff_start_number,
            fill_missing_ts: false,
            restart_refused: false,
            restarts: 0,
            ctl: ctl_tx,
            _permit: Some(permit),
            preencoded: None,
            plan: opts.plan,
            input_path: opts.input_path,
            source_codec: opts.source_codec,
            source_profile: opts.source_profile,
            source_odd_size: opts.source_odd_size,
            source_hdr: opts.source_hdr,
            hdr_variant: Arc::default(),
            source_avg_kbps: opts.source_avg_kbps,
            client_max_kbps: opts.client_max_kbps,
            duration_secs: opts.duration_secs,
            owner: opts.owner,
            device: opts.device,
            subtitle: opts.subtitle,
            subs,
            audio_tracks: opts.audio_tracks,
        };

        self.sessions
            .lock()
            .await
            .insert(session_id.clone(), session);
        self.spawn_supervisor(session_id.clone(), child, ctl_rx);
        Ok(session_id)
    }

    /// Count a grant coalesced onto session `id` as one more holder and return
    /// how many hold it now. `None` when the session is gone, or its last
    /// holder has left and it is being torn down. The grant is also a sign of
    /// life, so the idle reap does not take the session before the new
    /// client's first request.
    async fn join(&self, id: &str) -> Option<u32> {
        let mut sessions = self.sessions.lock().await;
        let s = sessions.get_mut(id).filter(|s| s.holders > 0)?;
        s.holders += 1;
        s.last_seen = now_secs();
        Some(s.holders)
    }

    /// Push a session's last heartbeat `secs` into the past.
    #[cfg(test)]
    pub(crate) async fn age_for_test(&self, id: &str, secs: u64) {
        if let Some(s) = self.sessions.lock().await.get_mut(id) {
            s.last_seen = s.last_seen.saturating_sub(secs);
        }
    }

    /// Refresh a session's heartbeat. Returns `false` for an unknown id so the
    /// route can answer 404 — a client whose session was reaped must be able
    /// to detect the death instead of heart-beating a ghost forever.
    pub async fn heartbeat(&self, id: &str) -> bool {
        match self.sessions.lock().await.get_mut(id) {
            Some(s) => {
                s.last_seen = now_secs();
                true
            }
            None => false,
        }
    }

    /// The owner (verified principal sub) of a session. Outer `None` = no such
    /// session; `Some(None)` = the session exists but was created without a
    /// verified principal (Off/log posture).
    pub async fn session_owner(&self, id: &str) -> Option<Option<String>> {
        self.sessions.lock().await.get(id).map(|s| s.owner.clone())
    }

    /// The Dolby Vision record a session's copied video carries, if any.
    pub(crate) async fn copied_dolby_vision(&self, id: &str) -> Option<crate::dovi::DoviP8> {
        let guard = self.sessions.lock().await;
        guard.get(id)?.plan.copied_dolby_vision()
    }

    /// Seek: ask the supervisor to kill the current ffmpeg and respawn it with
    /// a new `-ss` offset (ffmpeg can't seek a live HLS encode in place). The
    /// supervisor — the sole owner of the Child — performs the kill, the dir
    /// clear, and the respawn, so the old process is provably dead before the
    /// new one writes into the dir (the old map-side `child.take()` found
    /// `None` in steady state and left the first ffmpeg racing the second).
    /// Returns `false` for an unknown session or a failed respawn.
    /// Where playback from `start_secs` begins on the native VOD manifest's
    /// ABSOLUTE segment grid: `(spawn secs, first segment number)`, so the
    /// synthesized [0,total] manifest references on-disk files one-for-one and
    /// AVPlayer's scrubber shows true position / full duration (`#EXT-X-START`
    /// carries the resume point).
    ///
    /// RE-ENCODE: `-force_key_frames` puts cuts on a clean grid, so quantize the
    /// seek DOWN to the segment grid and number it `⌊start/seg⌋`; playback is at
    /// most one segment early — imperceptible.
    ///
    /// COPY-remux: segments are cut at the source's RAGGED keyframes. The same
    /// `vod_manifest::copy_grid` the manifest uses maps the offset to
    /// (start_idx, base) on the full-title cut grid; we spawn `-ss base` +
    /// `-start_number start_idx` so the suffix segments land at their absolute
    /// slots, with the `-hls_time` that makes them the segments the manifest
    /// lists. `base` is a fractional keyframe PTS; stored truncated it would
    /// re-derive a SMALLER index (the helper picks the largest bound <= start),
    /// so the session keeps its CEIL — it sits in [base, next_bound) and
    /// round-trips to the same start_idx. ffmpeg is NOT given that: `-ss` with
    /// a stream copy starts on some keyframe before the seek point, often a
    /// GOP before `base`, so the spawn gets `base` itself (`keyframe_secs`) and
    /// the argv makes the copy start exactly there (see
    /// `args::COPY_SEEK_BACKOFF_SECS`), which is what the suffix list assumes.
    /// Needs a keyframe-cache HIT and a known duration (the manifest path needs
    /// both too); otherwise `None`: there is no grid, and the caller numbers
    /// freely against the on-disk (EVENT) playlist.
    async fn grid_start(
        &self,
        plan: &TranscodePlan,
        input: &str,
        duration_secs: Option<i64>,
        start_secs: u64,
    ) -> Option<GridStart> {
        if start_secs == 0 {
            return Some(GridStart {
                secs: 0,
                number: 0,
                keyframe_secs: None,
                hls_secs: None,
            });
        }
        if plan.reencodes_video() {
            let n = start_secs / u64::from(crate::args::HLS_SEGMENT_SECS);
            return Some(GridStart {
                secs: n * u64::from(crate::args::HLS_SEGMENT_SECS),
                number: n,
                keyframe_secs: None,
                hls_secs: None,
            });
        }
        let total = duration_secs.filter(|d| *d > 0)? as f64;
        let kf = crate::keyframes::load(&self.cache_root, std::path::Path::new(input))
            .await
            .filter(|kf| !kf.is_empty())?;
        let grid = crate::vod_manifest::copy_grid(&kf, total, start_secs);
        let base = grid.starts[grid.first as usize];
        Some(
            self.copy_grid_start(input, grid.first, base, grid.hls_secs)
                .await,
        )
    }

    /// A copy that starts with segment `number`, on the keyframe at `base`.
    async fn copy_grid_start(
        &self,
        input: &str,
        number: u64,
        base: f64,
        hls_secs: f64,
    ) -> GridStart {
        // Segment 0 starts with the file, not on a keyframe to seek to; and a
        // file stamped before zero keeps the whole-second seek.
        let exact = number > 0
            && crate::keyframes::exact_seek_trusted(&self.cache_root, std::path::Path::new(input))
                .await;
        GridStart {
            secs: base.ceil() as u64,
            number,
            keyframe_secs: exact.then_some(base),
            hls_secs: off_default_hls_secs(hls_secs),
        }
    }

    /// Where a copy-remux restarts to write segment `index` of the playlist
    /// made for `playlist_start` (a backfill). Not [`grid_start`](Self::grid_start)
    /// from the segment's whole second: two segments can start within one
    /// second, and after the resume point the playlist's segments need not be
    /// the full-title ones (see `vod_manifest::copy_grid`). `None` without the
    /// keyframe map or the duration, or past the last segment.
    async fn backfill_start(
        &self,
        input: &str,
        duration_secs: Option<i64>,
        playlist_start: u64,
        index: u64,
    ) -> Option<GridStart> {
        let total = duration_secs.filter(|d| *d > 0)? as f64;
        let kf = crate::keyframes::load(&self.cache_root, std::path::Path::new(input)).await?;
        let (base, hls_secs) =
            crate::vod_manifest::copy_segment_root(&kf, total, playlist_start, index)?;
        Some(self.copy_grid_start(input, index, base, hls_secs).await)
    }

    /// Title time, in seconds, of the first frame a session plays. A resume
    /// starts up to a segment before the offset the grant asked for (see
    /// [`grid_start`](Self::grid_start)), and a client that puts whole-title
    /// subtitles on the session's timeline needs the real one. `None` when it
    /// is not known: a copy-remux that does not seek to an exact keyframe begins
    /// at whichever one precedes the offset, and a crash moved the recorded start past
    /// what the playlist still begins with.
    pub async fn media_start_secs(&self, id: &str) -> Option<f64> {
        if let Some(start) = self.preencoded_start_secs(id).await {
            return Some(start);
        }
        let sessions = self.sessions.lock().await;
        let s = sessions.get(id).filter(|s| s.crash_junctions.is_empty())?;
        if s.start_secs == 0 || s.plan.reencodes_video() {
            return Some(s.start_secs as f64);
        }
        s.keyframe_secs
    }

    /// Produce a segment a native client asks for that the running encoder will
    /// never write: one before its first segment (a scrub back past the resume
    /// point) or far past its frontier (a jump ahead). The synthesized manifest
    /// lists the whole title, so these are legitimate requests; restart the
    /// encoder on that segment. Returns whether a backfill started.
    pub async fn backfill(&self, id: &str, index: u64) -> bool {
        let Some((dir, first, plan, input, duration, playlist_start)) =
            self.sessions.lock().await.get(id).and_then(|s| {
                s.on_grid.then(|| {
                    (
                        s.dir.clone(),
                        s.start_number,
                        s.plan.clone(),
                        s.input_path.clone(),
                        s.duration_secs,
                        s.playlist_start_secs.unwrap_or(s.start_secs),
                    )
                })
            })
        else {
            return false;
        };
        let frontier = max_segment_index(&dir)
            .await
            .map_or(first, |m| m.max(first));
        if index >= first && index <= frontier + BACKFILL_AHEAD_SEGMENTS {
            return false;
        }
        // A copy-remux restarts on the keyframe the CLIENT's playlist starts
        // the segment on (see backfill_start); the lookup here only refuses a
        // segment that playlist does not have.
        let copy = !plan.reencodes_video();
        if copy
            && self
                .backfill_start(&input, duration, playlist_start, index)
                .await
                .is_none()
        {
            return false;
        }
        if !self.backfilling.lock().await.insert(id.to_string()) {
            return false; // another request's backfill is already re-encoding
        }
        tracing::info!(session = %id, segment = index, "backfilling a segment off the encoder's range");
        let started = if copy {
            self.restart(id, |s| s.backfill_segment = Some(index)).await
        } else {
            self.seek(id, index * u64::from(crate::args::HLS_SEGMENT_SECS))
                .await
        };
        self.backfilling.lock().await.remove(id);
        started
    }

    pub async fn seek(&self, id: &str, to_secs: u64) -> bool {
        if let Some(done) = self.preencoded_seek(id, to_secs).await {
            return done;
        }
        self.restart(id, |s| {
            s.start_secs = to_secs;
            // The client asked for another timeline and reads its playlist again.
            s.playlist_start_secs = None;
            s.backfill_segment = None;
        })
        .await
    }

    /// Have the supervisor restart the session's ffmpeg once `change` has said
    /// where (see [`respawn`](Self::respawn)); whether the new child started.
    async fn restart(&self, id: &str, change: impl FnOnce(&mut Session)) -> bool {
        let ctl = {
            let mut guard = self.sessions.lock().await;
            let Some(s) = guard.get_mut(id) else {
                return false;
            };
            change(s);
            s.last_seen = now_secs();
            s.ctl.clone()
        };
        // Send + await OUTSIDE the map lock: the supervisor takes the lock to
        // snapshot respawn params, so holding it here would deadlock.
        let (ack_tx, ack_rx) = oneshot::channel();
        if ctl.send(SessionCmd::Restart { ack: ack_tx }).is_err() {
            return false; // supervisor already exited (session torn down)
        }
        matches!(
            tokio::time::timeout(CTL_ACK_TIMEOUT, ack_rx).await,
            Ok(Ok(true))
        )
    }

    fn track_sidecar(&self, session_id: &str, task: tokio::task::JoinHandle<()>) {
        let mut tasks = self.sidecar_tasks.lock().unwrap_or_else(|e| e.into_inner());
        tasks
            .entry(session_id.to_string())
            .or_default()
            .push(task.abort_handle());
    }

    /// Wait briefly for this child's stderr reader to finish. Without a
    /// conclusive diagnosis keep the normal bounded restart behavior.
    async fn child_failure(&self, id: &str) -> ChildFailure {
        let watch = self
            .stderr_watch
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(id);
        let Some(StderrWatch { reader, tail }) = watch else {
            return ChildFailure::Other;
        };
        match tokio::time::timeout(STDERR_DRAIN_TIMEOUT, reader).await {
            Ok(Ok(())) if tail.missing_vulkan.load(Ordering::Relaxed) => {
                ChildFailure::MissingVulkan
            }
            Ok(Ok(())) if tail.died_of_damage() => ChildFailure::Damage,
            _ => ChildFailure::Other,
        }
    }

    fn abort_sidecars(&self, session_id: &str) {
        self.stderr_watch
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(session_id);
        let tasks = self
            .sidecar_tasks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(session_id);
        for task in tasks.into_iter().flatten() {
            task.abort();
        }
    }

    /// A client's stop: give up ONE holder of the session, and tear it down
    /// (see [`stop`](Self::stop)) only when that was the last. Identical grants
    /// share a session (see [`start`](Self::start)), so two players the
    /// principal does not tell apart hold the same id; stopping it outright
    /// when one closed its player ended the film on the other. A session with
    /// a single holder is torn down at once, so its slot frees as before. A
    /// holder that never stops is not waited for: the idle reap ends the
    /// session once nobody heartbeats or pulls from it. Idempotent for an
    /// unknown id.
    pub async fn release(&self, id: &str) {
        {
            let mut sessions = self.sessions.lock().await;
            if let Some(s) = sessions.get_mut(id) {
                s.holders = s.holders.saturating_sub(1);
                if s.holders > 0 {
                    tracing::info!(
                        session = %id,
                        holders = s.holders,
                        "a holder stopped; the session stays for the others"
                    );
                    return;
                }
            }
        }
        self.stop(id).await;
    }

    /// Stop and remove a session whatever its holders (a supersede, the idle
    /// reap, an admin): SIGTERM, then SIGKILL after a grace period, then
    /// remove the tmpdir. Idempotent. Mirrors `stopRemuxSession`.
    pub async fn stop(&self, id: &str) {
        self.abort_sidecars(id);
        let removed = self.sessions.lock().await.remove(id);
        let Some(s) = removed else { return };
        // Ask the supervisor (sole Child owner) to kill the real ffmpeg and
        // confirm it is dead BEFORE removing the dir — removing first would let
        // a still-running encoder recreate segments (or pin tmpfs space via its
        // open fds). A send/recv failure means the supervisor already exited,
        // i.e. the process is already reaped.
        let (ack_tx, ack_rx) = oneshot::channel();
        if s.ctl.send(SessionCmd::Shutdown { ack: ack_tx }).is_ok() {
            let _ = tokio::time::timeout(CTL_ACK_TIMEOUT, ack_rx).await;
        }
        remove_dir_logged(&s.dir, id, "stop").await;
        // Permit drops with `s` here, freeing the concurrency slot.
    }

    /// Inventory of live sessions (§4.5 phase 7).
    pub async fn list(&self) -> Vec<SessionInfo> {
        self.sessions
            .lock()
            .await
            .iter()
            .map(|(id, s)| s.info(id))
            .collect()
    }

    /// The session's on-disk media playlist as it may be SERVED: with
    /// `#EXT-X-ENDLIST` only once the main child has finished the title.
    ///
    /// An ffmpeg that dies mid-title (a damaged packet, any crash) still
    /// closes its playlist with `#EXT-X-ENDLIST` on the way out. Until the
    /// supervisor has seen the exit and repaired or respawned, that is what
    /// is on disk, and a client that reads it takes the film for finished at
    /// the point of the crash: hls.js stops re-reading the playlist for good.
    /// The window is short on an idle box and seconds long on a loaded one.
    /// So the end marker is withheld until the title really has ended; a
    /// client that reads the playlist a moment too early just reads it again.
    ///
    /// `None` = unknown session; `Some(Err)` = the playlist is not written yet.
    pub async fn media_playlist(&self, id: &str) -> Option<std::io::Result<Vec<u8>>> {
        let (path, finished, copy) = {
            let guard = self.sessions.lock().await;
            let s = guard.get(id)?;
            let copy = (!s.finished && s.repairable_copy() && !s.whole_title_playlist_served)
                .then(|| (s.announced.clone(), s.start_number, s.max_served_segment));
            (s.manifest_path(), s.finished, copy)
        };
        if let Some((announced, first, fetched)) = copy {
            let mut last = announced.lock().await;
            return Some(
                tokio::fs::read_to_string(path)
                    .await
                    .and_then(|text| publication::copy_view(text, first, fetched, &mut last)),
            );
        }
        Some(tokio::fs::read(&path).await.map(|bytes| {
            if finished {
                bytes
            } else {
                without_endlist(bytes)
            }
        }))
    }

    /// Path to a session's playlist, if it exists in the map.
    pub async fn manifest_path(&self, id: &str) -> Option<PathBuf> {
        self.sessions
            .lock()
            .await
            .get(id)
            .map(|s| s.manifest_path())
    }

    /// Build a complete VOD playlist for `id`, for serving to native (AVPlayer)
    /// clients instead of the growing on-disk EVENT playlist (which AVKit renders
    /// as a live stream). `None` when the session is unknown, has no known
    /// duration, is not `on_grid`, or is a COPY-remux whose keyframe map is not
    /// cached yet — callers then fall back to the on-disk playlist.
    ///
    /// A RE-ENCODE has uniform `HLS_SEGMENT_SECS` segments: `-force_key_frames`
    /// pins a keyframe (and thus a segment cut) to every boundary, so its list
    /// follows from the duration alone. A COPY-remux — HEVC→fMP4 or H264→TS —
    /// has nothing to force: ffmpeg cuts at the SOURCE's own keyframes, yielding
    /// ragged, variable-length segments (a 43-min HEVC copy produces ~587
    /// uneven segments, not the `ceil(dur/2)`=1304 uniform ones). A list that
    /// disagrees with the real files on count or per-segment `EXTINF` makes
    /// AVPlayer abort with `CoreMediaErrorDomain -4`, so a copy's list is made
    /// from the title's keyframe map, which gives the cuts ffmpeg makes
    /// (`vod_manifest::synthesize_copy`). When that map is not cached this
    /// returns `None` and reads it in the background for the next play.
    pub async fn vod_manifest(&self, id: &str) -> Option<String> {
        // A pre-encoded session serves its entry's real, finished playlist.
        if let Some(playlist) = self.preencoded_manifest(id, true).await {
            return Some(playlist);
        }
        // Snapshot what synthesis needs, then drop the map lock — the copy path
        // touches the keyframe cache (disk IO) and must not hold it across that.
        let (reencodes, fmp4, duration_opt, start_secs, input_path, junctions, on_grid) = {
            let guard = self.sessions.lock().await;
            let s = guard.get(id)?;
            let fmp4 = matches!(
                &s.plan,
                TranscodePlan::Transcode {
                    segment_format: SegmentFormat::Fmp4,
                    ..
                }
            );
            (
                s.plan.reencodes_video(),
                fmp4,
                s.duration_secs.filter(|d| *d > 0),
                // A playlist already handed out is made for the same offset
                // again, whatever a backfill has done to the encoder since.
                s.playlist_start_secs.unwrap_or(s.start_secs),
                s.input_path.clone(),
                s.crash_junctions.clone(),
                s.on_grid,
            )
        };
        if !on_grid {
            return None;
        }
        let duration = duration_opt? as f64;
        let mark =
            |m: Option<String>| m.map(|m| crate::vod_manifest::mark_discontinuities(m, &junctions));

        if reencodes {
            // RE-ENCODE: `-force_key_frames` makes segments uniform, so the list
            // is derivable from the duration alone.
            return mark(crate::vod_manifest::synthesize(duration, start_secs, fmp4));
        }

        // COPY-remux: segments are cut at the SOURCE's own (irregular) keyframes,
        // so the finite VOD list can only come from the keyframe map. On a cache
        // HIT, synthesize a real scrubber; on a MISS, return None (caller serves
        // the on-disk EVENT playlist) and warm the cache in the background so the
        // next play is a scrubber from 0:00 instead of "live". The hot path NEVER
        // blocks — first-play scrubbing is handled ahead of time by the browse
        // prewarm (media-core fires `POST /api/transcode/warm` for the continue
        // episode on detail open), using the seconds the user spends on the detail
        // page so the cache is hot by the time Play is pressed.
        match crate::keyframes::load(&self.cache_root, std::path::Path::new(&input_path)).await {
            Some(kf) => {
                let list = mark(crate::vod_manifest::synthesize_copy(
                    &kf, duration, start_secs, fmp4,
                ));
                if list.is_some()
                    && let Some(s) = self.sessions.lock().await.get_mut(id)
                {
                    s.whole_title_playlist_served = true;
                    s.playlist_start_secs.get_or_insert(start_secs);
                }
                list
            }
            None => {
                self.spawn_keyframe_warm(input_path);
                None
            }
        }
    }

    /// Build the trick-play MASTER playlist for `id` (native + re-encode only),
    /// or `None` when the session is unknown, is a COPY-remux, or has no known
    /// duration — the caller then serves the plain (synthesized) media playlist.
    ///
    /// Gated identically to [`vod_manifest`](Self::vod_manifest)'s re-encode
    /// branch: only a RE-ENCODE session gets uniform, keyframe-aligned segments
    /// and a thumbnail rendition (the sampling pass in
    /// [`spawn_trickplay_thumbs`](Self::spawn_trickplay_thumbs) runs on the same
    /// gate). The env flag itself is checked in the route so this stays a pure
    /// data transform. `RESOLUTION` is omitted rather than fabricated (the source
    /// aspect isn't carried here); the variant plays fine without it.
    pub async fn trickplay_master(&self, id: &str) -> Option<String> {
        let (bandwidth_bps, subtitle, audio, codecs) = {
            let guard = self.sessions.lock().await;
            let s = guard.get(id)?;
            if !s.plan.reencodes_video() || s.duration_secs.filter(|d| *d > 0).is_none() {
                return None;
            }
            // Advertise the source's average bitrate as the variant BANDWIDTH (a
            // required attribute); fall back to a sane default when the grant
            // didn't carry one.
            let bandwidth_bps = s
                .source_avg_kbps
                .map(|kbps| kbps.saturating_mul(1000))
                .unwrap_or(6_000_000);
            (
                bandwidth_bps,
                (s.subtitle.clone(), s.subs.clone(), s.dir.clone()),
                s.alt_audio_renditions(),
                // `Some` only for an HEVC/AV1 re-encode; an H.264 session's
                // master stays byte-identical.
                crate::codec_string::variant_codecs(&s.plan, &s.audio_tracks),
            )
        };
        let subtitles = Self::advertisable_subtitles(subtitle).await;
        // The I-frame rendition is real here (re-encode ⇒ the thumbnail pass runs
        // on the same gate). Alternate audio joins it when the flag is on.
        Some(crate::codec_string::with_codecs(
            crate::trickplay::master(bandwidth_bps, None, true, &subtitles, &audio),
            codecs.as_deref(),
        ))
    }

    /// Build the MASTER playlist for a NATIVE session that needs one for a
    /// subtitle and/or an alternate-audio group but is NOT served by
    /// [`trickplay_master`](Self::trickplay_master) (i.e. a copy-remux, or a
    /// re-encode with trick-play disabled). Returns `None` when the session has
    /// neither a sidecar subtitle nor any advertised audio rendition, or when the
    /// finite VOD `media.m3u8` won't resolve (copy-remux without a keyframe
    /// cache) — the caller then falls through to the plain media playlist.
    /// So it does for an HDR copy whose video cannot be declared in full.
    /// Served to NATIVE clients only; web keeps the EVENT playlist + `<track>`.
    pub async fn native_master(&self, id: &str) -> Option<String> {
        let (subtitle, audio, bandwidth_bps, codecs, hdr_copy) = {
            let guard = self.sessions.lock().await;
            let s = guard.get(id)?;
            let has_subtitles =
                s.subtitle.is_some() || s.subs.pending() || !s.subs.ready().is_empty();
            let audio = s.alt_audio_renditions();
            // No rendition group to advertise ⇒ no master; fall through to the
            // plain media playlist (unchanged serving path).
            if !has_subtitles && audio.is_empty() {
                return None;
            }
            // An HDR copy gets a master only with its video declared.
            // AVPlayer takes a variant with no VIDEO-RANGE for SDR and fails
            // the item once the init segment says PQ (CoreMediaErrorDomain
            // -12927); it plays the variant with VIDEO-RANGE, FRAME-RATE and
            // CODECS (see [`crate::hdr_master`]). The video's part is read
            // from the source below; the audio's is known here. Without all
            // of it there is no master: the plain media playlist makes no
            // claim to contradict, and it plays. A Dolby Vision copy over
            // an HDR10 base names its record beside that; one over an HLG
            // base stays without a master, no real player having shown what
            // it takes.
            let hdr_copy = if s.source_hdr && !s.plan.reencodes_video() {
                if !self.hdr_master {
                    return None;
                }
                let dolby_vision = match s.plan.copied_dolby_vision() {
                    Some(dv) => Some(crate::hdr_master::dolby_vision_entry(dv)?),
                    None => None,
                };
                Some((
                    s.hdr_variant.clone(),
                    s.input_path.clone(),
                    crate::codec_string::audio_codecs(&s.plan, &s.audio_tracks)?,
                    dolby_vision,
                ))
            } else {
                None
            };
            let bandwidth_bps = s
                .source_avg_kbps
                .map(|kbps| kbps.saturating_mul(1000))
                .unwrap_or(6_000_000);
            let codecs = crate::codec_string::variant_codecs(&s.plan, &s.audio_tracks);
            (
                (s.subtitle.clone(), s.subs.clone(), s.dir.clone()),
                audio,
                bandwidth_bps,
                codecs,
                hdr_copy,
            )
        };
        let subtitles = Self::advertisable_subtitles(subtitle).await;
        // Subtitles that are not extracted yet leave nothing to advertise:
        // same fall-through as a session that never had any.
        if subtitles.is_empty() && audio.is_empty() {
            return None;
        }
        // The master's variant points at media.m3u8, which serves vod_manifest —
        // only advertise the master when that will actually resolve. No I-frame
        // rendition: this path has no thumbnail pass (copy-remux / trick-play off).
        self.vod_manifest(id).await?;
        let master = crate::trickplay::master(bandwidth_bps, None, false, &subtitles, &audio);
        let Some((variant, input, audio_codecs, dolby_vision)) = hdr_copy else {
            return Some(crate::codec_string::with_codecs(master, codecs.as_deref()));
        };
        // One header read per session, by the first master a native client
        // asks for; a failed one is not retried.
        let variant = variant
            .get_or_init(|| crate::hdr_master::probe(&self.ffmpeg_bin, &input))
            .await
            .as_ref()?;
        variant.declare(master, &audio_codecs, dolby_vision.as_deref())
    }

    /// The subtitle renditions a master may list: those whose file EXISTS at
    /// this moment. A master must never advertise a rendition the player
    /// cannot fetch yet: tvOS auto-selects it and AVPlayer then will not start
    /// the item at all (it sits at 0:00 retrying the file).
    ///
    /// Only while this session's extraction is still running and nothing is
    /// ready does the master wait, up to [`MASTER_SUBTITLE_WAIT`], as it always
    /// has: a small file finishes inside that and gets its subtitles on the
    /// first play. Tracks that land later are in [`crate::subcache`] for the
    /// next play, and in the session's track list for a web player now.
    ///
    /// Prepared tracks each get their own rendition; a session that has only
    /// the single `subtitles.vtt` (its cues were empty, or it predates the
    /// manifest cache) advertises that one as before.
    async fn advertisable_subtitles(
        (legacy, subs, dir): (Option<SidecarSubtitle>, Arc<SessionSubs>, PathBuf),
    ) -> Vec<SubtitleRendition> {
        let sidecar = dir.join(SIDECAR_SUBTITLE_NAME);
        let mut waited = Duration::ZERO;
        loop {
            let mut ready = Vec::new();
            for offer in subs.ready() {
                if tokio::fs::try_exists(dir.join(track_file_name(&offer.key)))
                    .await
                    .unwrap_or(false)
                {
                    ready.push(offer);
                }
            }
            if !ready.is_empty() {
                return crate::subs_manifest::renditions(&ready);
            }
            if let Some(legacy) = &legacy
                && tokio::fs::try_exists(&sidecar).await.unwrap_or(false)
            {
                return vec![crate::subs_manifest::sidecar_rendition(legacy)];
            }
            if !subs.pending() || waited >= MASTER_SUBTITLE_WAIT {
                return Vec::new();
            }
            tokio::time::sleep(MASTER_SUBTITLE_POLL).await;
            waited += MASTER_SUBTITLE_POLL;
        }
    }

    /// Build the subtitle MEDIA playlist (`subs.m3u8`) for `id`, or `None` when
    /// the session is unknown, has no sidecar subtitle, or no known duration.
    pub async fn subs_playlist(&self, id: &str) -> Option<String> {
        let duration = {
            let guard = self.sessions.lock().await;
            let s = guard.get(id)?;
            s.subtitle.as_ref()?;
            s.duration_secs.filter(|d| *d > 0)? as f64
        };
        crate::subs_manifest::subs_playlist(duration)
    }

    /// The subtitle tracks `id` can serve right now, in the order they became
    /// available, and whether an extraction is still adding to them. `None`
    /// for an unknown session.
    pub async fn subtitles(&self, id: &str) -> Option<(Vec<Offer>, bool)> {
        let (subs, dir, input) = {
            let sessions = self.sessions.lock().await;
            let s = sessions.get(id)?;
            (s.subs.clone(), s.dir.clone(), s.input_path.clone())
        };
        // Read `pending` first: a track published in between is then still
        // reported, never a finished list that misses it.
        let pending = subs.pending() || self.image_subtitles_running(&input);
        // Tracks that reached the cache since the session began (read from
        // images, or by a preparation) join it here.
        if let Some(manifest) = self.cached_subtitles(&input).await {
            let ready: Vec<String> = subs.ready().into_iter().map(|o| o.key).collect();
            for track in manifest.offered() {
                if !ready.contains(&track.key)
                    && crate::subs::offer::is_valid_key(&track.key)
                    && publish_file(&dir, &track_file_name(&track.key), track.vtt.as_bytes()).await
                {
                    subs.add(Offer::of(track));
                }
            }
        }
        Some((subs.ready(), pending))
    }

    /// Whether `path`'s image subtitles are being read, or wait their turn.
    pub fn image_subtitles_running(&self, path: &str) -> bool {
        self.image_reads
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(path)
    }

    /// Replace how picture subtitles are read during playback.
    pub fn with_play_ocr(mut self, play_ocr: Option<PlayOcr>) -> Self {
        self.play_ocr = play_ocr.map(PlayOcrPolicy::full);
        self
    }

    #[cfg(test)]
    fn with_play_ocr_policy(mut self, policy: Option<PlayOcrPolicy>) -> Self {
        self.play_ocr = policy;
        self
    }

    fn note_image_retry(&self, path: &str) {
        let mut retry = self.image_retry.lock().unwrap_or_else(|e| e.into_inner());
        retry.retain(|_, at| at.elapsed() < IMAGE_OCR_RETRY);
        if !retry.contains_key(path) && retry.len() >= MAX_IMAGE_RETRY_ENTRIES {
            if let Some(oldest) = retry
                .iter()
                .min_by_key(|(_, at)| **at)
                .map(|(k, _)| k.clone())
            {
                retry.remove(&oldest);
            }
        }
        retry.insert(path.to_string(), std::time::Instant::now());
    }

    /// Quick-mode file gate: regular non-symlink file within `max_bytes`, and
    /// canonical path within a canonical configured media root, bounded in time
    /// so slow shares fail closed without stalling first-play grants.
    async fn is_safe_quick_file(&self, path: &std::path::Path, max_bytes: u64) -> bool {
        let roots = &self.media_roots;
        let check = async {
            let Ok(meta) = tokio::fs::symlink_metadata(path).await else {
                return false;
            };
            if !meta.file_type().is_file() || meta.len() > max_bytes {
                return false;
            }
            if roots.is_empty() {
                return true;
            }
            let Ok(canon_path) = tokio::fs::canonicalize(path).await else {
                return false;
            };
            for root in roots {
                if let Ok(canon_root) = tokio::fs::canonicalize(root).await
                    && canon_path.starts_with(&canon_root)
                {
                    return true;
                }
            }
            false
        };
        tokio::time::timeout(QUICK_OCR_STAT_TIMEOUT, check)
            .await
            .unwrap_or(false)
    }

    /// Note that a viewer without a session (direct play) asked for `path`'s
    /// tracks: they are still there.
    pub fn direct_viewer_asked(&self, path: &str) {
        let mut asked = self.image_asked.lock().unwrap_or_else(|e| e.into_inner());
        asked.retain(|_, at| at.elapsed() < DIRECT_VIEWER_TTL);
        asked.insert(path.to_string(), std::time::Instant::now());
    }

    /// Whether the picture subtitles of `path` may be read right now.
    async fn read_turn(&self, path: &str, policy: &PlayOcrPolicy) -> ReadTurn {
        let direct = self
            .image_asked
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(path)
            .is_some_and(|at| at.elapsed() < DIRECT_VIEWER_TTL);
        let now = now_secs();
        let (watched, starting) = {
            let sessions = self.sessions.lock().await;
            (
                sessions.values().any(|s| s.input_path == path),
                sessions.values().any(|s| {
                    (!policy.skip_own_quiet || s.input_path != path)
                        && now.saturating_sub(s.started_at) < policy.rules.quiet.as_secs()
                }),
            )
        };
        if !watched && !direct {
            return ReadTurn::Stop;
        }
        let loaded = crate::subs::background::load().is_some_and(|l| l >= policy.rules.max_load);
        match starting || loaded {
            true => ReadTurn::Wait,
            false => ReadTurn::Go,
        }
    }

    /// Start reading the picture subtitles of a file somebody is playing,
    /// unless they were read before: the forced track and the main one in the
    /// household's first language ([`image_streams_at_play`]). The rest is the
    /// nightly pass's.
    ///
    /// Nothing waits for it, and it gives way to everything: one file at a
    /// time, idle CPU and disk priority, a bounded read rate, no work while the
    /// machine is loaded or playback is starting (small-file `quick` mode skips
    /// the startup quiet for its own read), and none once nobody watches the
    /// file ([`Self::read_turn`]). Each track is cached, and offered, as soon
    /// as it is read. Returns whether the file is being read or waits its turn.
    ///
    /// [`image_streams_at_play`]: crate::subs::prepare::image_streams_at_play
    pub async fn spawn_image_subtitles(
        &self,
        path: &str,
        tracks: &[media_core::models::SubtitleTrack],
        tools: Option<&crate::subs::ocr::OcrTools>,
    ) -> bool {
        let (Some(tools), Some(policy)) = (tools, self.play_ocr) else {
            return false;
        };
        if !self.is_source_path_allowed(path) {
            return false;
        }
        let streams = crate::subs::prepare::image_streams_at_play(tracks);
        if streams.is_empty() {
            return false;
        }
        if let Some(max_bytes) = policy.max_file_bytes
            && !self
                .is_safe_quick_file(std::path::Path::new(path), max_bytes)
                .await
        {
            return false;
        }
        let manifest = self.cached_subtitles(path).await.unwrap_or_default();
        if manifest.complete {
            return false;
        }
        let unread: Vec<_> = streams
            .into_iter()
            .filter(|s| {
                let key = crate::subs::prepare::image_key(s.index);
                !manifest.tracks.iter().any(|t| t.key == key)
            })
            .collect();
        if unread.is_empty() {
            return false;
        }
        {
            let mut reads = self.image_reads.lock().unwrap_or_else(|e| e.into_inner());
            if reads.contains(path) {
                return true;
            }
            {
                let mut retry = self.image_retry.lock().unwrap_or_else(|e| e.into_inner());
                retry.retain(|_, at| at.elapsed() < IMAGE_OCR_RETRY);
                if retry.contains_key(path) {
                    return false;
                }
            }
            if reads.len() >= MAX_IMAGE_READS {
                return false;
            }
            reads.insert(path.to_string());
        }
        let guard = ImageRead {
            reads: self.image_reads.clone(),
            path: path.to_string(),
        };
        let background = Arc::new(crate::subs::background::Background::new(
            policy.rules.bytes_per_sec,
        ));
        let tools = crate::subs::ocr::OcrTools {
            threads: 1,
            background: Some(background.clone()),
            ..tools.clone()
        };
        let mgr = self.clone();
        tokio::spawn(async move {
            let path = guard.path.as_str();
            let supervise = async {
                loop {
                    match mgr.read_turn(path, &policy).await {
                        ReadTurn::Go => background.pause(false),
                        ReadTurn::Wait => background.pause(true),
                        ReadTurn::Stop => break,
                    }
                    tokio::time::sleep(READ_TURN_POLL).await;
                }
            };
            let deadline = async {
                match policy.timeout {
                    Some(limit) => tokio::time::sleep(limit).await,
                    None => std::future::pending::<()>().await,
                }
            };
            // Dropping the read kills its process, wherever it was.
            tokio::select! {
                failed = mgr.read_images(path, &unread, &tools, policy.max_file_bytes) => {
                    if failed {
                        mgr.note_image_retry(path);
                    }
                }
                () = supervise => {
                    tracing::debug!(path, "nobody watches; picture subtitles left for later");
                }
                () = deadline => {
                    mgr.note_image_retry(path);
                    tracing::debug!(path, "quick picture subtitles timed out; left for later");
                }
            }
        });
        true
    }

    async fn read_images(
        &self,
        path: &str,
        unread: &[media_core::models::SubtitleTrack],
        tools: &crate::subs::ocr::OcrTools,
        max_file_bytes: Option<u64>,
    ) -> bool {
        let source = std::path::Path::new(path);
        let Ok(_slot) = self.image_slot.clone().acquire_owned().await else {
            return false;
        };
        if let Some(max_bytes) = max_file_bytes
            && !self.is_safe_quick_file(source, max_bytes).await
        {
            return false;
        }
        let Some(made_from) = crate::subcache::source_identity(source).await else {
            return false;
        };
        let cache_root = self.subtitle_cache_root();
        let reader = crate::subs::prepare::ImageReader::open(tools, source, unread).await;
        let mut any_failed = false;
        for stream in unread {
            let (track, failed) = reader.read(stream).await;
            // Cached even when nothing could be read from it, so the next play
            // does not try again; only a passing failure is left out.
            if failed.is_none() {
                let read = crate::subs::Manifest {
                    tracks: vec![track],
                    complete: false,
                    rule: 0,
                };
                crate::subcache::merge_manifest(&cache_root, source, read, made_from).await;
            } else {
                any_failed = true;
            }
        }
        any_failed
    }

    /// The file of the ready subtitle track `key` of session `id`. `None` for
    /// an unknown session, a malformed key, or a track that is not ready:
    /// only names this session itself published resolve to a path.
    pub async fn subtitle_track_path(&self, id: &str, key: &str) -> Option<PathBuf> {
        if !crate::subs::offer::is_valid_key(key) {
            return None;
        }
        let guard = self.sessions.lock().await;
        let s = guard.get(id)?;
        s.subs
            .ready()
            .iter()
            .any(|o| o.key == key)
            .then(|| s.dir.join(track_file_name(key)))
    }

    /// The media playlist (`subs_<key>.m3u8`) of one ready track, or `None`
    /// when the track is not ready or the session has no known duration.
    pub async fn subtitle_track_playlist(&self, id: &str, key: &str) -> Option<String> {
        self.subtitle_track_path(id, key).await?;
        let duration = {
            let guard = self.sessions.lock().await;
            guard.get(id)?.duration_secs.filter(|d| *d > 0)? as f64
        };
        crate::subs_manifest::track_playlist(duration, key)
    }

    /// One nightly subtitle preparation at a time (see
    /// [`crate::subs::prepare`]); `None` while one is running.
    pub fn try_subprep_slot(&self) -> Option<tokio::sync::OwnedSemaphorePermit> {
        self.subprep.clone().try_acquire_owned().ok()
    }

    /// Where prepared subtitles are cached.
    pub fn subtitle_cache_root(&self) -> PathBuf {
        self.tmp_root.join(crate::subcache::SUBCACHE_DIRNAME)
    }

    /// A fresh scratch directory for one preparation. Under the scratch root,
    /// so the boot sweep removes one a crash left behind.
    pub fn subtitle_work_dir(&self) -> PathBuf {
        self.tmp_root.join(format!(
            "subwork-{}-{}",
            std::process::id(),
            START_SEQ.fetch_add(1, Ordering::Relaxed)
        ))
    }

    /// The prepared subtitles cached for the source file `path`, if any.
    pub async fn cached_subtitles(&self, path: &str) -> Option<crate::subs::Manifest> {
        crate::subcache::load_manifest(&self.subtitle_cache_root(), std::path::Path::new(path))
            .await
    }

    /// Whether a quick extraction for `path` is running (see
    /// [`spawn_quick_subtitles`](Self::spawn_quick_subtitles)).
    pub fn quick_subtitles_running(&self, path: &str) -> bool {
        self.quick_subs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(path)
    }

    /// Kick the quick extraction for a file that plays WITHOUT a session
    /// (direct play): one detached, niced ffmpeg pass over all its text
    /// streams, storing an incomplete manifest. Returns whether an extraction
    /// for the file is now running. One file at a time for the whole process,
    /// and once per [`QUICK_SUBTITLES_RETRY`] for the same file, whatever came
    /// of it; a busy extractor just means this file is tried again the next
    /// time it is asked for.
    pub fn spawn_quick_subtitles(&self, path: &str, streams: Vec<TextStream>) -> bool {
        if streams.is_empty() || !self.is_source_path_allowed(path) {
            return false;
        }
        {
            let mut running = self.quick_subs.lock().unwrap_or_else(|e| e.into_inner());
            if running.contains(path) {
                return true;
            }
            let mut tried = self.quick_tried.lock().unwrap_or_else(|e| e.into_inner());
            tried.retain(|_, at| at.elapsed() < QUICK_SUBTITLES_RETRY);
            if tried.contains_key(path) {
                return false;
            }
            let Ok(slot) = self.quick_slot.clone().try_acquire_owned() else {
                return false;
            };
            tried.insert(path.to_string(), std::time::Instant::now());
            running.insert(path.to_string());
            let running = self.quick_subs.clone();
            let ffmpeg_bin = self.ffmpeg_bin.clone();
            let cache_root = self.subtitle_cache_root();
            let work_dir = self.subtitle_work_dir();
            let path = path.to_string();
            tokio::spawn(async move {
                let _slot = slot;
                let made_from = crate::subcache::source_identity(std::path::Path::new(&path)).await;
                let restraint =
                    crate::subs::background::Background::new(QUICK_SUBTITLES_BYTES_PER_SEC);
                restraint.pause(false);
                let extraction = crate::subs::embedded::extract(
                    &ffmpeg_bin,
                    &path,
                    &streams,
                    &work_dir,
                    Some(&restraint),
                );
                match tokio::time::timeout(QUICK_SUBTITLES_TIMEOUT, extraction).await {
                    Ok(Ok(tracks)) => {
                        let tracks = crate::subs::embedded::converted(tracks);
                        crate::subcache::merge_manifest(
                            &cache_root,
                            std::path::Path::new(&path),
                            crate::subs::Manifest {
                                tracks,
                                complete: false,
                                rule: 0,
                            },
                            made_from.unwrap_or_default(),
                        )
                        .await;
                    }
                    Ok(Err(e)) => {
                        tracing::warn!(error = %e, "quick subtitle extraction could not start")
                    }
                    Err(_) => {
                        // Dropping the future killed ffmpeg (kill_on_drop).
                        let _ = tokio::fs::remove_dir_all(&work_dir).await;
                        tracing::warn!("quick subtitle extraction timed out");
                    }
                }
                running
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&path);
            });
        }
        true
    }

    /// Build the trick-play I-FRAMES-ONLY playlist for `id` (native + re-encode
    /// only), or `None` on the same gate as [`trickplay_master`](Self::trickplay_master).
    /// Pure function of the known duration — the thumbnail segments it lists are
    /// produced asynchronously by the sampling pass and 404 gracefully until
    /// written (see [`crate::trickplay::iframe_playlist`]).
    pub async fn trickplay_iframe(&self, id: &str) -> Option<String> {
        let duration = {
            let guard = self.sessions.lock().await;
            let s = guard.get(id)?;
            if !s.plan.reencodes_video() {
                return None;
            }
            s.duration_secs.filter(|d| *d > 0)? as f64
        };
        crate::trickplay::iframe_playlist(duration)
    }

    /// Kick the detached, one-shot THUMBNAIL sampling pass for a re-encode
    /// session (best-effort; mirrors [`spawn_session_subtitles`](Self::spawn_session_subtitles)).
    /// A SEPARATE short ffmpeg process samples the source into tiny all-keyframe
    /// `thumb_%05d.ts` segments beside the main stream, with no `-re`/main-HLS
    /// coupling, so it never delays the live stream's first segment. A failure
    /// just means the title plays without scrubbing thumbnails — `start` never
    /// blocks on it. Only spawned when `TRANSCODER_TRICKPLAY` is enabled.
    fn spawn_trickplay_thumbs(&self, session_id: &str, input: &str, dir: &std::path::Path) {
        let args = crate::trickplay::thumb_args(
            input,
            &dir.to_string_lossy(),
            crate::trickplay::TRICKPLAY_INTERVAL_SECS,
            crate::trickplay::THUMB_WIDTH,
        );
        let mut cmd = match launch::command(Tool::Ffmpeg, &self.ffmpeg_bin, &args) {
            Ok(cmd) => cmd,
            Err(e) => {
                tracing::warn!(error = %e, "ffmpeg pass not started");
                return;
            }
        };
        cmd.current_dir(dir)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        let id = session_id.to_string();
        let task = tokio::spawn(async move {
            let mut child = match spawn_retrying_etxtbsy(&mut cmd).await {
                Ok(child) => child,
                Err(e) => {
                    tracing::warn!(session = %id, error = %e, "failed to spawn trickplay thumbnail pass");
                    return;
                }
            };
            let stderr = child.stderr.take();
            if let Some(stderr) = stderr {
                use tokio::io::{AsyncBufReadExt, BufReader};
                let mut lines = BufReader::new(stderr).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let trimmed = line.trim();
                    if !trimmed.is_empty() {
                        tracing::warn!(session = %id, "trickplay ffmpeg: {trimmed}");
                    }
                }
            }
            match child.wait().await {
                Ok(status) if status.success() => {
                    tracing::debug!(session = %id, "trickplay thumbnails complete")
                }
                Ok(status) => {
                    tracing::warn!(session = %id, %status, "trickplay thumbnail pass exited non-zero")
                }
                Err(e) => {
                    tracing::warn!(session = %id, error = %e, "trickplay thumbnail pass could not be awaited")
                }
            }
        });
        self.track_sidecar(session_id, task);
    }

    /// Kick a detached, one-shot ffmpeg pass per EXTRA audio track (best-effort;
    /// mirrors [`spawn_trickplay_thumbs`](Self::spawn_trickplay_thumbs)). Each
    /// pass segments its one track into its own `audio_{n}.m3u8` rendition beside
    /// the main stream — no `-re`/main-HLS coupling, so it never delays the live
    /// stream's first segment. A failed pass just drops that language from the
    /// picker; `start` never blocks on it. Only called when `TRANSCODER_ALT_AUDIO`
    /// is enabled and the plan selected extra tracks.
    fn spawn_audio_renditions(
        &self,
        session_id: &str,
        input: &str,
        dir: &std::path::Path,
        extra_audio: &[(usize, crate::plan::AudioOp)],
    ) {
        for (audio_index, op) in extra_audio {
            let args = crate::trickplay::audio_rendition_args(
                input,
                &dir.to_string_lossy(),
                *audio_index,
                op,
            );
            self.spawn_one_shot(session_id, dir, args, "audio rendition");
        }
    }

    /// Run one detached, best-effort ffmpeg pass in `dir`: stderr drained into
    /// the log tagged `what`, the child reaped, any failure logged and
    /// otherwise ignored — `start` never waits on it.
    fn spawn_one_shot(
        &self,
        session_id: &str,
        dir: &std::path::Path,
        args: Vec<String>,
        what: &'static str,
    ) {
        let mut cmd = match launch::command(Tool::Ffmpeg, &self.ffmpeg_bin, &args) {
            Ok(cmd) => cmd,
            Err(e) => {
                tracing::warn!(error = %e, "ffmpeg pass not started");
                return;
            }
        };
        cmd.current_dir(dir)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        let id = session_id.to_string();
        let task = tokio::spawn(async move {
            let mut child = match spawn_retrying_etxtbsy(&mut cmd).await {
                Ok(child) => child,
                Err(e) => {
                    tracing::warn!(session = %id, error = %e, "failed to spawn {what} pass");
                    return;
                }
            };
            if let Some(stderr) = child.stderr.take() {
                use tokio::io::{AsyncBufReadExt, BufReader};
                let mut lines = BufReader::new(stderr).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let trimmed = line.trim();
                    if !trimmed.is_empty() {
                        tracing::warn!(session = %id, "{what} ffmpeg: {trimmed}");
                    }
                }
            }
            match child.wait().await {
                Ok(status) if status.success() => tracing::debug!(session = %id, "{what} complete"),
                Ok(status) => tracing::warn!(session = %id, %status, "{what} pass exited non-zero"),
                Err(e) => {
                    tracing::warn!(session = %id, error = %e, "{what} pass could not be awaited")
                }
            }
        });
        self.track_sidecar(session_id, task);
    }

    /// The alternate-audio MASTER for an `alt_audio` (hls.js) session (see
    /// [`crate::trickplay::audio_master`]), or `None` when the session is
    /// unknown or has no web renditions — the grant then hands out the plain
    /// `index.m3u8`, exactly as without the flag.
    pub async fn web_master(&self, id: &str) -> Option<String> {
        let guard = self.sessions.lock().await;
        let s = guard.get(id)?;
        let audio = s.web_audio_renditions();
        if audio.is_empty() {
            return None;
        }
        let bandwidth_bps = s
            .source_avg_kbps
            .map(|kbps| kbps.saturating_mul(1000))
            .unwrap_or(6_000_000);
        Some(crate::codec_string::with_codecs(
            crate::trickplay::audio_master(bandwidth_bps, &audio),
            crate::codec_string::variant_codecs(&s.plan, &s.audio_tracks).as_deref(),
        ))
    }

    /// Make sure the browser JPEG for trick-play thumbnail `name`
    /// (`thumb_%05d.jpg`) exists in the session dir, converting its
    /// single-I-frame `.ts` sibling on first request (see
    /// [`crate::trickplay::thumb_jpeg_args`]). Each thumbnail converts at most
    /// once, so a session's total work is bounded by its thumbnail count. False
    /// for an unknown session, a non-thumbnail name, or a thumbnail the sampler
    /// hasn't written (copy-remux sessions have none).
    pub async fn thumb_jpeg(&self, id: &str, name: &str) -> bool {
        let Some(stem) = name
            .strip_suffix(".jpg")
            .filter(|s| s.starts_with("thumb_"))
        else {
            return false;
        };
        let Some(jpg) = self.asset_path(id, name).await else {
            return false;
        };
        if tokio::fs::try_exists(&jpg).await.unwrap_or(false) {
            return true;
        }
        // Conversions run one at a time: they sit outside the transcode caps,
        // so a burst of misses must queue rather than start an ffmpeg each, and
        // a waiter for the same frame then finds its JPEG already made.
        // ponytail: one global permit; a small pool if scrubbing ever queues visibly.
        static CONVERT: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);
        let _permit = CONVERT.acquire().await.expect("semaphore never closed");
        if tokio::fs::try_exists(&jpg).await.unwrap_or(false) {
            return true;
        }
        // Resolved like any asset: beside the JPEG for a live session, in the
        // store entry for a pre-encoded one.
        let Some(ts) = self.asset_path(id, &format!("{stem}.ts")).await else {
            return false;
        };
        if !tokio::fs::try_exists(&ts).await.unwrap_or(false) {
            return false;
        }
        // A unique scratch name so two racing requests never write one file;
        // the rename publishes a complete JPEG or nothing.
        let partial = jpg.with_file_name(format!(
            "{name}.{}.partial",
            START_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let args =
            crate::trickplay::thumb_jpeg_args(&ts.to_string_lossy(), &partial.to_string_lossy());
        let mut cmd = match launch::command(Tool::Ffmpeg, &self.ffmpeg_bin, &args) {
            Ok(cmd) => cmd,
            Err(e) => {
                tracing::warn!(error = %e, "ffmpeg pass not started");
                return false;
            }
        };
        cmd.stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true);
        let converted = match spawn_retrying_etxtbsy(&mut cmd).await {
            Ok(mut child) => matches!(
                tokio::time::timeout(Duration::from_secs(10), child.wait()).await,
                Ok(Ok(status)) if status.success()
            ),
            Err(e) => {
                tracing::warn!(session = %id, error = %e, "failed to spawn thumbnail jpeg conversion");
                false
            }
        };
        if converted && tokio::fs::rename(&partial, &jpg).await.is_ok() {
            return true;
        }
        let _ = tokio::fs::remove_file(&partial).await;
        false
    }

    /// Probe + cache `path`'s keyframes in the background, deduped against any
    /// in-flight probe for the same file. Used on a copy-session manifest miss
    /// and by the boot warmer. Returns immediately; the cache is populated for a
    /// later play.
    pub fn spawn_keyframe_warm(&self, path: String) {
        let cache_root = self.cache_root.clone();
        let ffmpeg_bin = self.ffmpeg_bin.clone();
        let warming = self.warming.clone();
        tokio::spawn(async move {
            // Claim the path; bail if another probe already owns it.
            if !warming.lock().await.insert(path.clone()) {
                return;
            }
            let _ = crate::keyframes::ensure(&cache_root, &ffmpeg_bin, std::path::Path::new(&path))
                .await;
            warming.lock().await.remove(&path);
        });
    }

    /// Proactively populate the keyframe cache for the whole confined library so
    /// even a FIRST play of a copy-remux movie gets a finite VOD scrubber instead
    /// of the "live" badge. Deliberately gentle so it can never brown-out a
    /// co-tenant (Plex): it probes ONE file at a time, ONLY while no session is
    /// active (so it never competes with live playback for the library disk), and
    /// pauses between files. A full first pass over a large library takes hours
    /// but each file is cached once on durable scratch; thereafter copy movies
    /// are VOD from 0:00. Re-scans hourly to catch newly-added titles. Detached;
    /// runs for the process lifetime. No-op when no media roots are confined
    /// (dev/tests).
    pub async fn run_keyframe_warmer(&self) {
        if self.media_roots.is_empty() {
            return;
        }
        loop {
            let mut files = self.collect_video_files().await;
            // Prioritize the directories of recently-played titles so the show
            // you're actively bingeing warms first, ahead of a large library's
            // alphabetical tail. Pure reordering — the gentle one-at-a-time,
            // idle-gated throttling below is unchanged (Plex-safe).
            {
                let hot = self.hot_dirs.lock().await;
                if !hot.is_empty() {
                    files.sort_by_key(|p| {
                        let parent = std::path::Path::new(p)
                            .parent()
                            .map(std::path::Path::to_path_buf);
                        parent
                            .and_then(|pp| hot.iter().position(|h| *h == pp))
                            .unwrap_or(usize::MAX)
                    });
                }
            }
            let total = files.len();
            let mut warmed = 0u32;
            for path in files {
                let p = std::path::Path::new(&path);
                // Cheap skip for files already probed, with or without
                // keyframes (a stat + small read).
                if crate::keyframes::tried(&self.cache_root, p).await {
                    continue;
                }
                // Yield the disk entirely to live playback: wait until idle.
                while !self.is_empty().await {
                    tokio::time::sleep(WARM_IDLE_POLL).await;
                }
                if crate::keyframes::ensure(&self.cache_root, &self.ffmpeg_bin, p)
                    .await
                    .is_some()
                {
                    warmed += 1;
                }
                tokio::time::sleep(WARM_FILE_DELAY).await;
            }
            if warmed > 0 {
                tracing::info!(warmed, total, "keyframe warmer: pass complete");
            }
            tokio::time::sleep(WARM_RESCAN_INTERVAL).await;
        }
    }

    /// Spawn [`run_keyframe_warmer`] as a detached background task. Returns the
    /// handle (tests may abort it).
    pub fn spawn_keyframe_warmer(&self) -> tokio::task::JoinHandle<()> {
        let this = self.clone();
        tokio::spawn(async move { this.run_keyframe_warmer().await })
    }

    /// Recursively list video files under the confined media roots (by extension;
    /// keyframes are codec-agnostic). Best-effort: unreadable dirs are skipped,
    /// and so are hidden ones (`.pokemon_foreign_quarantine`, `.kipper_staging`):
    /// they hold quarantined or half-imported files nobody browses to. Playing
    /// one still warms it lazily.
    async fn collect_video_files(&self) -> Vec<String> {
        let mut out = Vec::new();
        let mut stack: Vec<PathBuf> = self.media_roots.clone();
        while let Some(dir) = stack.pop() {
            let mut rd = match tokio::fs::read_dir(&dir).await {
                Ok(rd) => rd,
                Err(_) => continue,
            };
            while let Ok(Some(entry)) = rd.next_entry().await {
                let Ok(ft) = entry.file_type().await else {
                    continue;
                };
                let path = entry.path();
                if ft.is_dir() {
                    if !entry.file_name().to_string_lossy().starts_with('.') {
                        stack.push(path);
                    }
                } else if ft.is_file()
                    && path
                        .extension()
                        .and_then(|e| e.to_str())
                        .map(|e| WARM_EXTS.contains(&e.to_ascii_lowercase().as_str()))
                        .unwrap_or(false)
                {
                    out.push(path.to_string_lossy().into_owned());
                }
            }
        }
        out
    }

    /// True when a segment file for `id` exists on disk right now. Used by the
    /// native wait-for-segment path to poll for the encoder frontier without
    /// holding the sessions lock across the wait.
    pub async fn segment_exists(&self, id: &str, name: &str) -> bool {
        match self.asset_path(id, name).await {
            // An empty file is one whose bytes have not been (or never will
            // be, on a full disk) written.
            Some(path) => tokio::fs::metadata(&path).await.is_ok_and(|m| m.len() > 0),
            None => false,
        }
    }

    /// Resolve a named asset (an HLS segment or the playlist) inside a session's
    /// dir, defending against path traversal. The HLS manifest references
    /// segments by bare filename (`seg_%05d.ts`), so the player requests them
    /// relative to the manifest URL; this maps that name back to a file on disk.
    ///
    /// Returns `None` for an unknown session OR for any `name` that is not a
    /// single, safe path component (no `/`, `\`, `.` / `..`, or NUL) — so a
    /// crafted segment name can never escape the session dir to read library
    /// bytes the caller was not granted.
    pub async fn asset_path(&self, id: &str, name: &str) -> Option<PathBuf> {
        if !is_safe_segment_name(name) {
            return None;
        }
        let dir = self
            .sessions
            .lock()
            .await
            .get(id)
            .map(|s| s.asset_dir(name))?;
        Some(dir.join(name))
    }

    /// Number of live sessions.
    pub async fn len(&self) -> usize {
        self.sessions.lock().await.len()
    }

    /// True when no sessions are live.
    pub async fn is_empty(&self) -> bool {
        self.len().await == 0
    }

    /// Run one idle sweep: reap any session whose last heartbeat is older than
    /// [`IDLE_TIMEOUT`]. Returns the ids reaped (for tests/telemetry).
    pub async fn sweep_idle(&self) -> Vec<SessionId> {
        let now = now_secs();
        let stale: Vec<SessionId> = {
            let guard = self.sessions.lock().await;
            guard
                .iter()
                .filter(|(_, s)| now.saturating_sub(s.last_seen) > IDLE_TIMEOUT.as_secs())
                .map(|(id, _)| id.clone())
                .collect()
        };
        for id in &stale {
            tracing::info!(session = %id, "reaping idle transcode session");
            self.stop(id).await;
        }
        // Prune coalesce gates no `start` is currently holding (strong_count==1
        // means only the map's own Arc remains). Bounds the gate map — which
        // otherwise accrues one entry per distinct title/owner over the process
        // lifetime — without ever dropping a gate an in-flight start depends on.
        self.start_gates
            .lock()
            .await
            .retain(|_, g| Arc::strong_count(g) > 1);
        stale
    }

    /// Spawn the periodic idle-sweep task (5s cadence). Detached; returns the
    /// handle for tests.
    pub fn spawn_sweeper(&self) -> tokio::task::JoinHandle<()> {
        let this = self.clone();
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(SWEEP_INTERVAL);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            ticker.tick().await; // consume the immediate first tick
            loop {
                ticker.tick().await;
                this.sweep_idle().await;
            }
        })
    }

    /// Record that a client fetched main-pipeline segment `name` (anything
    /// else is ignored). A damage repair never replaces a fetched segment.
    pub async fn note_segment_served(&self, id: &str, name: &str) {
        let Some(idx) = segment_index(name) else {
            return;
        };
        if let Some(s) = self.sessions.lock().await.get_mut(id) {
            s.max_served_segment = Some(s.max_served_segment.map_or(idx, |m| m.max(idx)));
        }
    }

    /// A copy-remux child's muxer refused its FIRST packets: arrange for the
    /// crash respawn that follows to run the same stretch again, still as a
    /// stream copy, with missing video timestamps filled in
    /// (`args::FILL_MISSING_VIDEO_TS`). Returns true when it did.
    ///
    /// This is what a Matroska file with timestamps before zero does: its
    /// leading video packets arrive untimed, the muxer rejects them, and
    /// ffmpeg exits having listed one empty segment. Counting that segment as
    /// progress skipped the title's first seconds.
    ///
    /// ORDER OF THE TWO RECOVERIES. ffmpeg reports this refusal with the same
    /// "Invalid data found when processing input" a damaged packet gets, so
    /// [`begin_damage_repair`](Self::begin_damage_repair) would take it for
    /// damage and re-encode the whole title. This runs FIRST, where the exit
    /// is handled, and the repair stands down while a retry is pending. What tells the two apart is the playlist: a refused start
    /// lists only empty segments; damage is met after media was written. The
    /// retry happens once per session: if the copy dies again, with or
    /// without media, the damage repair takes it from there.
    ///
    /// The empty playlist is removed here, before the restart backoff, so a
    /// client polling meanwhile does not read its `#EXT-X-ENDLIST`.
    async fn begin_untimed_retry(&self, id: &str) -> bool {
        let dir = {
            let guard = self.sessions.lock().await;
            let Some(s) = guard.get(id) else {
                return false;
            };
            if s.fill_missing_ts || s.tolerant || s.plan.reencodes_video() {
                return false;
            }
            s.dir.clone()
        };
        if !listed_only_empty_segments(&dir.join("index.m3u8")).await {
            return false;
        }
        {
            let mut guard = self.sessions.lock().await;
            let Some(s) = guard.get_mut(id) else {
                return false;
            };
            s.fill_missing_ts = true;
            s.restart_refused = true;
        }
        clear_pipeline_outputs(&dir, id).await;
        tracing::warn!(session = %id, "ffmpeg's muxer refused the first packets; starting over with missing video timestamps filled in");
        true
    }

    /// A copy-remux child died on a DAMAGED source packet: switch the session
    /// from copying to re-encoding and cut the damaged tail off its playlist,
    /// so the crash respawn that follows writes that stretch again, cleanly,
    /// instead of skipping it. Returns true when it did.
    ///
    /// One damaged packet used to end the film. ffmpeg exits at the first
    /// packet its bitstream filter rejects, listing the truncated segment and
    /// `#EXT-X-ENDLIST`; the respawn then resumed a whole segment later with
    /// the same argv and died the same way, while the damaged packets that
    /// had passed sat in the listed segments and stopped the browser with
    /// MEDIA_ERR_DECODE.
    ///
    /// A copy cannot be made safe: Chrome's decoders treat a damaged packet
    /// as fatal, and dropping the packets ffmpeg's bitstream filters can
    /// recognise (`h264_mp4toannexb,h264_metadata`) still left some that
    /// Chrome refused (tried on the rig). ffmpeg's own decoders conceal the
    /// damage, so the repair DECODES: from the damaged segment on, the
    /// session re-encodes video and audio and the output is clean. A healthy
    /// title never gets here and keeps its pure stream copy.
    ///
    /// Damage is taken from the child itself: a stderr line
    /// [`crate::args::is_damage_stderr_line`] recognises, or exit status
    /// [`crate::args::FFMPEG_EXIT_INVALID_DATA`]. The stderr line is what
    /// works everywhere: ffmpeg 5.1 (Debian bookworm, production) exits 1 for
    /// every error and only 6.x exits 183. Only a finite
    /// stream copy into MPEG-TS is repaired (an fMP4 playlist cannot change
    /// to MPEG-TS segments mid-way); everything else keeps the plain crash
    /// respawn.
    ///
    /// `damage_line` is [`Self::child_failure`] for the child that
    /// exited: its own stderr, read to the end, closing with a damage line.
    ///
    /// Called once, when the exit is seen, BEFORE the restart backoff, so a
    /// client polling the playlist meanwhile does not read `#EXT-X-ENDLIST`
    /// and take the film for finished.
    async fn begin_damage_repair(
        &self,
        id: &str,
        exit_code: Option<i32>,
        damage_line: bool,
    ) -> bool {
        // A child killed by a signal (no exit status) did not die of what it
        // read, whatever it printed earlier.
        if exit_code.is_none() {
            return false;
        }
        let (
            dir,
            input,
            current_first,
            start_secs,
            start_millis,
            max_served,
            keyframe_secs,
            announced,
        ) = {
            let guard = self.sessions.lock().await;
            let Some(s) = guard.get(id) else {
                return false;
            };
            let damaged = damage_line || exit_code == Some(crate::args::FFMPEG_EXIT_INVALID_DATA);
            // A refused start is retried as a copy first (see
            // begin_untimed_retry). Repair applies to damage after media.
            if !damaged || !s.repairable_copy() {
                return false;
            }
            if s.whole_title_playlist_served {
                // The client's playlist announces the rest of the film on the
                // keyframe grid; 2 s re-encoded segments under those names
                // would play at the wrong positions. Plain crash respawn.
                tracing::warn!(
                    session = %id,
                    "source is damaged, but a client holds this session's whole-title playlist; not repairing"
                );
                return false;
            }
            (
                s.dir.clone(),
                s.input_path.clone(),
                s.start_number,
                s.start_secs,
                s.start_millis,
                s.max_served_segment,
                s.keyframe_secs,
                s.announced.clone(),
            )
        };
        let last = announced.lock().await;
        let playlist_path = dir.join("index.m3u8");
        let text = tokio::fs::read_to_string(&playlist_path)
            .await
            .unwrap_or_default();
        let cut = plan_damage_cut(&text, current_first, max_served.max(*last));
        let written = match &cut.playlist {
            Some(kept) => {
                let partial = dir.join("index.m3u8.repair");
                match tokio::fs::write(&partial, kept).await {
                    Ok(()) => tokio::fs::rename(&partial, &playlist_path).await,
                    Err(e) => Err(e),
                }
            }
            None => match tokio::fs::remove_file(&playlist_path).await {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
                _ => Ok(()),
            },
        };
        drop(last);
        if let Err(e) = written {
            tracing::warn!(session = %id, error = %e, "damage repair could not rewrite the playlist");
            return false;
        }
        let began = self
            .copy_began(id, &input, start_secs, start_millis, keyframe_secs)
            .await;
        let resume = began + cut.kept_secs;
        let mut guard = self.sessions.lock().await;
        let Some(s) = guard.get_mut(id) else {
            return false;
        };
        s.tolerant = true;
        s.repair_resume_secs = Some(resume);
        // The re-encoded segments are cut every HLS_SEGMENT_SECS, not at the
        // source's keyframes: serve the on-disk playlist from here on.
        s.on_grid = false;
        if let TranscodePlan::Transcode { video, audio, .. } = &mut s.plan {
            // No scale and no tone-map: a browser-safe copy needed neither.
            // The source's average bitrate still caps the ladder.
            *video = crate::plan::VideoOp::EncodeH264 {
                scale_to_height: None,
                tone_map: false,
                burn_subtitle_index: None,
                source_height: None,
            };
            if *audio == crate::plan::AudioOp::Copy {
                *audio = crate::plan::AudioOp::EncodeAac {
                    bitrate_kbps: crate::plan::DOWNMIX_AAC_BITRATE_KBPS,
                };
            }
        }
        tracing::warn!(
            session = %id,
            resume_secs = resume,
            "source is damaged; re-encoding from the damaged segment on"
        );
        // The session was admitted as a stream copy, which costs the CPU
        // nothing. From here it re-encodes: count it against the CPU cap by
        // the same rule a start uses (see `start`), so the cap that keeps
        // the box usable for everything else it runs sees the load. Never
        // refused: the film is already playing.
        let cpu = !self.uses_full_hw_pipeline(
            &s.plan,
            s.source_codec.as_deref(),
            s.source_profile.as_deref(),
        );
        if cpu && s._permit.as_mut().is_some_and(|p| !p.charge_cpu()) {
            let (_, cpu_active) = self.limiter.active();
            tracing::warn!(
                session = %id,
                cpu_active,
                max_cpu = self.limiter.caps().max_cpu,
                "no CPU transcode slot free for a damaged title's re-encode; it keeps playing over the cap"
            );
        }
        true
    }

    /// Title time of the first picture of a stream copy started at
    /// `start_secs` + `start_millis`.
    ///
    /// The copy began at the keyframe before the time it was asked for.
    /// Counting from that time instead would skip that much film and put every
    /// later subtitle out by it. A copy spawned with the exact seek began on
    /// that keyframe, by construction; asking ffmpeg with the whole second
    /// would name a different one (often a GOP earlier, see
    /// args::COPY_SEEK_BACKOFF_SECS).
    async fn copy_began(
        &self,
        id: &str,
        input: &str,
        start_secs: u64,
        start_millis: u32,
        keyframe_secs: Option<f64>,
    ) -> f64 {
        if let Some(keyframe) = keyframe_secs {
            return keyframe;
        }
        if start_secs == 0 && start_millis == 0 {
            return 0.0;
        }
        if let Some(began) =
            copy_start_secs(&self.ffmpeg_bin, input, start_secs, start_millis).await
        {
            return began;
        }
        // Not silent: from here the join may be off by up to one keyframe
        // interval (the copy began before the time it was asked for).
        tracing::warn!(
            session = %id,
            start_secs,
            "could not read where the copy began; resuming from the second it was asked for"
        );
        start_secs as f64 + f64::from(start_millis) / 1000.0
    }

    /// Whether the current ffmpeg's segments come out empty (see
    /// [`OutputWatch`]). Not asked of a live channel, whose segments are
    /// deleted as it goes.
    async fn write_failed(&self, id: &str, watch: &mut OutputWatch, exited: bool) -> bool {
        let dir = match self.sessions.lock().await.get(id) {
            Some(s) if !crate::args::is_live_media_kind(&s.info_kind) => s.dir.clone(),
            _ => return false,
        };
        watch.write_failed(&dir, exited).await
    }

    /// Resolves once [`write_failed`](Self::write_failed) says so.
    async fn until_write_fails(&self, id: &str, watch: &mut OutputWatch) {
        let mut checks = tokio::time::interval(self.scratch.check_every);
        checks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        checks.tick().await;
        while !self.write_failed(id, watch, false).await {
            checks.tick().await;
        }
    }

    /// The (dead) ffmpeg's last segments never reached the disk: cut the
    /// playlist back to what did, remove the rest, and leave the session so
    /// that a crash respawn goes on from there. The segment before the first
    /// empty one is where the disk ran out, so it goes too unless a client has
    /// it. A client polling meanwhile sees the good segments, or "not ready".
    async fn cut_unwritten(&self, id: &str, watch: &OutputWatch) {
        let snapshot = self.sessions.lock().await.get(id).map(|s| {
            (
                s.dir.clone(),
                s.input_path.clone(),
                s.plan.reencodes_video(),
                s.start_number,
                (s.start_secs, s.start_millis, s.keyframe_secs),
                s.max_served_segment,
            )
        });
        let Some((dir, input, reencodes, first, started, served)) = snapshot else {
            return;
        };
        let path = dir.join("index.m3u8");
        let on_disk = tokio::fs::read_to_string(&path).await.unwrap_or_default();
        let text = if listed_segments(&on_disk).is_empty() {
            &watch.playlist
        } else {
            &on_disk
        };
        let mut entries = listed_segments(text);
        for (n, (line, ..)) in entries.iter().enumerate() {
            let name = text.lines().nth(*line).unwrap_or_default().trim();
            if is_empty_file(&dir.join(name)).await {
                entries.truncate(n);
                break;
            }
        }
        let keep = entries.len().saturating_sub(1);
        let cut = cut_playlist(text, &entries, keep, first, served);
        let kept = listed_segments(cut.playlist.as_deref().unwrap_or_default());
        let last_kept = kept.last().map(|e| e.1);

        // Files first: the playlist may need the room.
        if let Ok(mut rd) = tokio::fs::read_dir(&dir).await {
            while let Ok(Some(entry)) = rd.next_entry().await {
                let name = entry.file_name();
                let unwritten = match name.to_str().and_then(segment_index) {
                    Some(index) => last_kept.is_none_or(|last| index > last),
                    None => name == "init.mp4" && is_empty_file(&entry.path()).await,
                };
                if unwritten {
                    let _ = tokio::fs::remove_file(entry.path()).await;
                }
            }
        }
        let written = match &cut.playlist {
            None => match tokio::fs::remove_file(&path).await {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
                _ => Ok(()),
            },
            // A prefix of what is there needs no room.
            Some(text) if on_disk.starts_with(text.as_str()) => {
                match tokio::fs::OpenOptions::new().write(true).open(&path).await {
                    Ok(f) => f.set_len(text.len() as u64).await,
                    Err(e) => Err(e),
                }
            }
            Some(text) => tokio::fs::write(&path, text).await,
        };
        if let Err(e) = written {
            tracing::warn!(session = %id, error = %e, "could not cut the playlist back to what was written");
        }
        // A copy's segments are as long as its source's keyframes are apart:
        // go on from the time the kept ones end, a hair later so that ffmpeg
        // picks the keyframe there and not the one before.
        let (start_secs, start_millis, keyframe) = started;
        let resume = if reencodes || (start_secs == 0 && cut.kept_secs == 0.0) {
            None
        } else {
            let began = self
                .copy_began(id, &input, start_secs, start_millis, keyframe)
                .await;
            Some(began + cut.kept_secs + 0.05)
        };
        tracing::warn!(
            session = %id,
            kept_segments = kept.len(),
            "ffmpeg's segments are empty files: the scratch disk is full or failing"
        );
        if let Some(s) = self.sessions.lock().await.get_mut(id) {
            s.repair_resume_secs = resume;
            // It got further, so this is not a crash loop.
            if last_kept.is_some_and(|last| last >= first) {
                s.restarts = 0;
            }
        }
    }

    /// Whether the client of `id` still has segments ahead of the last one it
    /// fetched.
    async fn has_unplayed(&self, id: &str) -> bool {
        let (path, served) = match self.sessions.lock().await.get(id) {
            Some(s) => (s.manifest_path(), s.max_served_segment),
            None => return false,
        };
        let text = tokio::fs::read_to_string(path).await.unwrap_or_default();
        listed_segments(&text)
            .last()
            .is_some_and(|last| served.is_none_or(|s| last.1 > s))
    }

    /// Kill the current ffmpeg (if any) and respawn a fresh one for `id`.
    /// Used by the supervisor for both crash recovery and seek restarts; it is
    /// the ONLY respawn path, keeping the supervisor the sole Child owner.
    ///
    /// The resume position depends on `mode`:
    /// * [`RespawnMode::Seek`] — the session's `start_secs` was just set to
    ///   the seek target by `seek()`; honor it exactly.
    /// * [`RespawnMode::Crash`] — resume at the approximate FURTHEST-ENCODED
    ///   position (`spawn offset + segments_written × segment length`, derived
    ///   from the highest segment index in the session dir). Respawning at the
    ///   stale grant/seek offset silently rewound playback to the session's
    ///   start on every crash. A copy-remux on the grid, whose segments are as
    ///   long as the source's keyframes are apart, resumes instead on the
    ///   keyframe its playlist starts the next segment on (see
    ///   [`backfill_start`](Self::backfill_start)).
    ///
    /// Either way segment numbering continues from the furthest segment
    /// (`-start_number`), so numbering is MONOTONIC across respawns and a
    /// stale cached playlist can never alias an old segment name onto new
    /// media. The new spawn params are persisted to the session BEFORE the
    /// spawn so a further crash compounds from them and `SessionInfo` reports
    /// the real position.
    ///
    /// The session map is re-checked immediately before the dir is cleared AND
    /// again after the spawn, so a `stop()` racing this never has its removed
    /// dir recreated behind it (a leak on the bounded /scratch tmpfs) and never
    /// leaves an unsupervised encoder.
    async fn respawn(&self, id: &str, mode: RespawnMode) -> Respawn {
        let (
            input,
            plan,
            dir,
            start_secs,
            source_codec,
            source_profile,
            source_odd_size,
            source_avg_kbps,
            client_max_kbps,
            media_kind,
            prev_number,
            duration_secs,
            repair_resume_secs,
            fill_missing_ts,
            retry_untimed,
            start_millis,
            prev_hls_secs,
            backfill,
            copy_playlist_start,
        ) = {
            let mut guard = self.sessions.lock().await;
            let Some(s) = guard.get_mut(id) else {
                return Respawn::Gone;
            };
            (
                s.input_path.clone(),
                s.plan.clone(),
                s.dir.clone(),
                s.start_secs,
                s.source_codec.clone(),
                s.source_profile.clone(),
                s.source_odd_size,
                s.source_avg_kbps,
                s.client_max_kbps,
                s.info_kind.clone(),
                s.start_number,
                s.duration_secs,
                s.repair_resume_secs,
                s.fill_missing_ts,
                // Decided when the exit was seen (begin_untimed_retry).
                s.restart_refused,
                s.start_millis,
                s.hls_secs,
                // A backfill names the playlist segment to start with; only
                // the restart it asked for may take it.
                match mode {
                    RespawnMode::Seek => s
                        .backfill_segment
                        .take()
                        .map(|index| (s.playlist_start_secs.unwrap_or(s.start_secs), index)),
                    RespawnMode::Crash => None,
                },
                // The offset the playlist of a copy on the grid is made for:
                // a crashed one goes on with that playlist's next segment.
                match mode {
                    RespawnMode::Crash if s.on_grid && !s.plan.reencodes_video() => {
                        Some(s.playlist_start_secs.unwrap_or(s.start_secs))
                    }
                    _ => None,
                },
            )
        };
        let crash = matches!(mode, RespawnMode::Crash);
        let retry_untimed = crash && retry_untimed;
        let mut keyframe_secs = None;
        let mut hls_secs = None;
        let mut crashed_playlist_start = None;
        let grid = if crash {
            None
        } else if let Some((playlist_start, index)) = backfill {
            self.backfill_start(&input, duration_secs, playlist_start, index)
                .await
        } else {
            self.grid_start(&plan, &input, duration_secs, start_secs)
                .await
        };
        let (start_arg, next_number, spawn_secs, on_grid) = if retry_untimed {
            // Nothing was written, so there is no position to resume from:
            // the same stretch again, numbered and cut as it was.
            hls_secs = prev_hls_secs;
            (prev_number, prev_number, start_secs, None)
        } else if crash {
            let (start_arg, next) = crash_resume(&dir, prev_number, id).await;
            // A copy's segments run from keyframe to keyframe, not every
            // HLS_SEGMENT_SECS: it goes on at the keyframe its playlist starts
            // segment `next` on, cut as a backfill of that segment is, so the
            // files stay the ones the playlist names.
            let copy = match copy_playlist_start {
                Some(playlist_start) => {
                    self.backfill_start(&input, duration_secs, playlist_start, next)
                        .await
                }
                None => None,
            };
            let spawn_secs = match copy {
                Some(g) => {
                    keyframe_secs = g.keyframe_secs;
                    hls_secs = g.hls_secs;
                    crashed_playlist_start = copy_playlist_start;
                    g.secs
                }
                // A damage repair resumes where the playlist it cut ends;
                // any other crash at the encoder frontier.
                None => repair_resume_secs.map_or_else(
                    || crash_resume_secs(start_secs, prev_number, next),
                    |at| at as u64,
                ),
            };
            (start_arg, next, spawn_secs, None)
        } else if let Some(g) = grid {
            // A seek lands on the same absolute grid the native manifest lists.
            keyframe_secs = g.keyframe_secs;
            hls_secs = g.hls_secs;
            (g.number, g.number, g.secs, Some(true))
        } else {
            // No grid (copy-remux without a keyframe map): number past
            // everything written so stale on-disk playlist entries can't alias
            // new media. Derive the furthest-written segment BEFORE clearing.
            let next = max_segment_index(&dir)
                .await
                .map_or(prev_number, |m| m.saturating_add(1).max(prev_number));
            (next, next, start_secs, Some(false))
        };
        // Whole milliseconds, rounded down so the frame at the join is kept. A
        // later crash of the same child counts on from the same fraction.
        let start_millis = match repair_resume_secs {
            // On its playlist's keyframe, which no fraction of a second names.
            _ if crashed_playlist_start.is_some() => 0,
            Some(at) if crash => (at.fract() * 1000.0) as u32,
            _ if crash => start_millis,
            _ => 0,
        };
        {
            let mut guard = self.sessions.lock().await;
            let Some(s) = guard.get_mut(id) else {
                return Respawn::Gone;
            };
            s.start_secs = spawn_secs;
            s.start_millis = start_millis;
            s.keyframe_secs = keyframe_secs;
            s.hls_secs = hls_secs;
            s.start_number = next_number;
            s.repair_resume_secs = None;
            s.restart_refused = false;
            s.finished = false;
            if retry_untimed {
                // Nothing was written: there is no seam to mark.
            } else if crash {
                s.crash_junctions.push(next_number);
            } else {
                s.crash_junctions.clear();
                s.announced = Default::default();
                s.max_served_segment = None;
            }
            if let Some(on_grid) = on_grid {
                s.on_grid = on_grid;
            }
            // `start_secs` has moved on, and the files written so far are
            // that playlist's: it is the one made from here on too.
            if let Some(playlist_start) = crashed_playlist_start {
                s.playlist_start_secs.get_or_insert(playlist_start);
            }
        }
        // A seek starts another timeline: clear the main pipeline's outputs so
        // the fresh ffmpeg writes against a clean playlist. Without this,
        // `append_list` re-writes index.m3u8 referencing new segments while the
        // player may still hold the old list — stale media on every restart.
        // (Numbering continuity is preserved by `-start_number` above, not by
        // keeping old files around.) A SELECTIVE clear (not a whole-dir wipe)
        // so the one-shot sidecar assets subtitles.vtt / thumb_* / audio_* —
        // which only start() produces and a respawn never regenerates —
        // survive the restart. A crash continues the same timeline, so it
        // appends instead (see crash_resume).
        if !crash || retry_untimed {
            clear_pipeline_outputs(&dir, id).await;
        }
        if let Err(e) = tokio::fs::create_dir_all(&dir).await {
            tracing::warn!(session = %id, error = %e, "failed to recreate session dir for respawn");
            return Respawn::Failed;
        }
        match self
            .spawn_child(
                id,
                &input,
                &plan,
                &dir,
                spawn_secs,
                keyframe_secs,
                fill_missing_ts,
                source_codec.as_deref(),
                source_profile.as_deref(),
                source_odd_size,
                start_millis,
                source_avg_kbps,
                client_max_kbps,
                &media_kind,
                start_arg,
                hls_secs,
            )
            .await
        {
            Ok(mut child) => {
                // A stop() may have removed the session while we spawned; kill
                // the fresh child and clean the recreated dir rather than
                // leaving either behind.
                if !self.sessions.lock().await.contains_key(id) {
                    kill_child(&mut child, id).await;
                    remove_dir_logged(&dir, id, "respawn raced stop").await;
                    return Respawn::Gone;
                }
                Respawn::Ok(child)
            }
            Err(e) => {
                tracing::warn!(session = %id, error = %e, "ffmpeg respawn failed");
                Respawn::Failed
            }
        }
    }

    /// Supervisor task: the SOLE owner of this session's ffmpeg child. It
    /// watches for an UNEXPECTED exit and restarts with exponential backoff up
    /// to [`MAX_RESTARTS`], and services [`SessionCmd`]s from `seek()`/`stop()`
    /// — which never touch a process directly — killing/respawning the child
    /// itself so a kill always reaches the real process.
    fn spawn_supervisor(
        &self,
        id: SessionId,
        child: Child,
        mut ctl: mpsc::UnboundedReceiver<SessionCmd>,
    ) {
        let this = self.clone();
        tokio::spawn(async move {
            let mut slot = ChildSlot::Running(child);
            // When the CURRENT child was spawned, and how long the child that
            // most recently CRASHED had run. A long-enough run resets the
            // restart budget (see effective_restart_count); failed respawns
            // record ZERO so a permanently-broken respawn can never reset its
            // own budget into a retry livelock.
            let mut spawned_at = std::time::Instant::now();
            let mut last_run = Duration::ZERO;
            loop {
                slot = match slot {
                    ChildSlot::Running(mut child) => {
                        let mut watch = OutputWatch::default();
                        tokio::select! {
                            _ = this.until_write_fails(&id, &mut watch) => {
                                kill_child(&mut child, &id).await;
                                this.cut_unwritten(&id, &watch).await;
                                ChildSlot::ScratchFull
                            }
                            status = child.wait() => {
                                // A CLEAN exit (status 0) means ffmpeg reached
                                // EOF — the transcode is COMPLETE, not crashed.
                                // Restarting would re-run the whole title from
                                // seg_00000 and yank the segments the player is
                                // still draining; park instead and let the idle
                                // reaper (or a later seek) collect the session.
                                // But a full disk ends in a clean exit too.
                                if this.write_failed(&id, &mut watch, true).await {
                                    this.cut_unwritten(&id, &watch).await;
                                    ChildSlot::ScratchFull
                                } else if matches!(status.as_ref(), Ok(st) if st.success()) {
                                    tracing::info!(
                                        session = %id,
                                        "ffmpeg completed (clean exit); keeping segments for drain"
                                    );
                                    if let Some(s) = this.sessions.lock().await.get_mut(&id) {
                                        s.finished = true;
                                    }
                                    ChildSlot::Completed
                                } else {
                                    let code = status.as_ref().ok().and_then(|st| st.code());
                                    tracing::warn!(session = %id, ?code, "ffmpeg exited unexpectedly");
                                    // Before the backoff: see begin_damage_repair.
                                    // The order matters: a refused start
                                    // reads as damage too, and is retried as
                                    // a copy first (see begin_untimed_retry).
                                    // Like the repair, never on a signal kill.
                                    let failure = this.child_failure(&id).await;
                                    if code.is_some() && matches!(failure, ChildFailure::MissingVulkan) {
                                        tracing::warn!(session = %id, "Vulkan initialization failed; stopping Dolby Vision conversion");
                                        this.dolby_vision.lost_device();
                                        this.abort_sidecars(&id);
                                        let dir = this.sessions.lock().await.remove(&id).map(|session| session.dir);
                                        if let Some(dir) = dir {
                                            remove_dir_logged(&dir, &id, "Vulkan unavailable").await;
                                        }
                                        return;
                                    }
                                    let damage_line = matches!(failure, ChildFailure::Damage);
                                    if !(code.is_some() && this.begin_untimed_retry(&id).await) {
                                        this.begin_damage_repair(&id, code, damage_line).await;
                                    }
                                    last_run = spawned_at.elapsed();
                                    ChildSlot::Crashed
                                }
                            }
                            cmd = ctl.recv() => match cmd {
                                Some(SessionCmd::Restart { ack }) => {
                                    kill_child(&mut child, &id).await;
                                    match this.respawn(&id, RespawnMode::Seek).await {
                                        Respawn::Ok(new) => {
                                            let _ = ack.send(true);
                                            spawned_at = std::time::Instant::now();
                                            ChildSlot::Running(new)
                                        }
                                        Respawn::Failed => {
                                            let _ = ack.send(false);
                                            last_run = Duration::ZERO;
                                            ChildSlot::Crashed
                                        }
                                        Respawn::Gone => {
                                            let _ = ack.send(false);
                                            return;
                                        }
                                    }
                                }
                                Some(SessionCmd::Shutdown { ack }) => {
                                    kill_child(&mut child, &id).await;
                                    let _ = ack.send(());
                                    return;
                                }
                                // Session dropped without a Shutdown (defensive
                                // — stop() always sends one): don't orphan the
                                // encoder.
                                None => {
                                    kill_child(&mut child, &id).await;
                                    return;
                                }
                            }
                        }
                    }

                    // Transcode finished; nothing to watch. Only a command can
                    // change anything: a seek revives the session, a stop (or
                    // the session being dropped) ends it.
                    ChildSlot::Completed => match ctl.recv().await {
                        Some(SessionCmd::Restart { ack }) => {
                            match this.respawn(&id, RespawnMode::Seek).await {
                                Respawn::Ok(new) => {
                                    let _ = ack.send(true);
                                    spawned_at = std::time::Instant::now();
                                    ChildSlot::Running(new)
                                }
                                Respawn::Failed => {
                                    let _ = ack.send(false);
                                    last_run = Duration::ZERO;
                                    ChildSlot::Crashed
                                }
                                Respawn::Gone => {
                                    let _ = ack.send(false);
                                    return;
                                }
                            }
                        }
                        Some(SessionCmd::Shutdown { ack }) => {
                            let _ = ack.send(());
                            return;
                        }
                        None => return,
                    },

                    // The scratch disk took no more. Room comes back when a
                    // session somebody left is reaped (or this one is: stop()
                    // reaches it here). A client with segments still to play
                    // keeps its session however long that takes; one with
                    // none gets a 404 after a while and asks again.
                    ChildSlot::ScratchFull => {
                        let since = tokio::time::Instant::now();
                        let mut checks = tokio::time::interval(this.scratch.check_every);
                        loop {
                            tokio::select! {
                                _ = checks.tick() => {}
                                cmd = ctl.recv() => match cmd {
                                    Some(SessionCmd::Restart { ack }) => {
                                        match this.respawn(&id, RespawnMode::Seek).await {
                                            Respawn::Ok(new) => {
                                                let _ = ack.send(true);
                                                spawned_at = std::time::Instant::now();
                                                break ChildSlot::Running(new);
                                            }
                                            Respawn::Failed => {
                                                let _ = ack.send(false);
                                                last_run = Duration::ZERO;
                                                break ChildSlot::Crashed;
                                            }
                                            Respawn::Gone => {
                                                let _ = ack.send(false);
                                                return;
                                            }
                                        }
                                    }
                                    Some(SessionCmd::Shutdown { ack }) => {
                                        let _ = ack.send(());
                                        return;
                                    }
                                    None => return,
                                }
                            }
                            let dir = match this.sessions.lock().await.get(&id) {
                                Some(s) => s.dir.clone(),
                                None => return,
                            };
                            if (this.scratch.has_room)(&dir) {
                                last_run = Duration::ZERO;
                                break ChildSlot::Crashed;
                            }
                            if since.elapsed() >= this.scratch.give_up_after
                                && !this.has_unplayed(&id).await
                            {
                                tracing::warn!(
                                    session = %id,
                                    "the scratch disk stayed full; tearing down session"
                                );
                                this.sessions.lock().await.remove(&id);
                                remove_dir_logged(&dir, &id, "scratch-full teardown").await;
                                return;
                            }
                        }
                    }

                    // Crashed (or a respawn failed): retry with backoff under
                    // the restart cap, or tear the session down at the cap — a
                    // childless session must never sit idle holding its Permit.
                    ChildSlot::Crashed => {
                        let attempt = {
                            let mut guard = this.sessions.lock().await;
                            let Some(s) = guard.get_mut(&id) else { return };
                            // A sustained healthy run before this crash resets
                            // the budget: only consecutive short-lived children
                            // (a real crash-loop) accumulate toward the cap.
                            let reset = effective_restart_count(s.restarts, last_run);
                            if reset != s.restarts {
                                tracing::info!(
                                    session = %id,
                                    ran_secs = last_run.as_secs(),
                                    "child ran healthily before crashing; resetting restart budget"
                                );
                                s.restarts = reset;
                            }
                            if s.restarts >= MAX_RESTARTS {
                                tracing::warn!(
                                    session = %id,
                                    "ffmpeg exceeded restart cap; tearing down session"
                                );
                                let dir = s.dir.clone();
                                guard.remove(&id);
                                drop(guard);
                                remove_dir_logged(&dir, &id, "restart-cap teardown").await;
                                return;
                            }
                            s.restarts += 1;
                            s.restarts
                        };
                        // Consume the run measurement: a failed RESPAWN below
                        // re-enters this branch and must not reuse it.
                        last_run = Duration::ZERO;
                        // Exponential backoff: 100ms * 2^(attempt-1), capped at
                        // ~2s — but stay responsive to commands while waiting.
                        let backoff = Duration::from_millis(
                            100u64.saturating_mul(1 << (attempt - 1)).min(2_000),
                        );
                        tracing::warn!(session = %id, attempt, ?backoff, "restarting ffmpeg with backoff");
                        let mut pending_ack: Option<oneshot::Sender<bool>> = None;
                        tokio::select! {
                            _ = tokio::time::sleep(backoff) => {}
                            cmd = ctl.recv() => match cmd {
                                // A seek during backoff: respawn immediately
                                // (below) and ack with the outcome.
                                Some(SessionCmd::Restart { ack }) => pending_ack = Some(ack),
                                Some(SessionCmd::Shutdown { ack }) => {
                                    let _ = ack.send(());
                                    return;
                                }
                                None => return,
                            }
                        }
                        // A seek that landed during the backoff already updated
                        // start_secs to its target — honor it. A plain crash
                        // recovery resumes at the furthest-encoded position.
                        let mode = if pending_ack.is_some() {
                            RespawnMode::Seek
                        } else {
                            RespawnMode::Crash
                        };
                        let outcome = this.respawn(&id, mode).await;
                        if let Some(ack) = pending_ack {
                            let _ = ack.send(matches!(outcome, Respawn::Ok(_)));
                        }
                        match outcome {
                            Respawn::Ok(new) => {
                                spawned_at = std::time::Instant::now();
                                ChildSlot::Running(new)
                            }
                            Respawn::Failed => ChildSlot::Crashed,
                            Respawn::Gone => return,
                        }
                    }
                };
            }
        });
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
mod tests {
    use super::*;
    use crate::plan::{AudioOp, SubtitleOp, VideoOp};
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;

    fn remux_plan() -> TranscodePlan {
        TranscodePlan::Transcode {
            video: VideoOp::Copy,
            audio: AudioOp::Copy,
            subtitle: SubtitleOp::None,
            segment_format: crate::plan::SegmentFormat::MpegTs,
            audio_index: 0,
            extra_audio: Vec::new(),
            alt_audio: Vec::new(),
            reason: "test".into(),
        }
    }

    /// Write a shell stub that imitates ffmpeg: it writes a fake index.m3u8 +
    /// one segment into the session dir (last arg ending in index.m3u8), then
    /// sleeps so the supervisor sees a long-lived child. Only the main HLS
    /// pipeline's argv lands in args.txt; the thumbnail/sidecar passes share
    /// the dir and would otherwise clobber it. `mode` controls
    /// behavior: "run" sleeps forever, "crash_once"/"crash" exit non-zero.
    fn write_stub(dir: &std::path::Path, mode: &str) -> PathBuf {
        let path = dir.join("ffmpeg_stub.sh");
        let mut f = std::fs::File::create(&path).unwrap();
        // The stub finds the index.m3u8 path among its args (the final arg)
        // and writes a fake playlist + segment beside it. It also stands in
        // for the one-shot passes (thumbnails, audio renditions), which
        // `start` spawns before the main child: only the MAIN invocation
        // writes pid.txt, args.txt and seg_00000.ts, so a test waiting on one
        // of those is never answered by a pass that merely ran first.
        let script = format!(
            "#!/bin/sh\n\
             for a in \"$@\"; do last=\"$a\"; done\n\
             case \"$*\" in *lavfi*libplacebo*) exit 0;; esac\n\
             [ \"$last\" = - ] && exit 1\n\
             d=$(dirname \"$last\")\n\
             mkdir -p \"$d\"\n\
             main=no; case \"$last\" in */index.m3u8) main=yes;; esac\n\
             if [ $main = yes ]; then printf '%s' \"$$\" > \"$d/pid.txt\"; fi\n\
             if [ $main = yes ]; then {{ printf '%s\\n' \"$@\"; echo {ARGV_END}; }} > \"$d/args.txt\"; fi\n\
             case \"$last\" in *subtitles.vtt.partial)\n\
               printf 'WEBVTT\\n' > \"$last\"; exit 0;; esac\n\
             printf '#EXTM3U\\n#EXT-X-VERSION:3\\n' > \"$last\"\n\
             case \"$last\" in */audio_*.m3u8) {{ printf '%s\\n' \"$@\"; echo {ARGV_END}; }} > \"$d/audio_args.txt\";; esac\n\
             if [ $main = yes ]; then printf 'seg' > \"$d/seg_00000.ts\"; fi\n\
             if [ \"{mode}\" = crash ]; then exit 1; fi\n\
             sleep 30\n"
        );
        f.write_all(script.as_bytes()).unwrap();
        // Close the fd before chmod/exec to avoid an ETXTBSY race on exec.
        f.sync_all().unwrap();
        drop(f);
        let mut perms = std::fs::metadata(&path).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&path, perms).unwrap();
        path
    }

    fn manager_with_stub(tmp: &tempfile::TempDir, stub: PathBuf) -> SessionManager {
        SessionManager::new(
            Limiter::new(Caps {
                max_total: 4,
                max_cpu: 4,
            }),
            stub.to_string_lossy().into_owned(),
            tmp.path().join("sessions"),
            HwEncoder::VideoToolbox, // non-CPU so we don't trip the cpu cap
        )
    }

    fn opts(input: &str) -> StartOpts {
        StartOpts {
            source_avg_kbps: None,
            client_max_kbps: None,
            media_kind: "movie".into(),
            media_id: 7,
            sub: "plex:42".into(),
            input_path: input.into(),
            plan: remux_plan(),
            start_secs: 0,
            source_codec: None,
            source_profile: None,
            source_odd_size: false,
            source_hdr: false,
            duration_secs: None,
            owner: None,
            device: None,
            subtitle: None,
            audio_tracks: Vec::new(),
            subtitle_tracks: Vec::new(),
        }
    }

    #[tokio::test]
    async fn grant_deadline_while_queued_cannot_create_an_orphan_session() {
        let tmp = tempfile::tempdir().unwrap();
        let mgr = manager_with_stub(&tmp, write_stub(tmp.path(), "run"));
        let options = opts("/lib/queued.mkv");
        let gate = Arc::new(Mutex::new(()));
        mgr.start_gates
            .lock()
            .await
            .insert(SessionManager::coalesce_key(&options), gate.clone());
        let lock = gate.lock().await;
        let until = tokio::time::Instant::now() + Duration::from_millis(50);
        let outcome = tokio::time::timeout(
            Duration::from_secs(2),
            mgr.start_grant(options, false, Some(until)),
        )
        .await
        .expect("the admission queue must observe the grant deadline");
        assert!(matches!(outcome, Err(StartError::PlanningTimeout)));
        drop(lock);
        assert!(mgr.is_empty().await);
        assert_eq!(mgr.limiter().active(), (0, 0));
    }

    #[test]
    fn dolby_vision_device_errors_are_specific_to_vulkan_initialization() {
        assert!(vulkan_init_failed(
            "[Vulkan @ 0x0] Unable to open the libvulkan library!"
        ));
        assert!(vulkan_init_failed(
            "Failed to set value 'vulkan=vk' for option 'init_hw_device': invalid argument"
        ));
        assert!(!vulkan_init_failed(
            "Failed to set value 'vaapi' for option 'init_hw_device'"
        ));
        assert!(!vulkan_init_failed(
            "title : Unable to open the libvulkan library!"
        ));
    }

    #[tokio::test]
    async fn hot_dirs_are_newest_first_deduped_and_bounded() {
        let tmp = tempfile::tempdir().unwrap();
        let mgr = manager_with_stub(&tmp, write_stub(tmp.path(), "run"));

        mgr.note_hot_dir(PathBuf::from("/media/A")).await;
        mgr.note_hot_dir(PathBuf::from("/media/B")).await;
        assert_eq!(
            mgr.hot_dirs.lock().await.front().unwrap(),
            &PathBuf::from("/media/B"),
            "most-recent dir is warmed first"
        );

        // Re-playing A promotes it to the front WITHOUT a duplicate entry.
        mgr.note_hot_dir(PathBuf::from("/media/A")).await;
        {
            let hot = mgr.hot_dirs.lock().await;
            assert_eq!(hot.front().unwrap(), &PathBuf::from("/media/A"));
            assert_eq!(
                hot.iter()
                    .filter(|d| *d == &PathBuf::from("/media/A"))
                    .count(),
                1
            );
            assert_eq!(hot.len(), 2);
        }

        // Bounded so an unbounded play history can't grow the queue without limit.
        for i in 0..20 {
            mgr.note_hot_dir(PathBuf::from(format!("/media/s{i}")))
                .await;
        }
        let hot = mgr.hot_dirs.lock().await;
        assert_eq!(hot.len(), 12);
        assert_eq!(hot.front().unwrap(), &PathBuf::from("/media/s19"));
    }

    // ponytail: 1000x10ms (10s) ceiling, not the prior 200x10ms (2s) — real
    // subprocess scheduling under `cargo test`'s full-suite parallelism can
    // exceed 2s and flake these polls even though the code under test is
    // correct; widen if a loaded CI box still flakes.
    async fn wait_for<F>(mut cond: F)
    where
        F: FnMut() -> bool,
    {
        for _ in 0..1000 {
            if cond() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("condition not met within timeout");
    }

    /// Read the pid the stub wrote into the session dir (polling — the stub
    /// writes it asynchronously after spawn).
    async fn read_stub_pid(dir: &std::path::Path) -> i32 {
        let path = dir.join("pid.txt");
        for _ in 0..1000 {
            if let Ok(s) = std::fs::read_to_string(&path)
                && let Ok(pid) = s.trim().parse::<i32>()
            {
                return pid;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("stub never wrote pid.txt");
    }

    /// Like [`read_stub_pid`] but waits until pid.txt holds a DIFFERENT pid than
    /// `prev`. The pre-respawn clear is now selective (it preserves sidecars and
    /// other non-pipeline files, pid.txt among them), so a respawn no longer
    /// deletes the previous child's pid.txt before the fresh child overwrites it
    /// — a bare re-read can catch the stale value. Poll for the change instead.
    async fn read_stub_pid_changed(dir: &std::path::Path, prev: i32) -> i32 {
        let path = dir.join("pid.txt");
        for _ in 0..1000 {
            if let Ok(s) = std::fs::read_to_string(&path)
                && let Ok(pid) = s.trim().parse::<i32>()
                && pid != prev
            {
                return pid;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("stub never wrote a new pid.txt");
    }

    /// True while `pid` is signalable. tokio reaps a killed child inside the
    /// supervisor's `wait()`, so a dead stub disappears (ESRCH) promptly.
    fn process_alive(pid: i32) -> bool {
        unsafe { libc::kill(pid, 0) == 0 }
    }

    #[tokio::test]
    async fn start_writes_manifest_and_registers_session() {
        let tmp = tempfile::tempdir().unwrap();
        let stub = write_stub(tmp.path(), "run");
        let mgr = manager_with_stub(&tmp, stub);

        let id = mgr.start(opts("/lib/movie.mkv")).await.unwrap();
        assert_eq!(mgr.len().await, 1);

        let manifest = mgr.manifest_path(&id).await.unwrap();
        // The stub writes the playlist asynchronously; poll for it.
        wait_for(|| manifest.exists()).await;
        let body = std::fs::read_to_string(&manifest).unwrap();
        assert!(body.contains("#EXTM3U"), "fake playlist written");

        mgr.stop(&id).await;
        assert!(mgr.is_empty().await);
        // Tmpdir is cleaned on stop.
        assert!(!manifest.exists());
    }

    #[tokio::test]
    async fn start_extracts_sidecar_subtitle_when_index_present() {
        // With a selected subtitle index, start kicks the detached one-shot
        // extraction; the stub (invoked with subtitles.vtt as its last/output
        // arg) writes that file into the session dir. It is served by the same
        // asset route as the segments (subtitles.vtt passes the safe-name gate).
        let tmp = tempfile::tempdir().unwrap();
        let mgr = manager_with_stub(&tmp, write_stub(tmp.path(), "run"));

        let mut o = opts("/lib/movie.mkv");
        o.subtitle = Some(SidecarSubtitle {
            source_index: 2,
            language: None,
            forced: false,
        });
        let id = mgr.start(o).await.unwrap();

        let vtt = mgr.asset_path(&id, SIDECAR_SUBTITLE_NAME).await.unwrap();
        wait_for(|| vtt.exists()).await;

        mgr.stop(&id).await;
    }

    // 2026-11-22: a large remux's sidecar takes ~42 s, so the native master
    // leaves its subtitle rendition out on that first play. The cues are
    // cached, and the next play (here after a transcoder restart, whose boot
    // sweep must keep the cache) has subtitles.vtt the moment start returns.
    #[tokio::test]
    async fn sidecar_subtitle_is_cached_for_the_next_play() {
        let tmp = tempfile::tempdir().unwrap();
        let source = tmp.path().join("movie.mkv");
        std::fs::write(&source, b"source bytes").unwrap();
        let subtitled = || {
            let mut o = opts(&source.to_string_lossy());
            o.subtitle = Some(SidecarSubtitle {
                source_index: 2,
                language: Some("eng".into()),
                forced: false,
            });
            o
        };

        let fast_dir = tmp.path().join("fast");
        std::fs::create_dir_all(&fast_dir).unwrap();
        let first = manager_with_stub(&tmp, write_stub(&fast_dir, "run"));
        let id = first.start(subtitled()).await.unwrap();
        let vtt = first.asset_path(&id, SIDECAR_SUBTITLE_NAME).await.unwrap();
        wait_for(|| vtt.exists()).await;
        let cache = tmp
            .path()
            .join("sessions")
            .join(crate::subcache::SUBCACHE_DIRNAME);
        // The published entry, not the `.json.tmp` an atomic write passes through:
        // stop aborts a store still in flight.
        wait_for(|| {
            std::fs::read_dir(&cache)
                .map(|d| {
                    d.flatten()
                        .any(|e| e.path().extension().is_some_and(|x| x == "json"))
                })
                .unwrap_or(false)
        })
        .await;
        first.stop(&id).await;

        // After a restart the extraction would never finish: only the cache can
        // put subtitles.vtt in place.
        let slow_dir = tmp.path().join("slow");
        std::fs::create_dir_all(&slow_dir).unwrap();
        let slow = write_stub(&slow_dir, "run");
        let script = std::fs::read_to_string(&slow).unwrap();
        let never = script.replace(
            "printf 'WEBVTT\\n' > \"$last\"; exit 0;;",
            "sleep 30; exit 0;;",
        );
        assert_ne!(script, never, "the stub's sidecar branch must be replaced");
        std::fs::write(&slow, never).unwrap();
        let second = manager_with_stub(&tmp, slow);
        second.sweep_scratch_on_boot().await;
        assert!(cache.exists(), "the boot sweep keeps the subtitle cache");

        let id = second.start(subtitled()).await.unwrap();
        let vtt = second.asset_path(&id, SIDECAR_SUBTITLE_NAME).await.unwrap();
        assert!(
            vtt.exists(),
            "a cached sidecar is in place before start returns"
        );
        assert_eq!(std::fs::read_to_string(&vtt).unwrap(), "WEBVTT\n");
        second.stop(&id).await;
    }

    // A title cached by a release that stored one stream per entry keeps its
    // subtitle on the next play: the old entry is published at once, and the
    // one pass then adds the other streams.
    #[tokio::test]
    async fn a_single_stream_cache_entry_is_served_before_start_returns() {
        let tmp = tempfile::tempdir().unwrap();
        let source = tmp.path().join("movie.mkv");
        std::fs::write(&source, b"source bytes").unwrap();
        let cache = tmp
            .path()
            .join("sessions")
            .join(crate::subcache::SUBCACHE_DIRNAME);
        let old = "WEBVTT\n\n00:00:01.000 --> 00:00:02.000\nfrom the old cache\n";
        crate::subcache::store(&cache, &source, 2, old.into()).await;
        // The extraction never finishes here: only the cache can serve.
        let stub = write_stub(tmp.path(), "run");
        let script = std::fs::read_to_string(&stub).unwrap();
        std::fs::write(
            &stub,
            script.replace(
                "printf 'WEBVTT\\n' > \"$last\"; exit 0;;",
                "sleep 30; exit 0;;",
            ),
        )
        .unwrap();
        let mgr = manager_with_stub(&tmp, stub);
        let mut o = opts(&source.to_string_lossy());
        o.subtitle = Some(SidecarSubtitle {
            source_index: 2,
            language: Some("eng".into()),
            forced: false,
        });
        o.subtitle_tracks = vec![
            TextStream {
                index: 2,
                language: Some("eng".into()),
                title: None,
                forced: false,
                sdh: false,
            },
            TextStream {
                index: 3,
                language: Some("spa".into()),
                title: None,
                forced: false,
                sdh: false,
            },
        ];

        let id = mgr.start(o).await.unwrap();

        let vtt = mgr.asset_path(&id, SIDECAR_SUBTITLE_NAME).await.unwrap();
        assert_eq!(std::fs::read_to_string(&vtt).unwrap(), old);
        let (ready, pending) = mgr.subtitles(&id).await.unwrap();
        assert_eq!(ready.len(), 1);
        assert_eq!(ready[0].key, "emb-2");
        assert!(pending, "the other stream is still being extracted");
        let track = mgr.subtitle_track_path(&id, "emb-2").await.unwrap();
        assert_eq!(std::fs::read_to_string(track).unwrap(), old);
        assert!(mgr.subtitle_track_path(&id, "emb-3").await.is_none());
        assert!(
            mgr.subtitle_track_path(&id, "../index.m3u8")
                .await
                .is_none()
        );

        mgr.stop(&id).await;
        assert!(mgr.subtitles(&id).await.is_none());
    }

    #[tokio::test]
    async fn start_without_subtitle_index_writes_no_sidecar() {
        // No selected subtitle → no extraction is spawned, so subtitles.vtt is
        // never created even though the main session is fully up.
        let tmp = tempfile::tempdir().unwrap();
        let mgr = manager_with_stub(&tmp, write_stub(tmp.path(), "run"));

        let id = mgr.start(opts("/lib/movie.mkv")).await.unwrap();
        let vtt = mgr.asset_path(&id, SIDECAR_SUBTITLE_NAME).await.unwrap();

        // Once the main manifest is up the session is fully started; the sidecar
        // must NOT exist (nothing was asked to extract).
        let manifest = mgr.manifest_path(&id).await.unwrap();
        wait_for(|| manifest.exists()).await;
        assert!(!vtt.exists(), "no sidecar without a selected subtitle");

        mgr.stop(&id).await;
    }

    // 2026-10-26: the warmer walked into `.pokemon_foreign_quarantine` and
    // re-read its 288 AVIs every pass.
    #[tokio::test]
    async fn the_warmer_skips_hidden_folders() {
        let tmp = tempfile::tempdir().unwrap();
        let media = tmp.path().join("media");
        for dir in ["Show/Season 1", ".quarantine/Season 1"] {
            std::fs::create_dir_all(media.join(dir)).unwrap();
        }
        std::fs::write(media.join("Show/Season 1/e1.avi"), b"").unwrap();
        std::fs::write(media.join(".quarantine/Season 1/e1.avi"), b"").unwrap();
        let mgr = manager_with_stub(&tmp, write_stub(tmp.path(), "run"))
            .with_media_roots(vec![media.clone()]);

        let files = mgr.collect_video_files().await;
        assert_eq!(
            files,
            vec![media.join("Show/Season 1/e1.avi").to_string_lossy()]
        );
    }

    #[tokio::test]
    async fn start_confines_source_path_to_media_roots() {
        let tmp = tempfile::tempdir().unwrap();
        let media = tmp.path().join("media");
        std::fs::create_dir_all(&media).unwrap();
        let mgr = manager_with_stub(&tmp, write_stub(tmp.path(), "run"))
            .with_media_roots(vec![media.clone()]);

        // A path under the configured root is allowed.
        let inside = media.join("movie.mkv");
        let id = mgr
            .start(opts(inside.to_str().unwrap()))
            .await
            .expect("path under media root must be allowed");
        mgr.stop(&id).await;

        // An absolute path outside the root is rejected (would read e.g.
        // /etc/passwd or a Plex token file on the container).
        let err = mgr
            .start(opts("/etc/passwd"))
            .await
            .expect_err("path outside media root must be Forbidden");
        assert!(matches!(err, StartError::Forbidden(_)), "got {err:?}");

        // A `../` traversal that escapes the root is rejected too.
        let escape = media.join("../../etc/passwd");
        let err = mgr
            .start(opts(escape.to_str().unwrap()))
            .await
            .expect_err("../ traversal must be Forbidden");
        assert!(matches!(err, StartError::Forbidden(_)), "got {err:?}");

        assert!(mgr.is_empty().await, "no rejected start may leak a session");
    }

    #[tokio::test]
    async fn start_without_media_roots_allows_any_path() {
        // Confinement is opt-in: with no roots configured the manager preserves
        // the prior behavior (dev / tests pass arbitrary paths).
        let tmp = tempfile::tempdir().unwrap();
        let mgr = manager_with_stub(&tmp, write_stub(tmp.path(), "run"));
        let id = mgr
            .start(opts("/anywhere/at/all.mkv"))
            .await
            .expect("no roots configured => no confinement");
        mgr.stop(&id).await;
    }

    #[tokio::test]
    async fn heartbeat_refreshes_last_seen() {
        let tmp = tempfile::tempdir().unwrap();
        let mgr = manager_with_stub(&tmp, write_stub(tmp.path(), "run"));
        let id = mgr.start(opts("/lib/a.mkv")).await.unwrap();

        let before = mgr.list().await[0].last_seen;
        // Force a stale last_seen, then heartbeat and confirm it advances past it.
        {
            let mut g = mgr.sessions.lock().await;
            g.get_mut(&id).unwrap().last_seen = before.saturating_sub(100);
        }
        assert!(mgr.heartbeat(&id).await, "live session heartbeat succeeds");
        let after = mgr.list().await[0].last_seen;
        assert!(after >= before, "heartbeat must refresh last_seen");
        mgr.stop(&id).await;
        // A reaped/unknown session reports the death instead of pretending ok.
        assert!(!mgr.heartbeat(&id).await, "dead session heartbeat is false");
    }

    #[tokio::test]
    async fn seek_respawns_with_new_offset() {
        let tmp = tempfile::tempdir().unwrap();
        let mgr = manager_with_stub(&tmp, write_stub(tmp.path(), "run"));
        let id = mgr.start(opts("/lib/a.mkv")).await.unwrap();
        // Wait until the first child has written its playlist.
        let manifest = mgr.manifest_path(&id).await.unwrap();
        wait_for(|| manifest.exists()).await;

        assert!(mgr.seek(&id, 120).await, "seek must succeed");
        let info = &mgr.list().await[0];
        assert_eq!(info.start_secs, 120, "seek updates the offset");
        // Session is still alive (respawned), not torn down.
        assert_eq!(mgr.len().await, 1);
        // The respawned child rewrites the cleared playlist.
        wait_for(|| manifest.exists()).await;
        mgr.stop(&id).await;
    }

    #[tokio::test]
    async fn respawn_preserves_one_shot_sidecar_assets() {
        // Regression: a Seek/Crash respawn wiped the WHOLE session dir, deleting
        // the one-shot sidecar assets (subtitles.vtt, thumb_*, audio_*) that only
        // start() produces and a respawn never regenerates — so subtitles /
        // scrub thumbnails / alt-audio silently died for the rest of the session.
        // The pre-respawn clear must remove only the main pipeline's outputs and
        // leave every sidecar intact.
        let tmp = tempfile::tempdir().unwrap();
        let mgr = manager_with_stub(&tmp, write_stub(tmp.path(), "run"));
        let id = mgr.start(opts("/lib/a.mkv")).await.unwrap();
        let manifest = mgr.manifest_path(&id).await.unwrap();
        wait_for(|| manifest.exists()).await;
        let dir = manifest.parent().unwrap().to_path_buf();

        // The sidecar assets the one-shot passes would have written, plus a
        // stale main-pipeline segment that the clear MUST remove.
        let vtt = dir.join("subtitles.vtt");
        let track = dir.join(track_file_name("emb-2"));
        std::fs::write(&track, "WEBVTT\n").unwrap();
        let partial = dir.join("subtitles.vtt.partial");
        let thumb = dir.join("thumb_00003.ts");
        let audio_pl = dir.join("audio_1.m3u8");
        let stale_seg = dir.join("seg_00009.ts");
        std::fs::write(&vtt, "WEBVTT\n").unwrap();
        std::fs::write(&partial, "WEBVTT partial\n").unwrap();
        std::fs::write(&thumb, "iframe").unwrap();
        std::fs::write(&audio_pl, "#EXTM3U\n").unwrap();
        std::fs::write(&stale_seg, "old").unwrap();

        assert!(mgr.seek(&id, 120).await, "seek must succeed");
        // The respawn rewrites the playlist; poll until it reappears so the
        // clear has definitely run before we assert.
        wait_for(|| manifest.exists()).await;

        assert!(vtt.exists(), "subtitles.vtt must survive the respawn");
        assert!(track.exists(), "a prepared track must survive the respawn");
        assert!(
            partial.exists(),
            "an in-progress subtitles.vtt.partial must survive the respawn"
        );
        assert!(thumb.exists(), "trickplay thumb must survive the respawn");
        assert!(
            audio_pl.exists(),
            "alt-audio rendition playlist must survive the respawn"
        );
        // The stale main-pipeline segment is still cleared.
        assert!(
            !stale_seg.exists(),
            "a stale seg_*.ts must be removed by the pre-respawn clear"
        );

        mgr.stop(&id).await;
    }

    #[tokio::test]
    async fn seek_terminates_previous_ffmpeg() {
        // Regression: seek used to take the Child out of the session map, but
        // the supervisor held the real handle across wait() — so the "kill"
        // found None and the OLD ffmpeg kept writing absolute-path segments
        // into the freshly-cleared dir alongside the new one. The supervisor
        // must kill the real process before the respawn touches the dir.
        let tmp = tempfile::tempdir().unwrap();
        let mgr = manager_with_stub(&tmp, write_stub(tmp.path(), "run"));
        let id = mgr.start(opts("/lib/a.mkv")).await.unwrap();
        let dir = mgr.manifest_path(&id).await.unwrap();
        let dir = dir.parent().unwrap().to_path_buf();

        let old_pid = read_stub_pid(&dir).await;
        assert!(process_alive(old_pid), "first ffmpeg must be running");

        assert!(mgr.seek(&id, 90).await, "seek must succeed");
        // The first ffmpeg is dead by the time seek returns (kill + reap happen
        // before the respawn's ack); poll defensively for slow reaping.
        wait_for(|| !process_alive(old_pid)).await;

        // Exactly one fresh ffmpeg is running in the cleared dir.
        let new_pid = read_stub_pid_changed(&dir, old_pid).await;
        assert_ne!(new_pid, old_pid, "respawn must be a different process");
        assert!(process_alive(new_pid), "respawned ffmpeg must be running");
        assert_eq!(mgr.list().await[0].start_secs, 90);

        mgr.stop(&id).await;
    }

    #[tokio::test]
    async fn stop_terminates_ffmpeg_and_removes_dir() {
        // Regression: stop() had the same take-from-the-map no-op kill, leaving
        // the encoder running (GPU/CPU + tmpfs writes) with the session gone.
        let tmp = tempfile::tempdir().unwrap();
        let mgr = manager_with_stub(&tmp, write_stub(tmp.path(), "run"));
        let id = mgr.start(opts("/lib/a.mkv")).await.unwrap();
        let dir = mgr.manifest_path(&id).await.unwrap();
        let dir = dir.parent().unwrap().to_path_buf();
        let pid = read_stub_pid(&dir).await;
        assert!(process_alive(pid));

        mgr.stop(&id).await;
        wait_for(|| !process_alive(pid)).await;
        assert!(!dir.exists(), "session dir must be removed after the kill");
        assert!(mgr.is_empty().await);
    }

    #[tokio::test]
    async fn failed_respawn_tears_down_session_at_restart_cap() {
        // Regression: a childless session (failed seek respawn) used to spin at
        // 50ms forever, holding its concurrency Permit. The supervisor must
        // keep retrying under the restart cap and tear the session down at it.
        let tmp = tempfile::tempdir().unwrap();
        let stub = write_stub(tmp.path(), "run");
        let mgr = manager_with_stub(&tmp, stub.clone());
        let id = mgr.start(opts("/lib/a.mkv")).await.unwrap();
        let manifest = mgr.manifest_path(&id).await.unwrap();
        wait_for(|| manifest.exists()).await;

        // Make every respawn fail: the ffmpeg binary vanishes.
        std::fs::remove_file(&stub).unwrap();
        assert!(
            !mgr.seek(&id, 60).await,
            "seek must report the failed respawn"
        );
        // Cap'd retries (100+200+400ms backoff) then teardown — not an
        // immortal childless session. Poll generously.
        for _ in 0..2000 {
            if mgr.is_empty().await {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            mgr.is_empty().await,
            "childless session must be torn down at the restart cap"
        );
    }

    #[tokio::test]
    async fn stop_during_crash_backoff_leaves_no_dir() {
        // Regression: the crash-restart path used to clear + recreate the
        // session dir BEFORE re-checking the map, so a stop() landing during
        // the backoff had its dir resurrected behind it — a leak on the
        // bounded /scratch tmpfs. The respawn now re-checks the map around the
        // dir work and cleans up when it lost the race.
        let tmp = tempfile::tempdir().unwrap();
        let mgr = manager_with_stub(&tmp, write_stub(tmp.path(), "crash"));
        let id = mgr.start(opts("/lib/a.mkv")).await.unwrap();
        let dir = mgr.manifest_path(&id).await.unwrap();
        let dir = dir.parent().unwrap().to_path_buf();

        // Stop while the crashing child's supervisor is somewhere in its
        // crash → backoff → respawn cycle.
        mgr.stop(&id).await;
        assert!(mgr.is_empty().await);

        // Give any in-flight respawn time to finish losing the race, then the
        // dir must be gone (and stay gone).
        tokio::time::sleep(Duration::from_millis(1_000)).await;
        assert!(!dir.exists(), "stopped session's dir must not be recreated");
    }

    #[tokio::test]
    async fn duplicate_grant_coalesces_onto_one_session_no_orphan() {
        // Two IDENTICAL grants (same kind/id/sub/path/offset) back-to-back —
        // e.g. a double-tap, or the app re-requesting a title whose previous
        // session is still draining. They must COALESCE onto a single live
        // session: the second returns the first's id, spawns no second ffmpeg,
        // and burns no second concurrency slot. (Previously they minted two
        // distinct sessions; with DV on the single CPU slot that 503'd the
        // user's own re-tap as "temporarily unavailable".)
        let tmp = tempfile::tempdir().unwrap();
        let mgr = manager_with_stub(&tmp, write_stub(tmp.path(), "run"));
        let a = mgr.start(opts("/lib/a.mkv")).await.unwrap();
        let b = mgr.start(opts("/lib/a.mkv")).await.unwrap();
        assert_eq!(a, b, "identical grants must coalesce to the same session");
        assert_eq!(mgr.len().await, 1, "no second session is created");

        // One encoder, one slot — nothing orphaned.
        let dir_a = mgr.manifest_path(&a).await.unwrap();
        let pid_a = read_stub_pid(dir_a.parent().unwrap()).await;
        assert!(process_alive(pid_a));
        assert_eq!(mgr.limiter().active().0, 1, "exactly one slot held");

        mgr.stop(&a).await;
        wait_for(|| !process_alive(pid_a)).await;
        assert!(mgr.is_empty().await);
        assert_eq!(mgr.limiter().active(), (0, 0), "the single slot is freed");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_thumbnail_misses_convert_once() {
        // A burst of requests for one thumbnail must not start an ffmpeg each
        // (the conversions bypass the transcode caps): they queue, the rest
        // find the JPEG already made.
        let tmp = tempfile::tempdir().unwrap();
        let stub = tmp.path().join("jpg_stub.sh");
        std::fs::write(
            &stub,
            "#!/bin/sh\n\
             for a in \"$@\"; do last=\"$a\"; done\n\
             [ \"$last\" = - ] && exit 1\n\
             d=$(dirname \"$last\")\n\
             mkdir -p \"$d\"\n\
             case \"$last\" in *.partial)\n\
               echo x >> \"$d/jpg_calls\"; sleep 0.2; printf JPEG > \"$last\"; exit 0;; esac\n\
             printf '#EXTM3U\\n' > \"$last\"\n\
             sleep 30\n",
        )
        .unwrap();
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mgr = Arc::new(manager_with_stub(&tmp, stub));
        let id = mgr.start(opts("/lib/a.mkv")).await.unwrap();
        let ts = mgr.asset_path(&id, "thumb_00001.ts").await.unwrap();
        std::fs::write(&ts, b"ts").unwrap();

        let mut set = tokio::task::JoinSet::new();
        for _ in 0..20 {
            let (mgr, id) = (mgr.clone(), id.clone());
            set.spawn(async move { mgr.thumb_jpeg(&id, "thumb_00001.jpg").await });
        }
        while let Some(ok) = set.join_next().await {
            assert!(ok.unwrap(), "every request gets the thumbnail");
        }
        let calls = std::fs::read_to_string(ts.with_file_name("jpg_calls"))
            .unwrap()
            .lines()
            .count();
        assert_eq!(calls, 1, "20 concurrent misses ran {calls} conversions");
        mgr.stop(&id).await;
    }

    #[tokio::test]
    async fn same_offset_grant_with_other_options_supersedes_instead_of_reusing() {
        // A Quality change re-granted at the same second, or another client
        // whose plan differs (alt-audio renditions vs not), must not be handed
        // the live session built for the old options.
        let tmp = tempfile::tempdir().unwrap();
        let mgr = manager_with_stub(&tmp, write_stub(tmp.path(), "run"));
        let a = mgr.start(opts("/lib/a.mkv")).await.unwrap();
        let mut capped = opts("/lib/a.mkv");
        capped.client_max_kbps = Some(4_000);
        let b = mgr.start(capped.clone()).await.unwrap();
        assert_ne!(
            a, b,
            "a new bitrate cap must not reuse the uncapped session"
        );
        assert_eq!(
            mgr.len().await,
            1,
            "the old session is superseded, not kept"
        );

        let mut other_plan = capped;
        if let TranscodePlan::Transcode { reason, .. } = &mut other_plan.plan {
            *reason = "other".into();
        }
        let c = mgr.start(other_plan).await.unwrap();
        assert_ne!(b, c, "a different plan must not reuse the session");
        assert_eq!(mgr.len().await, 1);
        mgr.stop(&c).await;
    }

    #[tokio::test]
    async fn distinct_titles_in_same_second_get_distinct_sessions_no_orphan() {
        // The orphan-prevention property still holds for genuinely DIFFERENT
        // titles started in the same wall-clock second: the monotonic sequence
        // suffix makes their ids unique, so neither map insert displaces the
        // other (which would orphan a still-encoding ffmpeg).
        let tmp = tempfile::tempdir().unwrap();
        let mgr = manager_with_stub(&tmp, write_stub(tmp.path(), "run"));
        let a = mgr.start(opts("/lib/a.mkv")).await.unwrap();
        let b = mgr.start(opts("/lib/b.mkv")).await.unwrap();
        assert_ne!(a, b, "distinct titles must mint distinct ids");
        assert_eq!(mgr.len().await, 2, "both sessions must be live");

        let dir_a = mgr.manifest_path(&a).await.unwrap();
        let dir_b = mgr.manifest_path(&b).await.unwrap();
        assert_ne!(dir_a, dir_b);
        let pid_a = read_stub_pid(dir_a.parent().unwrap()).await;
        let pid_b = read_stub_pid(dir_b.parent().unwrap()).await;
        assert_ne!(pid_a, pid_b);
        assert!(process_alive(pid_a) && process_alive(pid_b));

        mgr.stop(&a).await;
        wait_for(|| !process_alive(pid_a)).await;
        assert!(process_alive(pid_b), "stopping a must not touch b");
        mgr.stop(&b).await;
        wait_for(|| !process_alive(pid_b)).await;
        assert!(mgr.is_empty().await);
    }

    #[tokio::test]
    async fn stop_kills_a_running_sidecar_job() {
        // 2026-10-16 review item 18: detached sidecar passes (subtitles, thumbs,
        // alt audio) ran on tasks stop() never reached, so they kept demuxing
        // the source after the session was gone.
        let tmp = tempfile::tempdir().unwrap();
        let stub = tmp.path().join("ffmpeg_slow_sidecar.sh");
        std::fs::write(
            &stub,
            "#!/bin/sh\n\
             for a in \"$@\"; do last=\"$a\"; done\n\
             [ \"$last\" = - ] && exit 1\n\
             d=$(dirname \"$last\")\n\
             mkdir -p \"$d\"\n\
             case \"$last\" in *subtitles.vtt.partial)\n\
               echo $$ > \"$d/sidecar.pid\"; exec sleep 30;; esac\n\
             printf '#EXTM3U\\n' > \"$last\"\n\
             sleep 30\n",
        )
        .unwrap();
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mgr = manager_with_stub(&tmp, stub);
        let mut o = opts("/lib/a.mkv");
        o.subtitle = Some(SidecarSubtitle {
            source_index: 2,
            language: None,
            forced: false,
        });
        let id = mgr.start(o).await.unwrap();
        let dir = mgr
            .manifest_path(&id)
            .await
            .unwrap()
            .parent()
            .unwrap()
            .to_path_buf();
        let pid_file = dir.join("sidecar.pid");
        wait_for(|| std::fs::read_to_string(&pid_file).is_ok_and(|p| !p.trim().is_empty())).await;
        let pid: i32 = std::fs::read_to_string(&pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();

        mgr.stop(&id).await;
        wait_for(|| !process_alive(pid)).await;
    }

    #[tokio::test]
    async fn crash_respawn_keeps_finished_segments_and_marks_the_seam() {
        // 2026-10-16 review item 16: crash recovery deleted every segment and
        // resumed at the encoder frontier, so a player behind it 404'd (native)
        // or jumped minutes ahead (web). Finished segments are the same
        // timeline and stay; only the unlisted, half-written newest one goes.
        let tmp = tempfile::tempdir().unwrap();
        let mgr = manager_with_stub(&tmp, write_stub(tmp.path(), "run"));
        let id = mgr.start(encode_opts_id("/lib/a.mkv", 7)).await.unwrap();
        let dir = mgr
            .manifest_path(&id)
            .await
            .unwrap()
            .parent()
            .unwrap()
            .to_path_buf();
        wait_for(|| dir.join("args.txt").exists()).await;
        std::fs::remove_file(dir.join("args.txt")).unwrap();
        let mut listed = String::from("#EXTM3U\n");
        for i in 10..16u64 {
            std::fs::write(dir.join(format!("seg_{i:05}.ts")), b"seg").unwrap();
            if i < 15 {
                listed.push_str(&format!("#EXTINF:2.0,\nseg_{i:05}.ts\n"));
            }
        }
        std::fs::write(dir.join("index.m3u8"), listed).unwrap();

        let Respawn::Ok(mut child) = mgr.respawn(&id, RespawnMode::Crash).await else {
            panic!("crash respawn failed")
        };
        for i in 10..15 {
            assert!(
                dir.join(format!("seg_{i:05}.ts")).exists(),
                "finished segment {i} must survive"
            );
        }
        assert!(
            !dir.join("seg_00015.ts").exists(),
            "the half-written segment is re-encoded"
        );
        let args = wait_for_args(&dir.join("args.txt"), |a| {
            a.iter().any(|s| s == "-start_number")
        })
        .await
        .join("\n");
        // An appending ffmpeg numbers from -start_number plus parsed segments: 10 + 5.
        assert!(args.contains("-start_number\n10\n"), "{args}");
        assert!(args.contains("append_list"), "{args}");
        assert_eq!(mgr.sessions.lock().await[&id].crash_junctions, vec![15]);
        kill_child(&mut child, &id).await;
        mgr.stop(&id).await;
    }

    #[tokio::test]
    async fn duplicate_grant_at_an_off_grid_offset_coalesces() {
        // 2026-10-16 review item 15: the session stored the offset rounded to
        // the segment grid (125 -> 124) and compared it with the requested
        // one, so an identical resume grant read as a new offset and stopped
        // the live session instead of reusing it.
        let tmp = tempfile::tempdir().unwrap();
        let mgr = manager_with_stub(&tmp, write_stub(tmp.path(), "run"));
        let resume = || StartOpts {
            start_secs: 125,
            ..encode_opts_id("/lib/a.mkv", 7)
        };
        let a = mgr.start(resume()).await.unwrap();
        let b = mgr.start(resume()).await.unwrap();
        assert_eq!(
            a, b,
            "an identical off-grid resume grant must reuse the session"
        );
        assert_eq!(mgr.len().await, 1);
        mgr.stop(&a).await;
    }

    #[tokio::test]
    async fn a_holders_stop_leaves_the_session_to_the_others() {
        // Identical grants share a session, and nothing tells a retry from a
        // second device of the same account, so each grant is a holder: one
        // of them stopping must not end the session for the other.
        // (2026-12-26: a second device's stop ended the film on an Apple TV.)
        let tmp = tempfile::tempdir().unwrap();
        let mgr = manager_with_stub(&tmp, write_stub(tmp.path(), "run"));
        let tv = mgr.start(opts("/lib/a.mkv")).await.unwrap();
        let phone = mgr.start(opts("/lib/a.mkv")).await.unwrap();
        assert_eq!(tv, phone, "identical grants share one session");
        let dir = mgr.manifest_path(&tv).await.unwrap();
        let pid = read_stub_pid(dir.parent().unwrap()).await;

        mgr.release(&phone).await;
        assert!(process_alive(pid), "the encoder keeps running for the TV");
        assert!(
            mgr.heartbeat(&tv).await,
            "and the TV's session is still there"
        );
        assert_eq!(mgr.limiter().active().0, 1);

        mgr.release(&tv).await;
        wait_for(|| !process_alive(pid)).await;
        assert!(mgr.is_empty().await, "the last holder's stop ends it");
        assert_eq!(mgr.limiter().active(), (0, 0), "and frees its slot");
        mgr.release(&tv).await; // stopping a session that is gone is a no-op
    }

    #[tokio::test]
    async fn a_lone_holders_stop_frees_the_slot_at_once() {
        // One client, one grant, one stop: nothing waits for the idle reap.
        // ONE slot in the house, so a slot still held would refuse the next
        // title.
        let tmp = tempfile::tempdir().unwrap();
        let mgr = SessionManager::new(
            Limiter::new(Caps {
                max_total: 1,
                max_cpu: 1,
            }),
            write_stub(tmp.path(), "run").to_string_lossy().into_owned(),
            tmp.path().join("s"),
            HwEncoder::VideoToolbox,
        );
        let id = mgr.start(opts("/lib/a.mkv")).await.unwrap();
        mgr.release(&id).await;
        assert!(mgr.is_empty().await);
        let next = mgr
            .start(opts("/lib/c.mkv"))
            .await
            .expect("the slot is free for the next title");
        mgr.stop(&next).await;
    }

    #[tokio::test]
    async fn a_holder_that_never_stops_is_ended_by_the_idle_reap() {
        // A client granted twice that stops once (a reply it never saw, a
        // crash and a reopen) leaves a holder nobody will give up. The session
        // then lasts until the idle reap, like any abandoned one, and no
        // longer.
        let tmp = tempfile::tempdir().unwrap();
        let mgr = manager_with_stub(&tmp, write_stub(tmp.path(), "run"));
        let id = mgr.start(opts("/lib/a.mkv")).await.unwrap();
        mgr.start(opts("/lib/a.mkv")).await.unwrap();
        mgr.release(&id).await;
        assert_eq!(mgr.len().await, 1, "one holder is still counted");

        mgr.age_for_test(&id, IDLE_TIMEOUT.as_secs() + 1).await;
        assert_eq!(mgr.sweep_idle().await, vec![id]);
        assert!(mgr.is_empty().await);
        assert_eq!(mgr.limiter().active(), (0, 0));
    }

    #[tokio::test]
    async fn a_coalesced_grant_is_a_sign_of_life() {
        // A grant that joins a session one second from its idle reap must not
        // have it reaped before the new client's first request.
        let tmp = tempfile::tempdir().unwrap();
        let mgr = manager_with_stub(&tmp, write_stub(tmp.path(), "run"));
        let id = mgr.start(opts("/lib/a.mkv")).await.unwrap();
        mgr.age_for_test(&id, IDLE_TIMEOUT.as_secs() - 1).await;
        assert_eq!(mgr.start(opts("/lib/a.mkv")).await.unwrap(), id);
        mgr.age_for_test(&id, 2).await;
        assert!(mgr.sweep_idle().await.is_empty());
        mgr.stop(&id).await;
    }

    #[tokio::test]
    async fn a_grant_does_not_join_a_session_its_last_holder_left() {
        // Between the last holder's stop and the teardown the session is
        // still in the map. A grant landing then gets a session of its own,
        // never an id that is about to die.
        let tmp = tempfile::tempdir().unwrap();
        let mgr = manager_with_stub(&tmp, write_stub(tmp.path(), "run"));
        let leaving = mgr.start(opts("/lib/a.mkv")).await.unwrap();
        mgr.sessions.lock().await.get_mut(&leaving).unwrap().holders = 0;
        let fresh = mgr.start(opts("/lib/a.mkv")).await.unwrap();
        assert_ne!(leaving, fresh);
        mgr.stop(&leaving).await;
        mgr.stop(&fresh).await;
    }

    #[tokio::test]
    async fn a_supersede_ends_a_session_whatever_its_holders() {
        // A grant at another offset still takes the slot of the session it
        // supersedes when two grants hold that one: with one CPU slot, a
        // session left running would refuse the new grant.
        let tmp = tempfile::tempdir().unwrap();
        let mgr = SessionManager::new(
            Limiter::new(Caps {
                max_total: 4,
                max_cpu: 1,
            }),
            write_stub(tmp.path(), "run").to_string_lossy().into_owned(),
            tmp.path().join("s"),
            HwEncoder::Cpu,
        );
        let first = mgr.start(encode_opts_id("/lib/a.mkv", 7)).await.unwrap();
        let again = mgr.start(encode_opts_id("/lib/a.mkv", 7)).await.unwrap();
        assert_eq!(first, again);
        let resumed = StartOpts {
            start_secs: 120,
            ..encode_opts_id("/lib/a.mkv", 7)
        };
        let second = mgr
            .start(resumed)
            .await
            .expect("a new offset supersedes a session two grants hold");
        assert_ne!(first, second);
        assert_eq!(mgr.len().await, 1);
        assert_eq!(mgr.limiter().active(), (1, 1));
        mgr.stop(&second).await;
    }

    #[tokio::test]
    async fn regrant_at_new_offset_supersedes_stale_session_freeing_the_slot() {
        // A re-open of the SAME title at a DIFFERENT resume offset (the user
        // backed out mid-watch, then resumed) must SUPERSEDE the stale session:
        // stop it (freeing its slot) and start fresh at the new offset — never
        // 503 against a single CPU slot the abandoned session still pins. Use
        // max_cpu=1 with a CPU re-encode so a leaked slot would force Busy.
        let tmp = tempfile::tempdir().unwrap();
        let mgr = SessionManager::new(
            Limiter::new(Caps {
                max_total: 4,
                max_cpu: 1,
            }),
            write_stub(tmp.path(), "run").to_string_lossy().into_owned(),
            tmp.path().join("s"),
            HwEncoder::Cpu,
        );
        let first = mgr.start(encode_opts_id("/lib/a.mkv", 7)).await.unwrap();
        let resumed = StartOpts {
            start_secs: 120,
            source_profile: None,
            source_odd_size: false,
            source_hdr: false,
            ..encode_opts_id("/lib/a.mkv", 7)
        };
        let second = mgr
            .start(resumed)
            .await
            .expect("resume at a new offset must supersede, not 503");
        assert_ne!(first, second, "supersede starts a fresh session");
        assert_eq!(mgr.len().await, 1, "the stale session was stopped");
        assert_eq!(
            mgr.limiter().active(),
            (1, 1),
            "exactly one CPU slot held after supersede"
        );
        mgr.stop(&second).await;
    }

    /// `opts` as granted to the paired device `device`.
    fn on_device(device: &str, opts: StartOpts) -> StartOpts {
        StartOpts {
            device: Some(device.into()),
            ..opts
        }
    }

    #[tokio::test]
    async fn another_device_resuming_elsewhere_leaves_the_first_devices_session() {
        // 2026-12-26: a phone that opened the film an Apple TV was playing, at
        // another resume point, superseded the TV's session and ended the
        // film there. A supersede is within one device: the phone gets a
        // session of its own.
        let tmp = tempfile::tempdir().unwrap();
        let mgr = manager_with_stub(&tmp, write_stub(tmp.path(), "run"));
        let tv = mgr
            .start(on_device("tv", opts("/lib/a.mkv")))
            .await
            .unwrap();
        let dir = mgr.manifest_path(&tv).await.unwrap();
        let pid = read_stub_pid(dir.parent().unwrap()).await;

        let resumed = StartOpts {
            start_secs: 120,
            ..opts("/lib/a.mkv")
        };
        let phone = mgr.start(on_device("phone", resumed)).await.unwrap();
        assert_ne!(tv, phone, "the phone plays a session of its own");
        // Other options (a bitrate cap) are another plan, not a supersede.
        let capped = StartOpts {
            client_max_kbps: Some(2_000),
            ..opts("/lib/a.mkv")
        };
        let tablet = mgr.start(on_device("tablet", capped)).await.unwrap();
        assert_eq!(mgr.len().await, 3, "nobody's session was replaced");
        assert!(process_alive(pid), "the TV's encoder keeps running");
        assert!(mgr.heartbeat(&tv).await, "and its session is still there");
        for id in [tv, phone, tablet] {
            mgr.stop(&id).await;
        }
    }

    #[tokio::test]
    async fn two_devices_granted_alike_do_not_share_a_session() {
        // Identical grants from two devices used to be handed one session, so
        // a scrub on one (a backfill restarts the encoder) moved the stream
        // under the other. Each device has its own encoder to restart, and
        // its stop ends its own session at once.
        let tmp = tempfile::tempdir().unwrap();
        let mgr = manager_with_stub(&tmp, write_stub(tmp.path(), "run"));
        let tv = mgr
            .start(on_device("tv", opts("/lib/a.mkv")))
            .await
            .unwrap();
        let phone = mgr
            .start(on_device("phone", opts("/lib/a.mkv")))
            .await
            .unwrap();
        assert_ne!(tv, phone, "one session per device");
        let pid_of = async |id: &str| {
            let dir = mgr.manifest_path(id).await.unwrap();
            read_stub_pid(dir.parent().unwrap()).await
        };
        let (tv_pid, phone_pid) = (pid_of(&tv).await, pid_of(&phone).await);
        assert_ne!(tv_pid, phone_pid, "and one encoder per device");
        assert_eq!(mgr.limiter().active().0, 2);

        assert!(
            mgr.seek(&phone, 300).await,
            "the phone moves its own encoder"
        );
        assert_eq!(pid_of(&tv).await, tv_pid, "the TV's was not restarted");

        mgr.release(&phone).await;
        assert_eq!(mgr.len().await, 1, "the phone's stop ends its session");
        assert!(process_alive(tv_pid), "and leaves the TV's running");
        assert_eq!(mgr.limiter().active().0, 1);
        mgr.stop(&tv).await;
    }

    #[tokio::test]
    async fn a_second_device_is_refused_when_no_slot_is_free_and_the_first_plays_on() {
        // ONE CPU slot and a CPU re-encode. The second device's grant used to
        // take the slot by superseding the first device's session; now it is
        // refused as busy (503 transcoder_busy on the route), like a grant
        // for any other title, and the first device plays on.
        let tmp = tempfile::tempdir().unwrap();
        let mgr = SessionManager::new(
            Limiter::new(Caps {
                max_total: 4,
                max_cpu: 1,
            }),
            write_stub(tmp.path(), "run").to_string_lossy().into_owned(),
            tmp.path().join("s"),
            HwEncoder::Cpu,
        );
        let tv = mgr
            .start(on_device("tv", encode_opts_id("/lib/a.mkv", 7)))
            .await
            .unwrap();
        let dir = mgr.manifest_path(&tv).await.unwrap();
        let pid = read_stub_pid(dir.parent().unwrap()).await;

        let resumed = StartOpts {
            start_secs: 120,
            ..encode_opts_id("/lib/a.mkv", 7)
        };
        let err = mgr.start(on_device("phone", resumed)).await.unwrap_err();
        assert!(
            matches!(err, StartError::Busy(Busy { cpu_cap: true })),
            "the second device is told the house is full: {err:?}"
        );
        assert!(process_alive(pid), "the TV's encoder keeps running");
        assert!(mgr.heartbeat(&tv).await);
        assert_eq!(mgr.len().await, 1);
        assert_eq!(mgr.limiter().active(), (1, 1));
        mgr.stop(&tv).await;
    }

    #[tokio::test]
    async fn one_device_still_reuses_and_supersedes_its_own_session() {
        // Within a device nothing changes: a repeated grant reuses the
        // session, and one at a new offset replaces it and takes its slot.
        let tmp = tempfile::tempdir().unwrap();
        let mgr = SessionManager::new(
            Limiter::new(Caps {
                max_total: 4,
                max_cpu: 1,
            }),
            write_stub(tmp.path(), "run").to_string_lossy().into_owned(),
            tmp.path().join("s"),
            HwEncoder::Cpu,
        );
        let tv = || on_device("tv", encode_opts_id("/lib/a.mkv", 7));
        let first = mgr.start(tv()).await.unwrap();
        assert_eq!(mgr.start(tv()).await.unwrap(), first, "a retry reuses it");
        let resumed = StartOpts {
            start_secs: 120,
            ..tv()
        };
        let second = mgr
            .start(resumed)
            .await
            .expect("the device's own new offset supersedes, not 503");
        assert_ne!(first, second);
        assert_eq!(mgr.len().await, 1);
        assert_eq!(mgr.limiter().active(), (1, 1));
        mgr.stop(&second).await;
    }

    #[tokio::test]
    async fn a_grant_naming_no_device_leaves_a_devices_session_alone() {
        // A browser's cookie session names no device. Its grant shares and
        // supersedes among grants like it, as before, and never touches the
        // session of a paired device.
        let tmp = tempfile::tempdir().unwrap();
        let mgr = manager_with_stub(&tmp, write_stub(tmp.path(), "run"));
        let tv = mgr
            .start(on_device("tv", opts("/lib/a.mkv")))
            .await
            .unwrap();
        let browser = mgr.start(opts("/lib/a.mkv")).await.unwrap();
        assert_ne!(tv, browser, "the browser does not join the TV's session");
        let other_tab = mgr.start(opts("/lib/a.mkv")).await.unwrap();
        assert_eq!(browser, other_tab, "two grants without a device share");

        let resumed = || StartOpts {
            start_secs: 120,
            ..opts("/lib/a.mkv")
        };
        let moved = mgr.start(resumed()).await.unwrap();
        assert_ne!(moved, browser);
        assert_eq!(mgr.len().await, 2, "the browser's own session was replaced");
        assert!(mgr.heartbeat(&tv).await, "the TV's was not");

        // And the TV's grant at that offset does not join the browser's.
        let tv_again = mgr.start(on_device("tv", resumed())).await.unwrap();
        assert_ne!(tv_again, moved);
        assert!(!mgr.heartbeat(&tv).await, "it replaced the TV's own");
        mgr.stop(&moved).await;
        mgr.stop(&tv_again).await;
    }

    #[test]
    fn a_framecrc_listing_gives_the_first_packets_time() {
        let listing = "#software: Lavf61.7.100\n#tb 0: 1/1000\n#media_type 0: video\n\
                       0,       8250,       8333,       41,     1234, 0x1\n";
        assert_eq!(first_packet_secs(listing), Some(8.333));
        assert_eq!(first_packet_secs("#tb 0: 1/1000\n"), None);
        assert_eq!(first_packet_secs(""), None);
    }

    const DYING_PLAYLIST: &str = "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:2\n\
        #EXT-X-MEDIA-SEQUENCE:0\n#EXT-X-PLAYLIST-TYPE:EVENT\n\
        #EXTINF:2.000000,\nseg_00000.ts\n#EXTINF:2.000000,\nseg_00001.ts\n\
        #EXTINF:2.000000,\nseg_00002.ts\n#EXTINF:1.107000,\nseg_00003.ts\n#EXT-X-ENDLIST\n";

    #[test]
    fn damage_cut_drops_the_dying_segment_and_the_one_before_it() {
        // What ffmpeg leaves when it dies on a damaged packet 1.1 s into
        // segment 3 (shape captured from rig case t-corrupt-packets-mkv).
        let cut = plan_damage_cut(DYING_PLAYLIST, 0, None);
        let kept = cut.playlist.expect("segments 0 and 1 stay");
        assert!(
            kept.ends_with("#EXTINF:2.000000,\nseg_00001.ts\n"),
            "{kept}"
        );
        assert!(!kept.contains("seg_00002.ts"), "{kept}");
        assert!(!kept.contains("ENDLIST"), "{kept}");
        // Resume exactly where the kept media ends: nothing is skipped.
        assert_eq!(cut.kept_secs, 4.0);
    }

    #[test]
    fn damage_cut_never_replaces_a_segment_a_client_fetched() {
        // Segment 2 was fetched: only the dying segment 3 is written again.
        let cut = plan_damage_cut(DYING_PLAYLIST, 0, Some(2));
        let kept = cut.playlist.unwrap();
        assert!(kept.ends_with("seg_00002.ts\n"), "{kept}");
        assert_eq!(cut.kept_secs, 6.0);
        // Even the dying segment was fetched: every entry stays as it is,
        // only ENDLIST goes, and the resume is the end of what was written
        // (to the millisecond, so nothing is skipped or repeated).
        let cut = plan_damage_cut(DYING_PLAYLIST, 0, Some(3));
        let kept = cut.playlist.unwrap();
        assert!(
            kept.ends_with("#EXTINF:1.107000,\nseg_00003.ts\n"),
            "{kept}"
        );
        assert!(!kept.contains("ENDLIST"), "{kept}");
        assert!((cut.kept_secs - 7.107).abs() < 1e-9, "{}", cut.kept_secs);
    }

    #[test]
    fn damage_cut_leaves_an_earlier_childs_segments_alone() {
        // The current child began at segment 3 (an earlier respawn): the cut
        // stops there, and only this child's media counts toward the resume.
        let cut = plan_damage_cut(DYING_PLAYLIST, 3, None);
        assert!(cut.playlist.unwrap().ends_with("seg_00002.ts\n"));
        assert_eq!(cut.kept_secs, 0.0);
        let cut = plan_damage_cut(DYING_PLAYLIST, 1, None);
        assert!(cut.playlist.unwrap().ends_with("seg_00001.ts\n"));
        assert_eq!(cut.kept_secs, 2.0);
    }

    #[test]
    fn damage_cut_of_a_first_segment_death_starts_over() {
        // Rig case t-corrupt-keyframe-mkv: the child dies 0.12 s into
        // segment 1, and the damage began in segment 0.
        let text = "#EXTM3U\n#EXT-X-PLAYLIST-TYPE:EVENT\n#EXTINF:2.000000,\nseg_00000.ts\n\
                    #EXTINF:0.123000,\nseg_00001.ts\n#EXT-X-ENDLIST\n";
        assert_eq!(
            plan_damage_cut(text, 0, None),
            DamageCut {
                playlist: None,
                kept_secs: 0.0
            }
        );
        // No playlist at all (died before listing anything).
        assert_eq!(
            plan_damage_cut("", 0, None),
            DamageCut {
                playlist: None,
                kept_secs: 0.0
            }
        );
    }

    /// Stub ffmpeg for the damage tests: its FIRST run leaves what a
    /// copy-remux leaves when it dies on a damaged packet (four listed
    /// segments, the last truncated, ENDLIST, the stderr line, exit 183);
    /// every later run records its argv in `args2.txt` and stays up.
    fn write_damage_stub(dir: &std::path::Path) -> PathBuf {
        // ffmpeg 6.1: the muxer's line, exit 183 (AVERROR_INVALIDDATA).
        write_damage_stub_as(
            dir,
            "echo '[mpegts @ 0x1] Error applying bitstream filters to an output packet for stream #0: Invalid data found when processing input' >&2",
            183,
        )
    }

    /// `on_death` is shell run by the first child just before it exits with
    /// `exit` (what it prints on stderr).
    fn write_damage_stub_as(dir: &std::path::Path, on_death: &str, exit: i32) -> PathBuf {
        let path = dir.join("ffmpeg_damage_stub.sh");
        let script = "#!/bin/sh\n\
            for a in \"$@\"; do last=\"$a\"; done\n\
            [ \"$last\" = - ] && exit 1\n\
            d=$(dirname \"$last\")\n\
            mkdir -p \"$d\"\n\
            case \"$last\" in */index.m3u8) ;; *) exit 0;; esac\n\
            if [ -f \"$d/ran_once\" ]; then\n\
              { printf '%s\\n' \"$@\"; echo --argv-end--; } > \"$d/args2.txt\"\n\
              sleep 30\n\
              exit 0\n\
            fi\n\
            for i in 0 1 2 3; do printf 'seg' > \"$d/seg_0000$i.ts\"; done\n\
            printf '#EXTM3U\\n#EXT-X-PLAYLIST-TYPE:EVENT\\n#EXTINF:2.000000,\\nseg_00000.ts\\n#EXTINF:2.000000,\\nseg_00001.ts\\n#EXTINF:2.000000,\\nseg_00002.ts\\n#EXTINF:1.107000,\\nseg_00003.ts\\n#EXT-X-ENDLIST\\n' > \"$last\"\n\
            if [ -f \"$d/../hold\" ]; then while [ -f \"$d/../hold\" ]; do sleep 0.02; done; fi\n\
            touch \"$d/ran_once\"\n\
            ON_DEATH\n\
            exit EXIT_CODE\n"
            .replace("ON_DEATH", on_death)
            .replace("EXIT_CODE", &exit.to_string());
        let mut f = std::fs::File::create(&path).unwrap();
        f.write_all(script.as_bytes()).unwrap();
        f.sync_all().unwrap();
        drop(f);
        let mut perms = std::fs::metadata(&path).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&path, perms).unwrap();
        path
    }

    fn h264_remux_opts(input: &str) -> StartOpts {
        StartOpts {
            source_codec: Some("h264".into()),
            ..remux_opts_id(input, 7)
        }
    }

    #[tokio::test]
    async fn a_healthy_copy_remux_argv_is_what_it_always_was() {
        // The damage handling must cost an undamaged title nothing: same
        // argv as `ffmpeg_args_for` builds, stream copy both ways.
        let tmp = tempfile::tempdir().unwrap();
        let mgr = manager_with_stub(&tmp, write_stub(tmp.path(), "run"));
        let id = mgr.start(h264_remux_opts("/lib/a.mkv")).await.unwrap();
        let dir = session_dir(&mgr, &id).await;
        let args = wait_for_args(&dir.join("args.txt"), |a| a.iter().any(|s| s == "-i")).await;
        let expected = ffmpeg_args_for(&ArgSpec {
            plan: &remux_plan(),
            input: "/lib/a.mkv",
            session_dir: &dir.to_string_lossy(),
            start_secs: 0,
            keyframe_secs: None,
            encoder: HwEncoder::VideoToolbox,
            hw_decode: false,
            source_codec: Some("h264"),
            media_kind: "movie",
            start_number: 0,
            source_avg_kbps: None,
            client_max_kbps: None,
            source_odd_size: false,
            fill_missing_ts: false,
            start_millis: 0,
        });
        assert_eq!(args, expected);
        assert!(args.join(" ").contains("-c:v copy -c:a copy"));
        mgr.stop(&id).await;
    }

    async fn session_dir(mgr: &SessionManager, id: &str) -> PathBuf {
        mgr.manifest_path(id)
            .await
            .unwrap()
            .parent()
            .unwrap()
            .to_path_buf()
    }

    #[tokio::test]
    async fn damaged_copy_is_respawned_tolerant_from_the_damaged_segment() {
        // Rig cases t-corrupt-packets-mkv / t-corrupt-keyframe-mkv. Before:
        // the respawn kept the truncated segment, skipped to the next 2 s
        // boundary with the SAME argv, and died again.
        let tmp = tempfile::tempdir().unwrap();
        let mgr = manager_with_stub(&tmp, write_damage_stub(tmp.path()));
        let id = mgr.start(h264_remux_opts("/lib/a.mkv")).await.unwrap();
        let dir = session_dir(&mgr, &id).await;
        let args = wait_for_args(&dir.join("args2.txt"), |a| a.iter().any(|s| s == "-i"))
            .await
            .join("\n");
        // Resumes where the kept segments (0 and 1) end, not a segment later.
        assert!(args.contains("-ss\n4\n"), "{args}");
        // Video and audio are decoded and re-encoded (the stub manager's
        // encoder is VideoToolbox), appending to the playlist.
        assert!(args.contains("-c:v\nh264_videotoolbox\n"), "{args}");
        assert!(!args.contains("-c:v\ncopy"), "{args}");
        assert!(args.contains("-c:a\naac\n"), "{args}");
        assert!(args.contains("append_list"), "{args}");
        // The damaged tail is off the playlist and off the disk.
        let playlist = std::fs::read_to_string(dir.join("index.m3u8")).unwrap();
        assert!(playlist.ends_with("seg_00001.ts\n"), "{playlist}");
        assert!(!playlist.contains("ENDLIST"), "{playlist}");
        assert!(dir.join("seg_00001.ts").exists());
        assert!(!dir.join("seg_00002.ts").exists());
        assert!(!dir.join("seg_00003.ts").exists());
        // Admitted as a copy (no CPU slot), it now counts as a CPU transcode
        // (VideoToolbox is not the full-HW pipeline), and frees both on stop.
        assert_eq!(mgr.limiter.active(), (1, 1));
        mgr.stop(&id).await;
        assert_eq!(mgr.limiter.active(), (0, 0));
    }

    // A warm resume copies from its keyframe exactly (-ss keyframe - 2 ms,
    // -copypriorss 0), so that keyframe is where a repair counts on from: not
    // the whole second the session records, and not what ffmpeg lands on when
    // asked for that second.
    #[tokio::test]
    async fn a_repair_of_a_warm_resume_counts_on_from_its_keyframe() {
        let tmp = tempfile::tempdir().unwrap();
        let mgr = manager_with_stub(&tmp, write_damage_stub(tmp.path()));
        let input = tmp.path().join("warm.mkv");
        std::fs::write(&input, b"x").unwrap();
        crate::keyframes::seed_for_test(
            &mgr.cache_root,
            &input,
            vec![0.0, 2.5, 5.25, 7.75, 10.5, 13.0, 15.5, 18.0],
        )
        .await;
        let id = mgr
            .start(StartOpts {
                start_secs: 6,
                duration_secs: Some(20),
                ..h264_remux_opts(input.to_str().unwrap())
            })
            .await
            .unwrap();
        let dir = session_dir(&mgr, &id).await;
        let args = wait_for_args(&dir.join("args2.txt"), |a| a.iter().any(|s| s == "-i")).await;
        // The copy began at 5.25 s, as segment 2. The stub lists segments 0
        // to 3, none of them this child's to keep, so the repair starts where
        // the copy did: 5.25 s, not the 6 s the session records.
        let ss = args[args.iter().position(|s| s == "-ss").expect("-ss") + 1].clone();
        assert_eq!(ss, "5.250", "{args:?}");
        mgr.stop(&id).await;
    }

    #[tokio::test]
    async fn damage_is_recognised_when_ffmpeg_5_1_exits_1() {
        // ffmpeg 5.1.9 (Debian bookworm, what production runs) exits 1 on the
        // rig's damaged fixtures, not 183, and ends with this line. Without
        // the stderr check the repair would never run there.
        let tmp = tempfile::tempdir().unwrap();
        let stub = write_damage_stub_as(
            tmp.path(),
            "echo 'av_interleaved_write_frame(): Invalid data found when processing input' >&2",
            1,
        );
        let mgr = manager_with_stub(&tmp, stub);
        let id = mgr.start(h264_remux_opts("/lib/a.mkv")).await.unwrap();
        let dir = session_dir(&mgr, &id).await;
        let args = wait_for_args(&dir.join("args2.txt"), |a| a.iter().any(|s| s == "-i"))
            .await
            .join("\n");
        assert!(args.contains("-ss\n4\n"), "{args}");
        assert!(args.contains("-c:v\nh264_videotoolbox\n"), "{args}");
        assert!(args.contains("-c:a\naac\n"), "{args}");
        let playlist = std::fs::read_to_string(dir.join("index.m3u8")).unwrap();
        assert!(playlist.ends_with("seg_00001.ts\n"), "{playlist}");
        mgr.stop(&id).await;
        assert!(mgr.stderr_watch.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn damage_is_not_repaired_under_a_whole_title_playlist() {
        // A native client that already holds the synthesized whole-title
        // playlist (keyframe grid, never re-read) must not get 2 s re-encoded
        // segments under the names it was promised: the session keeps the
        // plain crash respawn, a stream copy.
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join("sessions")).unwrap();
        let hold = tmp.path().join("sessions").join("hold");
        std::fs::write(&hold, b"").unwrap();
        let mgr = manager_with_stub(&tmp, write_damage_stub(tmp.path()));
        let id = mgr.start(h264_remux_opts("/lib/a.mkv")).await.unwrap();
        let dir = session_dir(&mgr, &id).await;
        wait_for(|| dir.join("index.m3u8").exists()).await;
        mgr.sessions
            .lock()
            .await
            .get_mut(&id)
            .unwrap()
            .whole_title_playlist_served = true;
        std::fs::remove_file(&hold).unwrap();
        let args = wait_for_args(&dir.join("args2.txt"), |a| a.iter().any(|s| s == "-i"))
            .await
            .join("\n");
        assert!(args.contains("-c:v\ncopy\n-c:a\ncopy\n"), "{args}");
        let guard = mgr.sessions.lock().await;
        let s = guard.get(&id).expect("session still there");
        assert!(!s.tolerant);
        assert!(!s._permit.as_ref().unwrap().is_cpu());
        drop(guard);
        mgr.stop(&id).await;
    }

    #[test]
    fn endlist_is_removed_and_nothing_else() {
        let live = b"#EXTM3U\n#EXTINF:2.0,\nseg_00000.ts\n".to_vec();
        assert_eq!(without_endlist(live.clone()), live);
        let mut ended = live.clone();
        ended.extend_from_slice(b"#EXT-X-ENDLIST\n");
        assert_eq!(without_endlist(ended), live);
    }

    #[tokio::test]
    async fn damage_repair_keeps_an_announced_segment_before_the_client_fetches_it() {
        let tmp = tempfile::tempdir().unwrap();
        let hold = tmp.path().join("sessions/hold");
        std::fs::create_dir_all(hold.parent().unwrap()).unwrap();
        std::fs::write(&hold, b"").unwrap();
        let mgr = manager_with_stub(&tmp, write_damage_stub(tmp.path()));
        let id = mgr.start(h264_remux_opts("/lib/movie.mkv")).await.unwrap();
        let dir = session_dir(&mgr, &id).await;
        let path = dir.join("index.m3u8");
        wait_for(|| std::fs::read_to_string(&path).is_ok_and(|s| s.contains("#EXT-X-ENDLIST")))
            .await;
        // First read announces segment 2. Even before a GET for its bytes,
        // its discontinuity sequence is part of the client's timeline.
        let growing = DYING_PLAYLIST.split_once("#EXTINF:1.107").unwrap().0;
        std::fs::write(&path, growing).unwrap();
        let read =
            async || String::from_utf8(mgr.media_playlist(&id).await.unwrap().unwrap()).unwrap();
        assert_eq!(read().await, growing);
        std::fs::write(&path, DYING_PLAYLIST).unwrap();
        std::fs::remove_file(&hold).unwrap();
        let args = wait_for_args(&dir.join("args2.txt"), |a| a.iter().any(|s| s == "-i")).await;
        assert!(args.join("\n").contains("-ss\n6\n"), "{args:?}");
        assert_eq!(read().await, growing);
        assert!(dir.join("seg_00002.ts").exists());
        mgr.stop(&id).await;
    }

    #[tokio::test]
    async fn a_dying_childs_endlist_is_never_served() {
        // The race a loaded box makes wide: ffmpeg has written the truncated
        // segment and #EXT-X-ENDLIST and is on its way out, the supervisor
        // has not acted yet. The stub is held exactly there. A client reading
        // the playlist now must not be told the film is over.
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join("sessions")).unwrap();
        let hold = tmp.path().join("sessions").join("hold");
        std::fs::write(&hold, b"").unwrap();
        let mgr = manager_with_stub(&tmp, write_damage_stub(tmp.path()));
        let id = mgr.start(h264_remux_opts("/lib/a.mkv")).await.unwrap();
        let dir = session_dir(&mgr, &id).await;
        wait_for(|| {
            std::fs::read_to_string(dir.join("index.m3u8"))
                .is_ok_and(|t| t.contains("#EXT-X-ENDLIST"))
        })
        .await;
        let served = String::from_utf8(mgr.media_playlist(&id).await.unwrap().unwrap()).unwrap();
        assert!(served.contains("seg_00001.ts"), "{served}");
        assert!(!served.contains("seg_00002.ts"), "{served}");
        assert!(!served.contains("seg_00003.ts"), "{served}");
        assert!(!served.contains("#EXT-X-ENDLIST"), "{served}");
        // Released: the child dies, the session is repaired and goes on. Still
        // no end marker, and the damaged tail is gone.
        std::fs::remove_file(&hold).unwrap();
        wait_for_args(&dir.join("args2.txt"), |a| a.iter().any(|s| s == "-i")).await;
        let served = String::from_utf8(mgr.media_playlist(&id).await.unwrap().unwrap()).unwrap();
        assert!(!served.contains("#EXT-X-ENDLIST"), "{served}");
        assert!(!served.contains("seg_00003.ts"), "{served}");
        mgr.stop(&id).await;
        assert!(mgr.media_playlist(&id).await.is_none());
    }

    /// Stub ffmpeg on a scratch disk that is full while `<tmp>/full` exists.
    /// Then it does `when_full` (shell; `$d` is the session dir, `$last` the
    /// playlist), which ends the way the real one does: silently. With room it
    /// writes one good segment more, records its argv in `args2.txt` and stays.
    fn write_full_disk_stub(tmp: &std::path::Path, when_full: &str) -> PathBuf {
        let path = tmp.join("ffmpeg_full_disk_stub.sh");
        let script = format!(
            "#!/bin/sh\n\
             for a in \"$@\"; do last=\"$a\"; done\n\
             [ \"$last\" = - ] && exit 1\n\
             case \"$last\" in */index.m3u8) ;; *) exit 0;; esac\n\
             d=$(dirname \"$last\")\n\
             if [ -e '{}/full' ]; then\n{when_full}\nfi\n\
             n=0; while [ -e \"$d/seg_0000$n.ts\" ]; do n=$((n+1)); done\n\
             printf 'seg' > \"$d/seg_0000$n.ts\"\n\
             printf '#EXTINF:2.000000,\\nseg_0000%s.ts\\n' $n >> \"$last\"\n\
             {{ printf '%s\\n' \"$@\"; echo {ARGV_END}; }} > \"$d/args2.txt\"\n\
             exec sleep 30\n",
            tmp.display()
        );
        let mut f = std::fs::File::create(&path).unwrap();
        f.write_all(script.as_bytes()).unwrap();
        f.sync_all().unwrap();
        drop(f);
        let mut perms = std::fs::metadata(&path).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&path, perms).unwrap();
        std::fs::write(tmp.join("full"), "").unwrap();
        path
    }

    fn x264_plan() -> TranscodePlan {
        let mut plan = remux_plan();
        if let TranscodePlan::Transcode { video, .. } = &mut plan {
            *video = crate::plan::VideoOp::EncodeH264 {
                scale_to_height: None,
                tone_map: false,
                burn_subtitle_index: None,
                source_height: None,
            };
        }
        plan
    }

    /// Two listed segments, neither with a byte in it; ffmpeg runs on.
    const NOTHING_WRITTEN: &str = ": > \"$d/seg_00000.ts\"; : > \"$d/seg_00001.ts\"\n\
        printf '#EXTM3U\\n#EXTINF:2.000000,\\nseg_00000.ts\\n#EXTINF:2.000000,\\nseg_00001.ts\\n' > \"$last\"\n\
        exec sleep 30";

    /// Two whole segments, the one the disk ran out in, an empty one, and a
    /// clean end of the title.
    const FULL_MIDWAY: &str = "for i in 0 1 2; do printf 'seg' > \"$d/seg_0000$i.ts\"; done\n\
        : > \"$d/seg_00003.ts\"\n\
        printf '#EXTM3U\\n' > \"$last\"\n\
        for i in 0 1 2 3; do printf '#EXTINF:2.000000,\\nseg_0000%s.ts\\n' $i >> \"$last\"; done\n\
        echo '#EXT-X-ENDLIST' >> \"$last\"\n\
        exit 0";

    /// A manager whose disk has room once `<tmp>/full` is gone, and how often
    /// it was asked: every count is one look by a session waiting for room.
    fn full_disk_manager(
        tmp: &tempfile::TempDir,
        ffmpeg: PathBuf,
        give_up_after: Duration,
    ) -> (SessionManager, Arc<AtomicU64>) {
        let mut mgr = manager_with_stub(tmp, ffmpeg);
        let looks = Arc::new(AtomicU64::new(0));
        mgr.scratch = Scratch {
            has_room: Arc::new({
                let (looks, full) = (looks.clone(), tmp.path().join("full"));
                move |_| {
                    looks.fetch_add(1, Ordering::SeqCst);
                    !full.exists()
                }
            }),
            check_every: Duration::from_millis(20),
            give_up_after,
        };
        (mgr, looks)
    }

    const NEVER: Duration = Duration::from_secs(3600);

    /// Simulator seeds 121 and 175: another session filled the scratch disk,
    /// ffmpeg wrote empty segments without a word, and the session answered
    /// 200 for as long as the client asked.
    #[tokio::test]
    async fn a_session_on_a_full_scratch_disk_is_not_ready_and_plays_once_there_is_room() {
        let tmp = tempfile::tempdir().unwrap();
        let stub = write_full_disk_stub(tmp.path(), NOTHING_WRITTEN);
        let (mgr, looks) = full_disk_manager(&tmp, stub, NEVER);
        let resumed = StartOpts {
            plan: x264_plan(),
            start_secs: 6,
            ..opts("/lib/a.mkv")
        };
        let id = mgr.start(resumed).await.unwrap();
        let dir = session_dir(&mgr, &id).await;
        wait_for(|| looks.load(Ordering::SeqCst) > 0).await;
        // "Not ready", not a 200 over empty files.
        assert!(mgr.media_playlist(&id).await.unwrap().is_err());
        assert!(!mgr.segment_exists(&id, "seg_00000.ts").await);

        std::fs::remove_file(tmp.path().join("full")).unwrap();
        let args = wait_for_args(&dir.join("args2.txt"), |a| a.iter().any(|s| s == "-i")).await;
        // From where it was to start.
        assert_eq!(arg_after(&args, "-ss"), Some("6"));
        assert_eq!(arg_after(&args, "-start_number"), Some("3"));
        let served = String::from_utf8(mgr.media_playlist(&id).await.unwrap().unwrap()).unwrap();
        assert!(served.contains("seg_00000.ts"), "{served}");
        assert!(mgr.segment_exists(&id, "seg_00000.ts").await);
        mgr.stop(&id).await;
    }

    #[tokio::test]
    async fn a_disk_that_fills_midway_keeps_what_was_written_and_goes_on_from_there() {
        let tmp = tempfile::tempdir().unwrap();
        let stub = write_full_disk_stub(tmp.path(), FULL_MIDWAY);
        let (mgr, looks) = full_disk_manager(&tmp, stub, NEVER);
        let id = mgr.start(h264_remux_opts("/lib/a.mkv")).await.unwrap();
        let dir = session_dir(&mgr, &id).await;
        wait_for(|| looks.load(Ordering::SeqCst) > 0).await;
        // The clean exit is not the end of the film, and the segment the disk
        // ran out in is not whole.
        let served = String::from_utf8(mgr.media_playlist(&id).await.unwrap().unwrap()).unwrap();
        assert!(served.contains("seg_00001.ts"), "{served}");
        assert!(!served.contains("seg_00002.ts"), "{served}");
        assert!(!mgr.sessions.lock().await[&id].finished);
        assert!(!dir.join("seg_00002.ts").exists() && !dir.join("seg_00003.ts").exists());

        std::fs::remove_file(tmp.path().join("full")).unwrap();
        let args = wait_for_args(&dir.join("args2.txt"), |a| a.iter().any(|s| s == "-i")).await;
        // The 4 s kept, and a hair to land on the keyframe there.
        assert_eq!(arg_after(&args, "-ss"), Some("4.049"));
        mgr.stop(&id).await;
    }

    #[tokio::test]
    async fn a_disk_that_stays_full_ends_a_session_only_when_its_client_has_nothing_left() {
        let gone = |mgr: &SessionManager, id: &str| {
            mgr.sessions.try_lock().is_ok_and(|s| !s.contains_key(id))
        };
        let tmp = tempfile::tempdir().unwrap();
        let stub = write_full_disk_stub(tmp.path(), NOTHING_WRITTEN);
        let (mgr, _) = full_disk_manager(&tmp, stub, Duration::ZERO);
        let id = mgr.start(h264_remux_opts("/lib/a.mkv")).await.unwrap();
        wait_for(|| gone(&mgr, &id)).await;

        let tmp = tempfile::tempdir().unwrap();
        let stub = write_full_disk_stub(tmp.path(), FULL_MIDWAY);
        let (mgr, looks) = full_disk_manager(&tmp, stub, Duration::ZERO);
        let id = mgr.start(h264_remux_opts("/lib/a.mkv")).await.unwrap();
        mgr.note_segment_served(&id, "seg_00000.ts").await;
        wait_for(|| looks.load(Ordering::SeqCst) > 5).await;
        assert!(!gone(&mgr, &id), "one segment is still to be played");
        mgr.note_segment_served(&id, "seg_00001.ts").await;
        wait_for(|| gone(&mgr, &id)).await;
    }

    #[tokio::test]
    async fn an_emptied_playlist_is_restored_from_the_last_good_one() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let good = "#EXTM3U\n#EXTINF:2.0,\nseg_00000.ts\n#EXTINF:2.0,\nseg_00001.ts\n";
        std::fs::write(dir.join("index.m3u8"), good).unwrap();
        std::fs::write(dir.join("seg_00000.ts"), "seg").unwrap();
        std::fs::write(dir.join("seg_00001.ts"), "seg").unwrap();
        let mut watch = OutputWatch::default();
        assert!(!watch.write_failed(dir, false).await);
        std::fs::write(dir.join("index.m3u8"), "").unwrap();
        // ffmpeg may be about to fill the one it has just opened.
        std::fs::write(dir.join("seg_00002.ts"), "").unwrap();
        assert!(!watch.write_failed(dir, false).await);
        assert!(watch.write_failed(dir, true).await);
        std::fs::write(dir.join("seg_00003.ts"), "").unwrap();
        assert!(watch.write_failed(dir, false).await);
        assert_eq!(watch.playlist, good);
        // A refused start lists an empty segment of no length: not this.
        std::fs::write(dir.join("index.m3u8"), "#EXTINF:0.000000,\nseg_00002.ts\n").unwrap();
        assert!(!OutputWatch::default().write_failed(dir, true).await);
    }

    /// The cause of F5 with the real ffmpeg: no write of it succeeds (a file
    /// size limit of 0 stands in for the full disk), it says nothing and exits
    /// 0. The session must notice, and play once writes work again.
    #[cfg(feature = "requires-ffmpeg")]
    #[tokio::test]
    async fn real_ffmpeg_on_a_full_disk_is_noticed_and_the_title_plays_afterwards() {
        let Some(ffmpeg) = real_ffmpeg() else { return };
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("clip.mkv");
        make_clip(&ffmpeg, 8, &["-c:a", "aac", src.to_str().unwrap()]);
        let full = tmp.path().join("full");
        std::fs::write(&full, "").unwrap();
        let wrapper = tmp.path().join("limited_ffmpeg.sh");
        std::fs::write(
            &wrapper,
            format!(
                "#!/bin/sh\ntrap '' XFSZ\n[ -e '{}' ] && ulimit -f 0\nexec '{ffmpeg}' \"$@\"\n",
                full.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
        let (mgr, looks) = full_disk_manager(&tmp, wrapper, NEVER);
        let id = mgr
            .start(h264_remux_opts(src.to_str().unwrap()))
            .await
            .unwrap();
        wait_for(|| looks.load(Ordering::SeqCst) > 0).await;
        assert!(mgr.media_playlist(&id).await.unwrap().is_err());

        std::fs::remove_file(&full).unwrap();
        let dir = session_dir(&mgr, &id).await;
        wait_for(|| {
            std::fs::read_to_string(dir.join("index.m3u8"))
                .is_ok_and(|t| t.contains("#EXT-X-ENDLIST"))
        })
        .await;
        assert!(!packet_times(&ffmpeg, &dir.join("seg_00000.ts"), "v:0").is_empty());
        mgr.stop(&id).await;
    }

    #[tokio::test]
    async fn a_finished_titles_endlist_is_served() {
        // A clean exit is the end of the film: the marker goes out.
        let tmp = tempfile::tempdir().unwrap();
        let mgr = manager_with_stub(&tmp, write_damage_stub_as(tmp.path(), "true", 0));
        let id = mgr.start(h264_remux_opts("/lib/a.mkv")).await.unwrap();
        for _ in 0..1000 {
            if let Some(Ok(bytes)) = mgr.media_playlist(&id).await
                && String::from_utf8_lossy(&bytes).contains("#EXT-X-ENDLIST")
            {
                mgr.stop(&id).await;
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("a cleanly finished title never served #EXT-X-ENDLIST");
    }

    #[tokio::test]
    async fn damage_repair_without_the_copy_start_falls_back_to_the_asked_second() {
        // The stub answers the "where did the copy begin" read with nothing
        // (as a failed or timed-out ffmpeg would): the repair still happens,
        // counted from the second the copy was asked for (10 + the 4 s kept).
        let tmp = tempfile::tempdir().unwrap();
        let mgr = manager_with_stub(&tmp, write_damage_stub(tmp.path()));
        let opts = StartOpts {
            start_secs: 10,
            ..h264_remux_opts("/lib/a.mkv")
        };
        let id = mgr.start(opts).await.unwrap();
        let dir = session_dir(&mgr, &id).await;
        let args = wait_for_args(&dir.join("args2.txt"), |a| a.iter().any(|s| s == "-i"))
            .await
            .join("\n");
        assert!(args.contains("-ss\n14\n"), "{args}");
        assert!(args.contains("-c:v\nh264_videotoolbox\n"), "{args}");
        mgr.stop(&id).await;
    }

    #[tokio::test]
    async fn damage_repair_keeps_every_segment_a_client_already_fetched() {
        let tmp = tempfile::tempdir().unwrap();
        // Hold the stub after it listed its segments, so the "client" can
        // fetch segment 2 before the child dies.
        std::fs::create_dir_all(tmp.path().join("sessions")).unwrap();
        let hold = tmp.path().join("sessions").join("hold");
        std::fs::write(&hold, b"").unwrap();
        let mgr = manager_with_stub(&tmp, write_damage_stub(tmp.path()));
        let id = mgr.start(h264_remux_opts("/lib/a.mkv")).await.unwrap();
        let dir = session_dir(&mgr, &id).await;
        wait_for(|| dir.join("index.m3u8").exists()).await;
        mgr.note_segment_served(&id, "seg_00002.ts").await;
        mgr.note_segment_served(&id, "audio_1_00009.ts").await; // not a main segment
        std::fs::remove_file(&hold).unwrap();
        let args = wait_for_args(&dir.join("args2.txt"), |a| a.iter().any(|s| s == "-i"))
            .await
            .join("\n");
        assert!(args.contains("-ss\n6\n"), "{args}");
        let playlist = std::fs::read_to_string(dir.join("index.m3u8")).unwrap();
        assert!(playlist.ends_with("seg_00002.ts\n"), "{playlist}");
        assert!(dir.join("seg_00002.ts").exists(), "a fetched segment stays");
        assert!(!dir.join("seg_00003.ts").exists());
        mgr.stop(&id).await;
    }

    /// Start a copy session on a stub whose first child dies as `on_death`
    /// / `exit` say, wait for the respawned child, and return its argv plus
    /// whether the session was switched to the repair.
    async fn respawn_after(on_death: &str, exit: i32) -> (String, bool) {
        let tmp = tempfile::tempdir().unwrap();
        let mgr = manager_with_stub(&tmp, write_damage_stub_as(tmp.path(), on_death, exit));
        let id = mgr.start(h264_remux_opts("/lib/a.mkv")).await.unwrap();
        let dir = session_dir(&mgr, &id).await;
        // The second child stays up, so the session is there to look at: no
        // sleep, and no race with the restart cap tearing it down.
        let args = wait_for_args(&dir.join("args2.txt"), |a| a.iter().any(|s| s == "-i"))
            .await
            .join("\n");
        let guard = mgr.sessions.lock().await;
        let s = guard.get(&id).expect("session is still running");
        let repaired = s.tolerant;
        assert_eq!(repaired, s._permit.as_ref().unwrap().is_cpu());
        assert_eq!(repaired, audio_op_of(&s.plan) != AudioOp::Copy);
        drop(guard);
        mgr.stop(&id).await;
        (args, repaired)
    }

    #[tokio::test]
    async fn a_crash_that_is_not_damage_keeps_the_plain_copy() {
        // An ordinary death (exit 1, an unrelated last word): the respawn
        // carries the healthy argv, still a pure stream copy on a copy slot.
        for on_death in ["true", "echo 'Conversion failed!' >&2"] {
            let (args, repaired) = respawn_after(on_death, 1).await;
            assert!(!repaired, "{on_death}");
            assert!(args.contains("-c:v\ncopy\n-c:a\ncopy\n"), "{args}");
        }
    }

    #[tokio::test]
    async fn an_old_damage_warning_does_not_make_a_later_crash_damage() {
        // The damage words early in a child's output, then plenty of other
        // lines, then an unrelated death: not damage. Only the lines a child
        // closes with count.
        let on_death = "echo '[matroska @ 0x1] Invalid data found when processing input' >&2\n\
            for i in 1 2 3 4 5 6 7 8 9 10 11 12; do echo \"frame= $i fps=0\" >&2; done\n\
            echo 'No space left on device' >&2";
        let (args, repaired) = respawn_after(on_death, 1).await;
        assert!(!repaired);
        assert!(args.contains("-c:v\ncopy\n-c:a\ncopy\n"), "{args}");
        // The same words as the child's last lines are damage.
        let on_death = "for i in 1 2 3 4 5 6 7 8 9 10 11 12; do echo \"frame= $i fps=0\" >&2; done\n\
            echo 'av_interleaved_write_frame(): Invalid data found when processing input' >&2\n\
            echo 'Conversion failed!' >&2";
        let (args, repaired) = respawn_after(on_death, 1).await;
        assert!(repaired);
        assert!(!args.contains("-c:v\ncopy"), "{args}");
    }

    #[test]
    fn stderr_tail_counts_only_closing_damage_lines() {
        let fatal = "av_interleaved_write_frame(): Invalid data found when processing input";
        let tail = StderrTail::default();
        assert!(!tail.died_of_damage(), "nothing printed");
        tail.note("[hls @ 0x1] Non-monotonic DTS in output stream 0:0");
        assert!(!tail.died_of_damage());
        tail.note(fatal);
        tail.note("Conversion failed!");
        assert!(tail.died_of_damage(), "the run's closing lines");
        // The same line followed by a screenful of others is history.
        for _ in 0..DAMAGE_TAIL_LINES {
            tail.note("frame= 1 fps=0");
        }
        assert!(!tail.died_of_damage());
        // A fresh child starts clean whatever the last one said.
        assert!(!StderrTail::default().died_of_damage());
    }

    fn audio_op_of(plan: &TranscodePlan) -> AudioOp {
        match plan {
            TranscodePlan::Transcode { audio, .. } => audio.clone(),
            other => panic!("expected transcode, got {other:?}"),
        }
    }

    #[test]
    fn odd_picture_size_is_read_from_the_probe_line() {
        assert!(is_odd_picture_size(b"853,479\n"));
        assert!(is_odd_picture_size(b"853,480\n"));
        assert!(is_odd_picture_size(b"1920,1079\n"));
        // MPEG-TS lists the stream under its program too.
        assert!(is_odd_picture_size(b"\n853,479\n853,479\n"));
        assert!(!is_odd_picture_size(b"1920,1080\n"));
        assert!(!is_odd_picture_size(b"958,402\n"));
        // Unknown is never "odd": the argv must stay as it was.
        for junk in [&b""[..], b"N/A,N/A\n", b"0,0\n", b"853\n", b"not a size"] {
            assert!(!is_odd_picture_size(junk));
        }
    }

    #[test]
    fn segment_index_parses_only_segment_names() {
        assert_eq!(segment_index("seg_00000.ts"), Some(0));
        assert_eq!(segment_index("seg_00042.ts"), Some(42));
        assert_eq!(segment_index("seg_123456.ts"), Some(123456));
        assert_eq!(segment_index("index.m3u8"), None);
        assert_eq!(segment_index("args.txt"), None);
        assert_eq!(segment_index("seg_.ts"), None);
        assert_eq!(segment_index("seg_abc.ts"), None);
    }

    fn audio_track(lang: Option<&str>, title: Option<&str>) -> AudioTrack {
        AudioTrack {
            index: 1,
            codec: Some("aac".into()),
            channels: Some(2),
            language: lang.map(str::to_string),
            title: title.map(str::to_string),
        }
    }

    #[test]
    fn rendition_name_prefers_language_then_title_then_position() {
        // Language wins, and doubles as the display NAME (like the subs tag).
        let r = rendition_from(
            Some(&audio_track(Some("spa"), Some("Commentary"))),
            1,
            false,
            Some(1),
        );
        assert_eq!(r.name, "spa");
        assert_eq!(r.language.as_deref(), Some("spa"));
        assert_eq!(r.uri.as_deref(), Some("audio_1.m3u8"));
        assert!(!r.is_default);

        // No language ⇒ fall back to the track title; LANGUAGE is then omitted.
        let r = rendition_from(
            Some(&audio_track(None, Some("Director"))),
            2,
            false,
            Some(2),
        );
        assert_eq!(r.name, "Director");
        assert!(r.language.is_none());
        assert_eq!(r.uri.as_deref(), Some("audio_2.m3u8"));

        // Neither ⇒ a positional NAME (never empty — NAME is required).
        let r = rendition_from(Some(&audio_track(None, None)), 3, false, Some(3));
        assert_eq!(r.name, "Audio 4");

        // The in-band primary: DEFAULT, no URI, no track metadata.
        let r = rendition_from(None, 0, true, None);
        assert_eq!(r.name, "Audio 1");
        assert!(r.is_default);
        assert!(r.uri.is_none());
    }

    #[test]
    fn blank_language_falls_through_to_title() {
        // A whitespace-only tag must not become an empty NAME/LANGUAGE.
        let r = rendition_from(
            Some(&audio_track(Some("  "), Some("Extra"))),
            1,
            false,
            Some(1),
        );
        assert_eq!(r.name, "Extra");
        assert!(r.language.is_none());
    }

    #[test]
    fn alt_audio_suppressed_on_resumed_sessions() {
        // From-start plays advertise the group; any resumed (or post-seek)
        // offset suppresses it, because the from-0 renditions' source-rooted
        // timestamps disagree with the -ss video variant's re-stamped PTS by the
        // full resume distance (no cross-rendition sync anchor for AVPlayer).
        assert!(
            alt_audio_advertisable(0),
            "from-start must advertise alt-audio"
        );
        assert!(
            !alt_audio_advertisable(1),
            "any resume offset must suppress"
        );
        assert!(
            !alt_audio_advertisable(2400),
            "a 40min resume must suppress alt-audio"
        );
    }

    #[test]
    fn dedupe_rendition_names_disambiguates_same_language_tracks() {
        // The common dual-eng layout: an English main track + an English
        // commentary. rendition_from names both "eng" (language wins), so the
        // group would emit two NAME="eng" lines — an RFC 8216 §4.3.4.1.1 MUST
        // violation. The dedupe pass must make every NAME pairwise-distinct.
        let mut group = vec![
            rendition_from(Some(&audio_track(Some("eng"), None)), 0, true, None),
            rendition_from(
                Some(&audio_track(Some("eng"), Some("Commentary"))),
                1,
                false,
                Some(1),
            ),
        ];
        dedupe_rendition_names(&mut group);
        let names: Vec<&str> = group.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, vec!["eng", "eng (2)"], "names must be distinct");

        // A triple collision (plus a candidate that itself pre-exists) still
        // converges to pairwise-distinct names with no accidental re-collision.
        let mut trip = vec![
            rendition_from(Some(&audio_track(Some("eng"), None)), 0, true, None),
            rendition_from(Some(&audio_track(Some("eng"), None)), 1, false, Some(1)),
            rendition_from(Some(&audio_track(Some("eng"), None)), 2, false, Some(2)),
        ];
        dedupe_rendition_names(&mut trip);
        let uniq: std::collections::HashSet<&str> = trip.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(uniq.len(), 3, "all three NAMEs must be distinct: {trip:?}");

        // Distinct languages are left untouched.
        let mut mixed = vec![
            rendition_from(Some(&audio_track(Some("eng"), None)), 0, true, None),
            rendition_from(Some(&audio_track(Some("spa"), None)), 1, false, Some(1)),
        ];
        dedupe_rendition_names(&mut mixed);
        assert_eq!(mixed[0].name, "eng");
        assert_eq!(mixed[1].name, "spa");
    }

    #[test]
    fn audio_rendition_assets_are_recognized() {
        assert!(is_audio_rendition_asset("audio_1.m3u8"));
        assert!(is_audio_rendition_asset("audio_2_00000.ts"));
        // Not a rendition asset: the video variant, subs, iframe, arbitrary names.
        assert!(!is_audio_rendition_asset("media.m3u8"));
        assert!(!is_audio_rendition_asset("seg_00000.ts"));
        assert!(!is_audio_rendition_asset("subs.m3u8"));
        assert!(!is_audio_rendition_asset("audio_1.txt"));
    }

    #[test]
    fn restart_budget_resets_after_sustained_healthy_run() {
        // Regression: MAX_RESTARTS was session-lifetime — three transient
        // hiccups spread across a two-hour movie tore the session down exactly
        // like a tight crash-loop. A child that ran >= HEALTHY_RUN_RESET
        // resets the budget; short-lived children keep accumulating.
        let healthy = HEALTHY_RUN_RESET;
        let almost = HEALTHY_RUN_RESET - Duration::from_secs(1);
        // At the cap, but the dead child ran healthily → budget resets to 0.
        assert_eq!(effective_restart_count(MAX_RESTARTS, healthy), 0);
        assert_eq!(
            effective_restart_count(MAX_RESTARTS, healthy + Duration::from_secs(3600)),
            0
        );
        // A short-lived child keeps the accumulated count (crash-loop).
        assert_eq!(effective_restart_count(2, almost), 2);
        assert_eq!(
            effective_restart_count(MAX_RESTARTS, Duration::ZERO),
            MAX_RESTARTS
        );
        // A failed respawn reports ZERO run time and must never reset —
        // otherwise a permanently-broken respawn retries forever.
        assert_eq!(effective_restart_count(1, Duration::ZERO), 1);
        // Fresh sessions are unaffected.
        assert_eq!(effective_restart_count(0, almost), 0);
    }

    #[test]
    fn crash_resume_math() {
        // Derive from the segment-length constant so a perf bump to
        // HLS_SEGMENT_SECS can't silently rot these literals (it did once).
        let secs = u64::from(crate::args::HLS_SEGMENT_SECS);
        // 2 segments (idx 0,1) written from a fresh start → resume at 2×seglen.
        assert_eq!(crash_resume_secs(0, 0, 2), 2 * secs);
        // Compounds from the crashed child's own spawn offset + numbering.
        assert_eq!(crash_resume_secs(100, 5, 10), 100 + 5 * secs);
        // No segments written → stay at the spawn offset.
        assert_eq!(crash_resume_secs(50, 3, 3), 50);
        // Defensive: never rewind even on an impossible numbering regression.
        assert_eq!(crash_resume_secs(50, 3, 2), 50);
    }

    #[tokio::test]
    async fn max_segment_index_finds_furthest_segment() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().to_path_buf();
        assert_eq!(max_segment_index(&dir).await, None, "no segments yet");
        for name in ["seg_00003.ts", "seg_00007.ts", "index.m3u8", "args.txt"] {
            std::fs::write(dir.join(name), b"x").unwrap();
        }
        assert_eq!(max_segment_index(&dir).await, Some(7));
        // Unreadable/missing dir → None, not a panic.
        assert_eq!(max_segment_index(&tmp.path().join("nope")).await, None);
    }

    /// A stub that CRASHES on its first invocation after writing two segments
    /// (simulating an encode that died ~8s in), then behaves like a healthy
    /// long-running ffmpeg on every later invocation, recording its argv.
    fn write_crash_once_stub(dir: &std::path::Path) -> PathBuf {
        let path = dir.join("ffmpeg_crash_once.sh");
        let flag = dir.join("crashed.flag");
        let mut f = std::fs::File::create(&path).unwrap();
        let script = format!(
            "#!/bin/sh\n\
             for a in \"$@\"; do last=\"$a\"; done\n\
             [ \"$last\" = - ] && exit 1\n\
             d=$(dirname \"$last\")\n\
             mkdir -p \"$d\"\n\
             if [ ! -f \"{flag}\" ]; then\n\
               : > \"{flag}\"\n\
               printf 'seg' > \"$d/seg_00000.ts\"\n\
               printf 'seg' > \"$d/seg_00001.ts\"\n\
               printf '#EXTM3U\\n#EXTINF:2.0,\\nseg_00000.ts\\n#EXTINF:2.0,\\nseg_00001.ts\\n' > \"$last\"\n\
               exit 1\n\
             fi\n\
             {{ printf '%s\\n' \"$@\"; echo {ARGV_END}; }} > \"$d/args.txt\"\n\
             printf '#EXTM3U\\n' > \"$last\"\n\
             sleep 30\n",
            flag = flag.display()
        );
        f.write_all(script.as_bytes()).unwrap();
        // Close the fd before chmod/exec to avoid an ETXTBSY race on exec.
        f.sync_all().unwrap();
        drop(f);
        let mut perms = std::fs::metadata(&path).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&path, perms).unwrap();
        path
    }

    /// Last line the stubs write into args.txt. `> args.txt` truncates before
    /// the shell flushes the argv, so a poll could read `-start_number` without
    /// its value; only an argv ending in this marker is complete. A builtin
    /// `echo`, not a write-then-`mv`: a forked `mv` outlives the pid-only kill
    /// and races the session-dir removal.
    const ARGV_END: &str = "--argv-end--";

    /// Poll the respawned child's recorded argv until it is complete and
    /// `pred` matches. Same 10s ceiling as [`wait_for`].
    async fn wait_for_args<F>(path: &std::path::Path, mut pred: F) -> Vec<String>
    where
        F: FnMut(&[String]) -> bool,
    {
        for _ in 0..1000 {
            if let Ok(text) = std::fs::read_to_string(path) {
                let mut args: Vec<String> = text.lines().map(str::to_string).collect();
                if args.last().map(String::as_str) == Some(ARGV_END) {
                    args.pop();
                    if pred(&args) {
                        return args;
                    }
                }
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("expected argv never appeared at {}", path.display());
    }

    /// A stub that dies the way ffmpeg does on a Matroska file with timestamps
    /// before zero: an empty first segment, listed with a zero duration, the
    /// "Invalid data" line a damaged packet also gets, and exit 1 (ffmpeg 5.1;
    /// 6.1 exits 183). It dies like that `deaths` times; every later run
    /// records its argv and stays up.
    fn write_dies_on_first_packets_stub(dir: &std::path::Path, deaths: u32) -> PathBuf {
        let path = dir.join("ffmpeg_untimed.sh");
        let flag = dir.join("died.count");
        let mut f = std::fs::File::create(&path).unwrap();
        let script = format!(
            "#!/bin/sh\n\
             for a in \"$@\"; do last=\"$a\"; done\n\
             d=$(dirname \"$last\")\n\
             mkdir -p \"$d\"\n\
             n=$(cat \"{flag}\" 2>/dev/null || echo 0)\n\
             if [ \"$n\" -lt {deaths} ]; then\n\
               echo $((n + 1)) > \"{flag}\"\n\
               : > \"$d/seg_00000.ts\"\n\
               printf '#EXTM3U\\n#EXT-X-DISCONTINUITY\\n#EXTINF:0.000000,\\nseg_00000.ts\\n#EXT-X-ENDLIST\\n' > \"$last\"\n\
               while [ -f \"$d/../hold\" ]; do sleep 0.02; done\n\
               echo 'av_interleaved_write_frame(): Invalid data found when processing input' >&2\n\
               exit 1\n\
             fi\n\
             {{ printf '%s\\n' \"$@\"; echo {ARGV_END}; }} > \"$d/args.txt\"\n\
             printf '#EXTM3U\\n' > \"$last\"\n\
             sleep 30\n",
            flag = flag.display()
        );
        f.write_all(script.as_bytes()).unwrap();
        f.sync_all().unwrap();
        drop(f);
        let mut perms = std::fs::metadata(&path).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&path, perms).unwrap();
        path
    }

    #[tokio::test]
    async fn only_a_playlist_of_empty_segments_reads_as_a_refused_start() {
        let tmp = tempfile::tempdir().unwrap();
        let m = tmp.path().join("index.m3u8");
        assert!(!listed_only_empty_segments(&m).await, "no playlist");
        std::fs::write(&m, "#EXTM3U\n#EXT-X-VERSION:3\n").unwrap();
        assert!(!listed_only_empty_segments(&m).await, "nothing listed");
        std::fs::write(&m, "#EXTM3U\n#EXTINF:0.000000,\nseg_00000.ts\n").unwrap();
        assert!(listed_only_empty_segments(&m).await);
        std::fs::write(&m, "#EXTM3U\n#EXTINF:2.083333,\nseg_00000.ts\n").unwrap();
        assert!(!listed_only_empty_segments(&m).await, "media was written");
    }

    // Rig finding 5 (t-negative-audio-start-mkv): ffmpeg exited on the first
    // packets, the empty segment it left was counted as 2 s of progress, and
    // the respawn went to `-ss 2` behind a discontinuity: the first 2 s of the
    // title were never played.
    #[tokio::test]
    async fn a_copy_that_dies_before_any_media_starts_over_with_timestamps_filled_in() {
        let tmp = tempfile::tempdir().unwrap();
        let mgr = manager_with_stub(&tmp, write_dies_on_first_packets_stub(tmp.path(), 1));
        let id = mgr.start(opts("/lib/negative.mkv")).await.unwrap();
        let dir = mgr.manifest_path(&id).await.unwrap();
        let dir = dir.parent().unwrap().to_path_buf();
        let args = wait_for_args(&dir.join("args.txt"), |_| true).await;
        let bsf = args.iter().position(|s| s == "-bsf:v").expect("-bsf:v");
        assert_eq!(args[bsf + 1], crate::args::FILL_MISSING_VIDEO_TS);
        // The refusal reads like damage ("Invalid data"), but nothing was
        // written: the retry comes first and the title stays a stream copy,
        // off the CPU cap.
        assert_eq!(arg_after(&args, "-c:v"), Some("copy"), "{args:?}");
        assert_eq!(arg_after(&args, "-c:a"), Some("copy"), "{args:?}");
        assert!(!mgr.sessions.lock().await[&id].tolerant);
        assert_eq!(mgr.limiter.active(), (1, 0));
        assert!(!args.iter().any(|s| s == "-ss"), "from the start: {args:?}");
        assert!(
            !args.iter().any(|s| s == "-start_number"),
            "nothing was written, so numbering starts over: {args:?}"
        );
        {
            let sessions = mgr.sessions.lock().await;
            let s = &sessions[&id];
            assert_eq!((s.start_secs, s.start_number), (0, 0));
            assert!(s.crash_junctions.is_empty(), "there is no seam to mark");
        }
        // The session keeps the setting: a seek respawns the same way.
        std::fs::remove_file(dir.join("args.txt")).unwrap();
        assert!(mgr.seek(&id, 120).await);
        let args = wait_for_args(&dir.join("args.txt"), |_| true).await;
        assert!(args.iter().any(|s| s == "-bsf:v"), "{args:?}");
        mgr.stop(&id).await;
    }

    // The refused first attempt leaves a playlist that ends in ffmpeg's own
    // #EXT-X-ENDLIST. A client must never be served it: not while that child
    // is dying, and not once the retry is up.
    #[tokio::test]
    async fn a_refused_starts_endlist_is_never_served() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join("sessions")).unwrap();
        let hold = tmp.path().join("sessions").join("hold");
        std::fs::write(&hold, b"").unwrap();
        let mgr = manager_with_stub(&tmp, write_dies_on_first_packets_stub(tmp.path(), 1));
        let id = mgr.start(opts("/lib/negative.mkv")).await.unwrap();
        let dir = mgr.manifest_path(&id).await.unwrap();
        let dir = dir.parent().unwrap().to_path_buf();
        wait_for(|| {
            std::fs::read_to_string(dir.join("index.m3u8"))
                .is_ok_and(|t| t.contains("#EXT-X-ENDLIST"))
        })
        .await;
        // The only entry is empty and may be replaced. Signal "not ready"
        // until the retry supplies real bytes, as on initial startup.
        let pending = mgr.media_playlist(&id).await.unwrap().unwrap_err();
        assert_eq!(pending.kind(), std::io::ErrorKind::WouldBlock);
        std::fs::remove_file(&hold).unwrap();
        wait_for_args(&dir.join("args.txt"), |_| true).await;
        // The retry's own playlist, not the dead attempt's.
        wait_for(|| dir.join("index.m3u8").exists()).await;
        let served = String::from_utf8(mgr.media_playlist(&id).await.unwrap().unwrap()).unwrap();
        assert!(!served.contains("#EXT-X-ENDLIST"), "{served}");
        assert!(!served.contains("#EXTINF:0.000000"), "{served}");
        mgr.stop(&id).await;
    }

    // The order of the two recoveries, from the other side: damage met after
    // media was written is the repair's (decode and re-encode from the damaged
    // segment), never the timestamp retry.
    #[tokio::test]
    async fn damage_after_media_was_written_takes_the_repair_not_the_retry() {
        let tmp = tempfile::tempdir().unwrap();
        let mgr = manager_with_stub(&tmp, write_damage_stub(tmp.path()));
        let id = mgr.start(h264_remux_opts("/lib/a.mkv")).await.unwrap();
        let dir = session_dir(&mgr, &id).await;
        let args = wait_for_args(&dir.join("args2.txt"), |a| a.iter().any(|s| s == "-i")).await;
        assert!(!args.iter().any(|s| s == "-bsf:v"), "{args:?}");
        assert_ne!(arg_after(&args, "-c:v"), Some("copy"), "{args:?}");
        {
            let sessions = mgr.sessions.lock().await;
            assert!(sessions[&id].tolerant);
            assert!(!sessions[&id].fill_missing_ts);
        }
        mgr.stop(&id).await;
    }

    // And when the retry is refused too, the repair takes over: the title is
    // re-encoded from its start rather than given up on.
    #[tokio::test]
    async fn a_start_refused_twice_falls_through_to_the_repair() {
        let tmp = tempfile::tempdir().unwrap();
        let mgr = manager_with_stub(&tmp, write_dies_on_first_packets_stub(tmp.path(), 2));
        let id = mgr.start(opts("/lib/negative.mkv")).await.unwrap();
        let dir = mgr.manifest_path(&id).await.unwrap();
        let args = wait_for_args(&dir.parent().unwrap().join("args.txt"), |_| true).await;
        assert_ne!(arg_after(&args, "-c:v"), Some("copy"), "{args:?}");
        assert!(!args.iter().any(|s| s == "-bsf:v"), "{args:?}");
        assert!(!args.iter().any(|s| s == "-ss"), "from the start: {args:?}");
        assert!(mgr.sessions.lock().await[&id].tolerant);
        mgr.stop(&id).await;
    }

    #[tokio::test]
    async fn a_crash_after_media_was_written_resumes_without_touching_timestamps() {
        let tmp = tempfile::tempdir().unwrap();
        let mgr = manager_with_stub(&tmp, write_crash_once_stub(tmp.path()));
        let id = mgr.start(opts("/lib/a.mkv")).await.unwrap();
        let dir = mgr.manifest_path(&id).await.unwrap();
        let args = wait_for_args(&dir.parent().unwrap().join("args.txt"), |_| true).await;
        assert!(!args.iter().any(|s| s == "-bsf:v"), "{args:?}");
        assert!(args.iter().any(|s| s == "-ss"), "{args:?}");
        mgr.stop(&id).await;
    }

    #[cfg(feature = "requires-ffmpeg")]
    fn runnable_ffmpeg() -> Option<String> {
        let bin = std::env::var("TRANSCODER_FFMPEG_BIN").unwrap_or_else(|_| "ffmpeg".into());
        let runs = std::process::Command::new(&bin)
            .arg("-version")
            .output()
            .is_ok_and(|o| o.status.success());
        if !runs {
            eprintln!("SKIP: {bin} is not runnable");
        }
        runs.then_some(bin)
    }

    // The same, against real media: H.264 and AAC in Matroska, every timestamp
    // moved 1 s before zero. The title is 8 s; main played 6 of them.
    #[cfg(feature = "requires-ffmpeg")]
    #[tokio::test]
    async fn real_ffmpeg_matroska_with_timestamps_before_zero_plays_from_its_first_frame() {
        let Some(ffmpeg) = runnable_ffmpeg() else {
            return;
        };
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("negative.mkv");
        let made = std::process::Command::new(&ffmpeg)
            .args(["-hide_banner", "-loglevel", "error", "-y"])
            .args([
                "-f",
                "lavfi",
                "-i",
                "testsrc=size=320x240:rate=24:duration=8",
            ])
            .args(["-f", "lavfi", "-i", "sine=frequency=440:duration=8"])
            .args([
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-pix_fmt",
                "yuv420p",
            ])
            .args([
                "-bf",
                "2",
                "-g",
                "48",
                "-keyint_min",
                "48",
                "-sc_threshold",
                "0",
            ])
            .args(["-c:a", "aac", "-output_ts_offset", "-1"])
            .args(["-avoid_negative_ts", "disabled"])
            .arg(&src)
            .status()
            .expect("spawn ffmpeg to build the fixture");
        assert!(made.success(), "ffmpeg failed to build the fixture");

        let mgr = SessionManager::new(
            Limiter::new(Caps {
                max_total: 4,
                max_cpu: 4,
            }),
            ffmpeg.clone(),
            tmp.path().join("sessions"),
            HwEncoder::Cpu,
        );
        let id = mgr.start(opts(src.to_str().unwrap())).await.unwrap();
        let manifest = mgr.manifest_path(&id).await.unwrap();
        // The first ffmpeg leaves an ENDLIST too; wait for the one with media.
        wait_for(|| {
            std::fs::read_to_string(&manifest)
                .is_ok_and(|m| m.contains("#EXT-X-ENDLIST") && m.contains("seg_00003.ts"))
        })
        .await;
        // Recovered as a stream copy, not by the damage repair's re-encode.
        {
            let sessions = mgr.sessions.lock().await;
            assert!(sessions[&id].fill_missing_ts && !sessions[&id].tolerant);
        }
        let playlist = std::fs::read_to_string(&manifest).unwrap();
        let listed: Vec<&str> = playlist.lines().filter(|l| l.starts_with("seg_")).collect();
        assert_eq!(
            listed,
            [
                "seg_00000.ts",
                "seg_00001.ts",
                "seg_00002.ts",
                "seg_00003.ts"
            ],
            "{playlist}"
        );
        let secs: f64 = playlist
            .lines()
            .filter_map(|l| l.strip_prefix("#EXTINF:"))
            .filter_map(|v| v.trim_end_matches(',').parse::<f64>().ok())
            .sum();
        assert!(
            (7.9..=8.3).contains(&secs),
            "the whole 8 s title: {playlist}"
        );
        // All 192 frames, the 24 before zero included.
        let ffprobe = std::env::var("TRANSCODER_FFPROBE_BIN")
            .unwrap_or_else(|_| ffmpeg.replace("ffmpeg", "ffprobe"));
        let frames: usize = listed
            .iter()
            .map(|seg| {
                let out = std::process::Command::new(&ffprobe)
                    .args(["-v", "error", "-select_streams", "v:0"])
                    .args(["-show_entries", "packet=pts_time", "-of", "csv=p=0"])
                    .arg(manifest.parent().unwrap().join(seg))
                    .output()
                    .expect("ffprobe");
                // Lines that are a time: ffprobe 5.1 puts a blank line after
                // a packet that carries side data.
                String::from_utf8_lossy(&out.stdout)
                    .lines()
                    .filter(|l| l.trim().trim_end_matches(',').parse::<f64>().is_ok())
                    .count()
            })
            .sum();
        assert_eq!(frames, 192);
        mgr.stop(&id).await;
    }

    #[tokio::test]
    async fn crash_respawn_resumes_at_furthest_position_with_monotonic_numbering() {
        // Regression: a crash respawn re-used the stale grant/seek offset and
        // reset segment numbering to 0 — playback silently rewound to the
        // session start and new seg_00000.ts aliased the old one. The
        // supervisor must resume at ~the furthest-encoded position
        // (spawn offset + segments_written × seglen) and continue numbering.
        let tmp = tempfile::tempdir().unwrap();
        let stub = write_crash_once_stub(tmp.path());
        let mgr = manager_with_stub(&tmp, stub);
        let id = mgr.start(opts("/lib/a.mkv")).await.unwrap();
        let dir = mgr.manifest_path(&id).await.unwrap();
        let dir = dir.parent().unwrap().to_path_buf();

        // The first child wrote seg_00000+seg_00001 then crashed; the healthy
        // respawn records its argv.
        let args = wait_for_args(&dir.join("args.txt"), |a| a.iter().any(|s| s == "-ss")).await;
        let ss = args
            .iter()
            .position(|s| s == "-ss")
            .expect("crash respawn must bake a resume -ss");
        // 2 segments past offset 0, derived from the segment-length constant.
        let resume_secs = 2 * u64::from(crate::args::HLS_SEGMENT_SECS);
        assert_eq!(
            args[ss + 1],
            resume_secs.to_string(),
            "2 segments × seglen past offset 0: {args:?}"
        );
        // The respawn appends to the finished list: ffmpeg numbers from
        // -start_number (the first listed segment, 0, so omitted) plus the two
        // segments it parsed, i.e. continues at seg_00002.
        assert!(args.iter().any(|s| s.contains("append_list")), "{args:?}");
        assert!(!args.iter().any(|s| s == "-start_number"), "{args:?}");
        assert_eq!(mgr.sessions.lock().await[&id].start_number, 2);
        assert!(
            dir.join("seg_00001.ts").exists(),
            "finished segments survive the crash"
        );

        // The session reports the resumed position, not the stale offset.
        assert_eq!(mgr.list().await[0].start_secs, resume_secs);
        mgr.stop(&id).await;
    }

    #[tokio::test]
    async fn seek_respawn_honors_target_but_keeps_numbering_monotonic() {
        // A seek must land exactly on its target (NOT the crash-resume
        // estimate), while segment numbering still advances past everything
        // already written so stale playlist entries can't alias new media.
        let tmp = tempfile::tempdir().unwrap();
        let mgr = manager_with_stub(&tmp, write_stub(tmp.path(), "run"));
        let id = mgr.start(opts("/lib/a.mkv")).await.unwrap();
        let manifest = mgr.manifest_path(&id).await.unwrap();
        wait_for(|| manifest.exists()).await;
        let dir = manifest.parent().unwrap().to_path_buf();

        assert!(mgr.seek(&id, 120).await, "seek must succeed");
        let args = wait_for_args(&dir.join("args.txt"), |a| {
            a.iter().any(|s| s == "120") && a.iter().any(|s| s == "-start_number")
        })
        .await;
        let ss = args.iter().position(|s| s == "-ss").expect("-ss");
        assert_eq!(args[ss + 1], "120", "seek target honored exactly");
        let sn = args
            .iter()
            .position(|s| s == "-start_number")
            .expect("seek respawn must keep numbering monotonic");
        assert_eq!(args[sn + 1], "1", "first child wrote seg_00000: {args:?}");
        mgr.stop(&id).await;
    }

    // 2026-10-16 review item 24: a seek numbered from the last written
    // segment while the native VOD manifest is indexed by absolute time, and
    // nothing ever produced the segments before a resume point.
    #[tokio::test]
    async fn seek_lands_on_the_native_manifest_grid() {
        let tmp = tempfile::tempdir().unwrap();
        let mgr = manager_with_stub(&tmp, write_stub(tmp.path(), "run"));
        let id = mgr.start(encode_opts_id("/lib/a.mkv", 7)).await.unwrap();
        let manifest = mgr.manifest_path(&id).await.unwrap();
        wait_for(|| manifest.exists()).await;
        let dir = manifest.parent().unwrap().to_path_buf();
        assert!(mgr.seek(&id, 125).await);
        let args = wait_for_args(&dir.join("args.txt"), |a| {
            a.iter().any(|s| s == "-start_number")
        })
        .await;
        assert_eq!(
            args[args.iter().position(|s| s == "-ss").unwrap() + 1],
            "124",
            "{args:?}"
        );
        assert_eq!(
            args[args.iter().position(|s| s == "-start_number").unwrap() + 1],
            "62",
            "{args:?}"
        );
        mgr.stop(&id).await;
    }

    /// A manager, a source file and a copy-remux grant for it, with the
    /// file's keyframe cache seeded: keyframes every 2 s over 12 s.
    async fn warm_copy_title(tmp: &tempfile::TempDir) -> (SessionManager, StartOpts) {
        let mgr = manager_with_stub(tmp, write_stub(tmp.path(), "run"));
        let input = tmp.path().join("warm.mkv");
        std::fs::write(&input, b"x").unwrap();
        crate::keyframes::seed_for_test(
            &mgr.cache_root,
            &input,
            (0..6).map(|i| f64::from(i) * 2.0).collect(),
        )
        .await;
        let opts = StartOpts {
            duration_secs: Some(12),
            ..opts(input.to_str().unwrap())
        };
        (mgr, opts)
    }

    fn arg_after<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
        let at = args.iter().position(|s| s == flag)?;
        args.get(at + 1).map(String::as_str)
    }

    // Rig finding 1 (seek-h264-mkv-at-5 and its siblings): a warm copy-remux
    // resume at 5 s spawned `-ss 4 -start_number 2`, and ffmpeg copied the
    // video from the keyframe at 2 s.
    #[tokio::test]
    async fn warm_copy_resume_starts_on_the_keyframe_its_segment_starts_on() {
        let tmp = tempfile::tempdir().unwrap();
        let (mgr, opts) = warm_copy_title(&tmp).await;
        let id = mgr
            .start(StartOpts {
                start_secs: 5,
                ..opts
            })
            .await
            .unwrap();
        let dir = mgr.manifest_path(&id).await.unwrap();
        let dir = dir.parent().unwrap();
        let args = wait_for_args(&dir.join("args.txt"), |_| true).await;
        assert_eq!(arg_after(&args, "-ss"), Some("3.998"), "{args:?}");
        assert_eq!(arg_after(&args, "-copypriorss"), Some("0"), "{args:?}");
        assert_eq!(arg_after(&args, "-start_number"), Some("2"), "{args:?}");
        // The session still records a whole second inside that segment, which
        // is what the synthesized manifest re-derives the segment from.
        assert_eq!(mgr.list().await[0].start_secs, 4);

        // A seek onto the grid starts on its keyframe the same way.
        std::fs::remove_file(dir.join("args.txt")).unwrap();
        assert!(mgr.seek(&id, 9).await);
        let args = wait_for_args(&dir.join("args.txt"), |_| true).await;
        assert_eq!(arg_after(&args, "-ss"), Some("7.998"), "{args:?}");
        assert_eq!(arg_after(&args, "-copypriorss"), Some("0"), "{args:?}");
        assert_eq!(arg_after(&args, "-start_number"), Some("4"), "{args:?}");
        mgr.stop(&id).await;
    }

    // The other languages play from a pass of their own, lined up with the
    // video by timestamp. It seeked to the whole second after the keyframe the
    // video starts on, which played them up to a second early.
    #[tokio::test]
    async fn a_resumed_sessions_other_languages_start_where_its_video_does() {
        let tmp = tempfile::tempdir().unwrap();
        let mgr = manager_with_stub(&tmp, write_stub(tmp.path(), "run"));
        let input = tmp.path().join("film.mkv");
        std::fs::write(&input, b"x").unwrap();
        crate::keyframes::seed_for_test(&mgr.cache_root, &input, vec![0.0, 4.171, 8.342]).await;
        let mut opts = StartOpts {
            start_secs: 5,
            duration_secs: Some(12),
            ..opts(input.to_str().unwrap())
        };
        if let TranscodePlan::Transcode { alt_audio, .. } = &mut opts.plan {
            alt_audio.push((1, crate::plan::AudioOp::Copy));
        }
        let id = mgr.start(opts).await.unwrap();
        let dir = mgr.manifest_path(&id).await.unwrap();
        let dir = dir.parent().unwrap();
        let main = wait_for_args(&dir.join("args.txt"), |_| true).await;
        let audio = wait_for_args(&dir.join("audio_args.txt"), |_| true).await;
        assert_eq!(arg_after(&main, "-ss"), Some("4.169"), "{main:?}");
        assert_eq!(arg_after(&audio, "-ss"), Some("4.169"), "{audio:?}");
        mgr.stop(&id).await;
    }

    // A transport stream whose PTS wraps 4.7 s in: with the exact seek ffmpeg
    // can copy nothing at all (see keyframes::exact_seek_trusted), so it keeps
    // the seek it has on main.
    #[tokio::test]
    async fn a_title_stamped_before_zero_keeps_the_whole_second_seek() {
        let tmp = tempfile::tempdir().unwrap();
        let mgr = manager_with_stub(&tmp, write_stub(tmp.path(), "run"));
        let input = tmp.path().join("wrap.ts");
        std::fs::write(&input, b"x").unwrap();
        crate::keyframes::seed_for_test(
            &mgr.cache_root,
            &input,
            (0..6).map(|i| -4.717689 + f64::from(i) * 2.0).collect(),
        )
        .await;
        let id = mgr
            .start(StartOpts {
                start_secs: 11,
                duration_secs: Some(12),
                ..opts(input.to_str().unwrap())
            })
            .await
            .unwrap();
        let dir = mgr.manifest_path(&id).await.unwrap();
        let args = wait_for_args(&dir.parent().unwrap().join("args.txt"), |_| true).await;
        let ss = arg_after(&args, "-ss").expect("a resume still seeks");
        assert!(ss.parse::<u64>().is_ok(), "a whole second: {args:?}");
        assert!(!args.iter().any(|s| s == "-copypriorss"), "{args:?}");
        assert!(args.iter().any(|s| s == "-start_number"), "{args:?}");
        mgr.stop(&id).await;
    }

    // Rig finding 4 (seek-large-start-ts-at-5): the cached keyframes of an
    // MPEG-TS whose first PTS is 86400 s were compared with the resume offset
    // as they were, none was at or before 5 s, and ffmpeg got no `-ss` at all.
    #[tokio::test]
    async fn warm_copy_resume_of_a_title_with_a_large_first_pts_still_seeks() {
        let tmp = tempfile::tempdir().unwrap();
        let mgr = manager_with_stub(&tmp, write_stub(tmp.path(), "run"));
        let input = tmp.path().join("broadcast.ts");
        std::fs::write(&input, b"x").unwrap();
        crate::keyframes::seed_with_start_for_test(
            &mgr.cache_root,
            &input,
            (0..6).map(|i| 86400.0 + f64::from(i) * 2.0).collect(),
            86399.978667,
        )
        .await;
        let id = mgr
            .start(StartOpts {
                start_secs: 5,
                duration_secs: Some(12),
                ..opts(input.to_str().unwrap())
            })
            .await
            .unwrap();
        let dir = mgr.manifest_path(&id).await.unwrap();
        let args = wait_for_args(&dir.parent().unwrap().join("args.txt"), |_| true).await;
        // The keyframe 4.021 s into the title opens segment 2.
        assert_eq!(arg_after(&args, "-ss"), Some("4.019"), "{args:?}");
        assert_eq!(arg_after(&args, "-start_number"), Some("2"), "{args:?}");
        // What a damage repair would count on from is that keyframe on the
        // title's timeline, the one `-ss` is on: 4.021 s, not 86404 s.
        let began = mgr.sessions.lock().await[&id].keyframe_secs;
        assert_eq!(began.map(|k| (k * 1000.0).round() as i64), Some(4021));
        // The native manifest is on the same timeline: 12 s from 0, six
        // segments, resuming in the third, [4.021, 6.021).
        let manifest = mgr.vod_manifest(&id).await.expect("a finite manifest");
        assert_eq!(manifest.matches("#EXTINF:").count(), 6, "{manifest}");
        assert!(
            manifest.contains("#EXT-X-START:TIME-OFFSET=5.021"),
            "{manifest}"
        );
        mgr.stop(&id).await;
    }

    // The same, against real media: an MPEG-TS stamped from 86400 s.
    #[cfg(feature = "requires-ffmpeg")]
    #[tokio::test]
    async fn real_ffmpeg_warm_copy_resume_of_a_large_first_pts_ts_starts_at_the_offset() {
        let Some(ffmpeg) = real_ffmpeg() else { return };
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("broadcast.ts");
        let made = std::process::Command::new(&ffmpeg)
            .args(["-hide_banner", "-loglevel", "error", "-y"])
            .args([
                "-f",
                "lavfi",
                "-i",
                "testsrc=size=320x240:rate=24:duration=8",
            ])
            .args(["-f", "lavfi", "-i", "sine=frequency=440:duration=8"])
            .args([
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-pix_fmt",
                "yuv420p",
            ])
            .args([
                "-bf",
                "2",
                "-g",
                "48",
                "-keyint_min",
                "48",
                "-sc_threshold",
                "0",
            ])
            .args(["-c:a", "aac", "-output_ts_offset", "86400", "-f", "mpegts"])
            .arg(&src)
            .status()
            .expect("spawn ffmpeg to build the fixture");
        assert!(made.success(), "ffmpeg failed to build the fixture");

        let mgr = SessionManager::new(
            Limiter::new(Caps {
                max_total: 4,
                max_cpu: 4,
            }),
            ffmpeg.clone(),
            tmp.path().join("sessions"),
            HwEncoder::Cpu,
        );
        let kf = crate::keyframes::ensure(&mgr.cache_root, &ffmpeg, &src)
            .await
            .expect("keyframe probe");
        assert_eq!(kf.len(), 4, "{kf:?}");
        assert!(
            kf[0] < 1.0 && (kf[2] - kf[0] - 4.0).abs() < 0.001,
            "keyframes every 2 s from the start of the title: {kf:?}"
        );
        let id = mgr
            .start(StartOpts {
                start_secs: 5,
                duration_secs: Some(8),
                ..opts(src.to_str().unwrap())
            })
            .await
            .unwrap();
        let manifest = mgr.manifest_path(&id).await.unwrap();
        wait_for(|| std::fs::read_to_string(&manifest).is_ok_and(|m| m.contains("#EXT-X-ENDLIST")))
            .await;
        let dir = manifest.parent().unwrap();
        let listed: Vec<String> = std::fs::read_to_string(&manifest)
            .unwrap()
            .lines()
            .filter(|l| l.starts_with("seg_"))
            .map(str::to_string)
            .collect();
        // From 0 this is four segments of 48 frames; from the keyframe at 4 s,
        // the last two.
        assert_eq!(listed, ["seg_00002.ts", "seg_00003.ts"]);
        let frames: Vec<usize> = listed
            .iter()
            .map(|seg| packet_times(&ffmpeg, &dir.join(seg), "v:0").len())
            .collect();
        assert_eq!(frames, [48, 48]);
        mgr.stop(&id).await;
    }

    #[tokio::test]
    async fn only_a_copy_resume_past_segment_zero_seeks_to_a_keyframe() {
        let tmp = tempfile::tempdir().unwrap();
        let (mgr, opts) = warm_copy_title(&tmp).await;
        // Inside segment 0 the copy starts with the file: no seek at all.
        let id = mgr
            .start(StartOpts {
                start_secs: 1,
                ..opts.clone()
            })
            .await
            .unwrap();
        let dir = mgr.manifest_path(&id).await.unwrap();
        let args = wait_for_args(&dir.parent().unwrap().join("args.txt"), |_| true).await;
        assert!(!args.iter().any(|s| s == "-ss"), "{args:?}");
        assert!(!args.iter().any(|s| s == "-copypriorss"), "{args:?}");
        mgr.stop(&id).await;
        // A re-encode cuts where it is told to: whole-second seek, as before.
        let id = mgr
            .start(StartOpts {
                start_secs: 5,
                ..encode_opts_id(&opts.input_path, 8)
            })
            .await
            .unwrap();
        let dir = mgr.manifest_path(&id).await.unwrap();
        let args = wait_for_args(&dir.parent().unwrap().join("args.txt"), |_| true).await;
        assert_eq!(arg_after(&args, "-ss"), Some("4"), "{args:?}");
        assert!(!args.iter().any(|s| s == "-copypriorss"), "{args:?}");
        mgr.stop(&id).await;
    }

    /// Real ffmpeg, for the tests behind `requires-ffmpeg`: the same override
    /// as `tests/real_ffmpeg.rs`. `None` (the test skips) when it cannot run.
    #[cfg(feature = "requires-ffmpeg")]
    fn real_ffmpeg() -> Option<String> {
        let bin = std::env::var("TRANSCODER_FFMPEG_BIN").unwrap_or_else(|_| "ffmpeg".into());
        let runs = std::process::Command::new(&bin)
            .arg("-version")
            .output()
            .is_ok_and(|o| o.status.success());
        if !runs {
            eprintln!("SKIP: {bin} is not runnable");
        }
        runs.then_some(bin)
    }

    /// `pts_time` of every packet of stream `sel` (`v:0`/`a:0`) in `file`.
    #[cfg(feature = "requires-ffmpeg")]
    fn packet_times(ffmpeg: &str, file: &std::path::Path, sel: &str) -> Vec<f64> {
        let ffprobe = std::env::var("TRANSCODER_FFPROBE_BIN")
            .unwrap_or_else(|_| ffmpeg.replace("ffmpeg", "ffprobe"));
        let out = std::process::Command::new(ffprobe)
            .args(["-v", "error", "-select_streams", sel])
            .args(["-show_entries", "packet=pts_time", "-of", "csv=p=0"])
            .arg(file)
            .output()
            .expect("ffprobe");
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter_map(|l| l.trim().trim_end_matches(',').parse().ok())
            .collect()
    }

    /// An H.264 clip with B-frames and a keyframe every 2 s at 24 fps, plus a
    /// sine track; `output` picks the streams' codecs, the muxer and its path.
    #[cfg(feature = "requires-ffmpeg")]
    fn make_clip(ffmpeg: &str, secs: u32, output: &[&str]) {
        let made = std::process::Command::new(ffmpeg)
            .args(["-hide_banner", "-loglevel", "error", "-y", "-f", "lavfi"])
            .args([
                "-i",
                &format!("testsrc=size=320x240:rate=24:duration={secs}"),
            ])
            .args(["-f", "lavfi"])
            .args(["-i", &format!("sine=frequency=440:duration={secs}")])
            .args(["-c:v", "libx264", "-preset", "ultrafast", "-pix_fmt"])
            .args(["yuv420p", "-bf", "2", "-g", "48", "-keyint_min", "48"])
            .args(["-sc_threshold", "0"])
            .args(output)
            .status()
            .expect("spawn ffmpeg to build the fixture");
        assert!(made.success(), "ffmpeg failed to build the fixture");
    }

    /// What a warm copy-remux resume of `src` wrote, once ffmpeg finished: the
    /// listed segments, each one's video packet times, and the audio packet
    /// times of the first.
    #[cfg(feature = "requires-ffmpeg")]
    async fn real_warm_copy_resume(
        ffmpeg: &str,
        src: &std::path::Path,
        start_secs: u64,
        duration_secs: i64,
        audio_index: usize,
    ) -> (Vec<String>, Vec<Vec<f64>>, Vec<f64>) {
        let scratch = tempfile::tempdir().unwrap();
        let mgr = SessionManager::new(
            Limiter::new(Caps {
                max_total: 4,
                max_cpu: 4,
            }),
            ffmpeg.to_string(),
            scratch.path().join("sessions"),
            HwEncoder::Cpu,
        );
        crate::keyframes::ensure(&mgr.cache_root, ffmpeg, src)
            .await
            .expect("keyframe probe");
        let id = mgr
            .start(StartOpts {
                start_secs,
                duration_secs: Some(duration_secs),
                plan: TranscodePlan::Transcode {
                    video: VideoOp::Copy,
                    audio: AudioOp::Copy,
                    subtitle: SubtitleOp::None,
                    segment_format: crate::plan::SegmentFormat::MpegTs,
                    audio_index,
                    extra_audio: Vec::new(),
                    alt_audio: Vec::new(),
                    reason: "test".into(),
                },
                ..opts(src.to_str().unwrap())
            })
            .await
            .unwrap();
        let manifest = mgr.manifest_path(&id).await.unwrap();
        wait_for(|| std::fs::read_to_string(&manifest).is_ok_and(|m| m.contains("#EXT-X-ENDLIST")))
            .await;
        let dir = manifest.parent().unwrap();
        let listed: Vec<String> = std::fs::read_to_string(&manifest)
            .unwrap()
            .lines()
            .filter(|l| l.starts_with("seg_"))
            .map(str::to_string)
            .collect();
        let video = listed
            .iter()
            .map(|seg| packet_times(ffmpeg, &dir.join(seg), "v:0"))
            .collect();
        let first_audio = listed
            .first()
            .map(|seg| packet_times(ffmpeg, &dir.join(seg), "a:0"))
            .unwrap_or_default();
        // A resume that ran to its end is served as ended, once the child has
        // exited cleanly: the on-disk playlist and the synthesized whole-title
        // one alike.
        let mut served = String::new();
        for _ in 0..1000 {
            let bytes = mgr.media_playlist(&id).await.unwrap().unwrap();
            served = String::from_utf8(bytes).unwrap();
            if served.contains("#EXT-X-ENDLIST") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(served.contains("#EXT-X-ENDLIST"), "{served}");
        let whole = mgr.vod_manifest(&id).await.expect("a whole-title playlist");
        assert!(whole.trim_end().ends_with("#EXT-X-ENDLIST"), "{whole}");
        mgr.stop(&id).await;
        (listed, video, first_audio)
    }

    // The exact seek on the other containers a copy-remux resume meets: an
    // ordinary MPEG-TS (seeks by DTS, starts at 1.4 s) and an MP4 that is not
    // direct-played (seeks by PTS). 8 s, resumed at 5 s: the copy starts on
    // the keyframe 4 s in, and its first segment has video and audio together.
    #[cfg(feature = "requires-ffmpeg")]
    #[tokio::test]
    async fn real_ffmpeg_warm_copy_resume_starts_on_its_keyframe_in_mpegts_and_mp4() {
        let Some(ffmpeg) = real_ffmpeg() else { return };
        let tmp = tempfile::tempdir().unwrap();
        for (name, muxer, audio_lead) in [("plain.ts", "mpegts", 0.1), ("plain.mp4", "mp4", 0.1)] {
            let src = tmp.path().join(name);
            make_clip(
                &ffmpeg,
                8,
                &["-c:a", "aac", "-f", muxer, src.to_str().unwrap()],
            );
            let (listed, video, first_audio) = real_warm_copy_resume(&ffmpeg, &src, 5, 8, 0).await;
            assert_eq!(
                video.iter().map(Vec::len).collect::<Vec<_>>(),
                [48, 48],
                "{name}: two segments of 48 frames from the keyframe at 4 s: {listed:?}"
            );
            // On the title's timeline both containers number them alike.
            assert_eq!(listed, ["seg_00002.ts", "seg_00003.ts"], "{name}");
            let start = |t: &[f64]| t.iter().copied().fold(f64::INFINITY, f64::min);
            let lead = start(&video[0]) - start(&first_audio);
            assert!(
                (-0.1..=audio_lead).contains(&lead),
                "{name}: audio and video of the first segment start {lead} s apart"
            );
        }
    }

    // A transport stream whose PTS wraps 4.7 s in, with two audio tracks of
    // which the second is played. The exact seek made ffmpeg 6.1 copy nothing
    // (see keyframes::exact_seek_trusted); main's whole-second seek plays.
    #[cfg(feature = "requires-ffmpeg")]
    #[tokio::test]
    async fn real_ffmpeg_warm_copy_resume_past_a_pts_wrap_still_copies_video_and_audio() {
        let Some(ffmpeg) = real_ffmpeg() else { return };
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("wrap.ts");
        make_clip(
            &ffmpeg,
            12,
            &[
                "-map",
                "0:v",
                "-map",
                "1:a",
                "-map",
                "1:a",
                "-c:a:0",
                "aac",
                "-c:a:1",
                "ac3",
                "-output_ts_offset",
                "95439",
                "-muxdelay",
                "0",
                "-f",
                "mpegts",
                src.to_str().unwrap(),
            ],
        );
        for start_secs in [3, 6, 9] {
            let (listed, video, first_audio) =
                real_warm_copy_resume(&ffmpeg, &src, start_secs, 12, 1).await;
            let frames: usize = video.iter().map(Vec::len).sum();
            // Never later than the keyframe after the offset, never nothing.
            let latest = (12 - (start_secs as usize).div_ceil(2) * 2 - 2) * 24;
            assert!(
                frames >= latest && frames > 0,
                "resume at {start_secs} s copied {frames} video packets: {listed:?}"
            );
            assert!(
                !video[0].is_empty() && !first_audio.is_empty(),
                "resume at {start_secs} s: the first segment lacks video or audio"
            );
        }
    }

    // Rig finding 1, against real media: H.264 with B-frames in Matroska,
    // keyframes every 2 s, resumed at 5 s with a warm keyframe cache. The
    // copied video began at the keyframe at 2 s (144 packets instead of 96);
    // with the audio re-encoded, the first segment then held no audio at all,
    // which hls.js answers with a fatal bufferAppendError
    // (seek-ac3-51-mkv-at-5).
    #[cfg(feature = "requires-ffmpeg")]
    #[tokio::test]
    async fn real_ffmpeg_warm_copy_resume_starts_on_its_keyframe_with_audio() {
        let Some(ffmpeg) = real_ffmpeg() else { return };
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("bframes.mkv");
        let made = std::process::Command::new(&ffmpeg)
            .args(["-hide_banner", "-loglevel", "error", "-y"])
            .args([
                "-f",
                "lavfi",
                "-i",
                "testsrc=size=320x240:rate=24:duration=8",
            ])
            .args(["-f", "lavfi", "-i", "sine=frequency=440:duration=8"])
            .args([
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-pix_fmt",
                "yuv420p",
            ])
            .args([
                "-bf",
                "2",
                "-g",
                "48",
                "-keyint_min",
                "48",
                "-sc_threshold",
                "0",
            ])
            .args(["-c:a", "ac3"])
            .arg(&src)
            .status()
            .expect("spawn ffmpeg to build the fixture");
        assert!(made.success(), "ffmpeg failed to build the fixture");

        for audio in [AudioOp::Copy, AudioOp::EncodeAac { bitrate_kbps: 128 }] {
            let mgr = SessionManager::new(
                Limiter::new(Caps {
                    max_total: 4,
                    max_cpu: 4,
                }),
                ffmpeg.clone(),
                tmp.path()
                    .join(format!("sessions-{audio:?}").replace(' ', "")),
                HwEncoder::Cpu,
            );
            let kf = crate::keyframes::ensure(&mgr.cache_root, &ffmpeg, &src)
                .await
                .expect("keyframe probe");
            assert_eq!(
                kf.iter().map(|k| k.round()).collect::<Vec<_>>(),
                [0.0, 2.0, 4.0, 6.0],
                "the fixture's keyframes: {kf:?}"
            );
            let id = mgr
                .start(StartOpts {
                    start_secs: 5,
                    duration_secs: Some(8),
                    plan: TranscodePlan::Transcode {
                        video: VideoOp::Copy,
                        audio: audio.clone(),
                        subtitle: SubtitleOp::None,
                        segment_format: crate::plan::SegmentFormat::MpegTs,
                        audio_index: 0,
                        extra_audio: Vec::new(),
                        alt_audio: Vec::new(),
                        reason: "test".into(),
                    },
                    ..opts(src.to_str().unwrap())
                })
                .await
                .unwrap();
            let manifest = mgr.manifest_path(&id).await.unwrap();
            wait_for(|| {
                std::fs::read_to_string(&manifest).is_ok_and(|m| m.contains("#EXT-X-ENDLIST"))
            })
            .await;
            let dir = manifest.parent().unwrap();
            let listed: Vec<String> = std::fs::read_to_string(&manifest)
                .unwrap()
                .lines()
                .filter(|l| l.starts_with("seg_"))
                .map(str::to_string)
                .collect();
            // The grid: segment 2 is [4, 6), segment 3 is [6, 8).
            assert_eq!(listed, ["seg_00002.ts", "seg_00003.ts"], "{audio:?}");
            let video: Vec<Vec<f64>> = listed
                .iter()
                .map(|seg| packet_times(&ffmpeg, &dir.join(seg), "v:0"))
                .collect();
            assert_eq!(
                video.iter().map(Vec::len).collect::<Vec<_>>(),
                [48, 48],
                "{audio:?}: the copy must start on the keyframe at 4 s, 24 fps"
            );
            let first_audio = packet_times(&ffmpeg, &dir.join(&listed[0]), "a:0");
            assert!(
                !first_audio.is_empty(),
                "{audio:?}: the first segment has no audio"
            );
            let start = |t: &[f64]| t.iter().copied().fold(f64::INFINITY, f64::min);
            let lead = start(&video[0]) - start(&first_audio);
            assert!(
                (-0.1..=0.1).contains(&lead),
                "{audio:?}: audio and video of the first segment start {lead} s apart"
            );
            mgr.stop(&id).await;
        }
    }

    #[tokio::test]
    async fn backfill_produces_a_segment_before_the_resume_point() {
        let tmp = tempfile::tempdir().unwrap();
        let mgr = manager_with_stub(&tmp, write_stub(tmp.path(), "run"));
        let id = mgr
            .start(StartOpts {
                start_secs: 600,
                ..encode_opts_id("/lib/a.mkv", 7)
            })
            .await
            .unwrap();
        let dir = mgr
            .manifest_path(&id)
            .await
            .unwrap()
            .parent()
            .unwrap()
            .to_path_buf();
        wait_for(|| dir.join("args.txt").exists()).await;
        assert!(
            !mgr.backfill(&id, 301).await,
            "just past the frontier: the encoder gets there"
        );
        std::fs::remove_file(dir.join("args.txt")).unwrap();
        assert!(
            mgr.backfill(&id, 30).await,
            "a scrub back before the resume point re-encodes from there"
        );
        let args = wait_for_args(&dir.join("args.txt"), |a| {
            a.iter().any(|s| s == "-start_number")
        })
        .await;
        assert_eq!(
            args[args.iter().position(|s| s == "-ss").unwrap() + 1],
            "60",
            "{args:?}"
        );
        assert_eq!(
            args[args.iter().position(|s| s == "-start_number").unwrap() + 1],
            "30",
            "{args:?}"
        );
        mgr.stop(&id).await;
    }

    // 2026-12-26: a UHD copy resumed at 3964 s. The player asked for a segment
    // before the resume point, the restart went to the whole second below its
    // start (3929.30 s gave 3929 s, inside the segment BEFORE), and from there
    // on every file held the stretch the playlist gives the next number.
    #[tokio::test]
    async fn a_copy_backfill_starts_on_the_segment_the_clients_playlist_lists() {
        let tmp = tempfile::tempdir().unwrap();
        let mgr = manager_with_stub(&tmp, write_stub(tmp.path(), "run"));
        let input = tmp.path().join("ragged.mkv");
        std::fs::write(&input, b"x").unwrap();
        // Seconds apart, some closer together than one segment: from 0 every
        // keyframe after the first starts a segment.
        crate::keyframes::seed_for_test(
            &mgr.cache_root,
            &input,
            vec![0.0, 10.0, 12.0, 13.2, 18.0, 26.0, 27.5, 30.0],
        )
        .await;
        let id = mgr
            .start(StartOpts {
                start_secs: 27,
                duration_secs: Some(32),
                ..opts(input.to_str().unwrap())
            })
            .await
            .unwrap();
        let dir = mgr.manifest_path(&id).await.unwrap();
        let dir = dir.parent().unwrap();
        let args = wait_for_args(&dir.join("args.txt"), |_| true).await;
        // Segment 5 starts at 26 s and ends at the keyframe at 27.5 s, which a
        // copy started at 26 s only cuts at when it cuts at every keyframe.
        assert_eq!(arg_after(&args, "-ss"), Some("25.998"), "{args:?}");
        assert_eq!(arg_after(&args, "-start_number"), Some("5"), "{args:?}");
        assert_eq!(arg_after(&args, "-hls_time"), Some("0.001"), "{args:?}");
        let playlist = mgr.vod_manifest(&id).await.expect("a whole-title playlist");
        let listed: Vec<&str> = playlist
            .lines()
            .filter_map(|l| l.strip_prefix("#EXTINF:"))
            .collect();
        assert_eq!(
            listed,
            [
                "10.000000,",
                "2.000000,",
                "1.200000,",
                "4.800000,",
                "8.000000,",
                "1.500000,",
                "2.500000,",
                "2.000000,"
            ],
            "the segments a play from the start lists"
        );

        // Segment 3 is [13.2, 18): the copy restarts on that keyframe, under
        // that number, and cuts at 18, 26, 27.5 and 30 s as the list says.
        std::fs::remove_file(dir.join("args.txt")).unwrap();
        assert!(mgr.backfill(&id, 3).await);
        let args = wait_for_args(&dir.join("args.txt"), |_| true).await;
        assert_eq!(arg_after(&args, "-ss"), Some("13.198"), "{args:?}");
        assert_eq!(arg_after(&args, "-start_number"), Some("3"), "{args:?}");
        assert_eq!(arg_after(&args, "-hls_time"), Some("2"), "{args:?}");

        // Segment 2 is [12, 13.2), shorter than the default segment length.
        std::fs::remove_file(dir.join("args.txt")).unwrap();
        assert!(mgr.backfill(&id, 2).await);
        let args = wait_for_args(&dir.join("args.txt"), |_| true).await;
        assert_eq!(arg_after(&args, "-ss"), Some("11.998"), "{args:?}");
        assert_eq!(arg_after(&args, "-start_number"), Some("2"), "{args:?}");
        assert_eq!(arg_after(&args, "-hls_time"), Some("0.001"), "{args:?}");

        // The client does not read its playlist again, so it must not change.
        assert_eq!(mgr.vod_manifest(&id).await, Some(playlist));
        mgr.stop(&id).await;
    }

    // The same against real media, by what is in the files: the number of
    // video frames under each segment number is the length the playlist gives
    // that number, at the resume and after each backfill.
    #[cfg(feature = "requires-ffmpeg")]
    #[tokio::test]
    async fn real_ffmpeg_a_copy_backfill_writes_the_segments_the_playlist_lists() {
        let Some(ffmpeg) = real_ffmpeg() else { return };
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("ragged.mkv");
        // 20 s at 24 fps, keyframes at 0, 5, 6.25, 7, 11, 12.5 and 16 s.
        let made = std::process::Command::new(&ffmpeg)
            .args(["-hide_banner", "-loglevel", "error", "-y", "-f", "lavfi"])
            .args(["-i", "testsrc=size=320x240:rate=24:duration=20"])
            .args(["-f", "lavfi", "-i", "sine=frequency=440:duration=20"])
            .args(["-c:v", "libx264", "-preset", "ultrafast", "-pix_fmt"])
            .args(["yuv420p", "-bf", "2", "-g", "480", "-keyint_min", "480"])
            .args(["-sc_threshold", "0", "-force_key_frames"])
            .args(["5,6.25,7,11,12.5,16", "-c:a", "aac"])
            .arg(&src)
            .status()
            .expect("spawn ffmpeg to build the fixture");
        assert!(made.success(), "ffmpeg failed to build the fixture");
        let mgr = SessionManager::new(
            Limiter::new(Caps {
                max_total: 4,
                max_cpu: 4,
            }),
            ffmpeg.clone(),
            tmp.path().join("sessions"),
            HwEncoder::Cpu,
        );
        let kf = crate::keyframes::ensure(&mgr.cache_root, &ffmpeg, &src)
            .await
            .expect("keyframe probe");
        assert_eq!(
            kf.iter()
                .map(|k| (k * 4.0).round() / 4.0)
                .collect::<Vec<_>>(),
            [0.0, 5.0, 6.25, 7.0, 11.0, 12.5, 16.0],
            "the fixture's keyframes: {kf:?}"
        );
        // Resumed at 12 s: in segment 4, which starts at 11 s and is 1.5 s long.
        let id = mgr
            .start(StartOpts {
                start_secs: 12,
                duration_secs: Some(20),
                ..opts(src.to_str().unwrap())
            })
            .await
            .unwrap();
        let manifest = mgr.manifest_path(&id).await.unwrap();
        let playlist = mgr.vod_manifest(&id).await.expect("a whole-title playlist");
        // The frames from each keyframe to the next. The playlist lists those
        // lengths (to a frame: the title's clock starts with its audio).
        const FRAMES: [usize; 7] = [120, 30, 18, 96, 36, 84, 96];
        let listed: Vec<usize> = playlist
            .lines()
            .filter_map(|l| l.strip_prefix("#EXTINF:"))
            .map(|d| (d.trim_end_matches(',').parse::<f64>().unwrap() * 24.0).round() as usize)
            .collect();
        assert!(
            listed.len() == FRAMES.len()
                && listed.iter().zip(FRAMES).all(|(l, f)| l.abs_diff(f) <= 1),
            "{playlist}"
        );

        // Once the copy that starts with segment `first` has finished: the
        // video frames in each file it wrote, by segment number.
        let written = async |first: u64| {
            let on_disk = || std::fs::read_to_string(&manifest).unwrap_or_default();
            wait_for(|| {
                let text = on_disk();
                text.contains("#EXT-X-ENDLIST")
                    && text.lines().find_map(segment_index) == Some(first)
            })
            .await;
            on_disk()
                .lines()
                .filter_map(|l| segment_index(l).map(|i| (i, l.to_string())))
                .map(|(i, name)| {
                    let file = manifest.parent().unwrap().join(name);
                    (i as usize, packet_times(&ffmpeg, &file, "v:0").len())
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(written(4).await, [(4, 36), (5, 84), (6, 96)]);
        // The player asks for the segment before the resume point, then for
        // one further back that is shorter than the default segment length.
        for first in [3, 1] {
            assert!(mgr.backfill(&id, first).await, "segment {first}");
            let files = written(first).await;
            assert_eq!(
                files,
                (first as usize..7)
                    .map(|i| (i, FRAMES[i]))
                    .collect::<Vec<_>>(),
                "after a backfill of segment {first}"
            );
        }
        assert_eq!(mgr.vod_manifest(&id).await, Some(playlist));
        mgr.stop(&id).await;
    }

    // A copy's segments run from one source keyframe to the next, so they are
    // seldom HLS_SEGMENT_SECS long. A crash respawn counted 2 s for each one
    // the dead child had finished: here it went on at 4 s under the number of
    // the segment that starts at 12 s, and cut every 2 s from there.
    #[tokio::test]
    async fn a_crashed_copy_goes_on_at_the_keyframe_of_its_next_playlist_segment() {
        let tmp = tempfile::tempdir().unwrap();
        let mgr = manager_with_stub(&tmp, write_crash_once_stub(tmp.path()));
        let input = tmp.path().join("ragged.mkv");
        std::fs::write(&input, b"x").unwrap();
        let kf = vec![0.0, 10.0, 12.0, 13.2, 18.0, 26.0, 27.5, 30.0];
        crate::keyframes::seed_for_test(&mgr.cache_root, &input, kf.clone()).await;
        let id = mgr
            .start(StartOpts {
                duration_secs: Some(32),
                ..opts(input.to_str().unwrap())
            })
            .await
            .unwrap();
        let dir = session_dir(&mgr, &id).await;
        // The first child listed segments 0 and 1 and died; the second records
        // its argv. Segment 2 is [12, 13.2): shorter than the default segment
        // length, so the copy that starts there cuts at every keyframe.
        let args = wait_for_args(&dir.join("args.txt"), |_| true).await;
        assert_eq!(arg_after(&args, "-ss"), Some("11.998"), "{args:?}");
        assert_eq!(arg_after(&args, "-hls_time"), Some("0.001"), "{args:?}");
        // It appends to the list that starts with segment 0 (see crash_resume).
        assert!(args.iter().any(|s| s.contains("append_list")), "{args:?}");
        assert_eq!(arg_after(&args, "-start_number"), None, "{args:?}");
        assert_eq!(mgr.sessions.lock().await[&id].start_number, 2);
        assert_eq!(mgr.list().await[0].start_secs, 12);
        // The playlist is still the one a play from the start lists, with the
        // seam marked.
        let whole = crate::vod_manifest::synthesize_copy(&kf, 32.0, 0, false).unwrap();
        assert_eq!(
            mgr.vod_manifest(&id).await,
            Some(crate::vod_manifest::mark_discontinuities(whole, &[2]))
        );
        mgr.stop(&id).await;
    }

    #[tokio::test]
    async fn a_resumed_copy_that_crashes_twice_stays_on_the_playlist_its_client_holds() {
        let tmp = tempfile::tempdir().unwrap();
        let mgr = manager_with_stub(&tmp, write_stub(tmp.path(), "run"));
        let input = tmp.path().join("ragged.mkv");
        std::fs::write(&input, b"x").unwrap();
        crate::keyframes::seed_for_test(
            &mgr.cache_root,
            &input,
            vec![0.0, 10.0, 12.0, 13.2, 18.0, 26.0, 27.5, 30.0],
        )
        .await;
        // Resumed at 13 s: in segment 2, which starts at 12 s.
        let id = mgr
            .start(StartOpts {
                start_secs: 13,
                duration_secs: Some(32),
                ..opts(input.to_str().unwrap())
            })
            .await
            .unwrap();
        let dir = session_dir(&mgr, &id).await;
        let args = wait_for_args(&dir.join("args.txt"), |_| true).await;
        assert_eq!(arg_after(&args, "-ss"), Some("11.998"), "{args:?}");
        assert_eq!(arg_after(&args, "-start_number"), Some("2"), "{args:?}");
        let playlist = mgr.vod_manifest(&id).await.expect("a whole-title playlist");

        // The child dies with segments 2..=`last` listed and the next one
        // half-written; the argv of the one that takes over, and that child.
        let crash_after = async |last: u64| {
            // The stub writes seg_00000.ts last: once it is there, the stub
            // overwrites nothing of what is laid out here.
            wait_for(|| dir.join("seg_00000.ts").exists()).await;
            for name in ["seg_00000.ts", "args.txt"] {
                std::fs::remove_file(dir.join(name)).unwrap();
            }
            let mut listed = String::from("#EXTM3U\n");
            for i in 2..=last + 1 {
                std::fs::write(dir.join(format!("seg_{i:05}.ts")), b"seg").unwrap();
                if i <= last {
                    listed.push_str(&format!("#EXTINF:2.0,\nseg_{i:05}.ts\n"));
                }
            }
            std::fs::write(dir.join("index.m3u8"), listed).unwrap();
            let Respawn::Ok(child) = mgr.respawn(&id, RespawnMode::Crash).await else {
                panic!("crash respawn failed")
            };
            (wait_for_args(&dir.join("args.txt"), |_| true).await, child)
        };

        // Segments 2 [12, 13.2) and 3 [13.2, 18) are 6 s together, not 4:
        // segment 4 starts on the keyframe at 18 s, and the default
        // -hls_time cuts at 26, 27.5 and 30 s from there, as the list says.
        let (args, mut first) = crash_after(3).await;
        assert_eq!(arg_after(&args, "-ss"), Some("17.998"), "{args:?}");
        assert_eq!(arg_after(&args, "-start_number"), Some("2"), "{args:?}");
        assert_eq!(arg_after(&args, "-hls_time"), Some("2"), "{args:?}");
        assert_eq!(mgr.list().await[0].start_secs, 18);

        // It dies in turn with segment 4 [18, 26) finished. Segment 5 is
        // [26, 27.5), which only a copy that cuts at every keyframe writes.
        let (args, mut second) = crash_after(4).await;
        assert_eq!(arg_after(&args, "-ss"), Some("25.998"), "{args:?}");
        assert_eq!(arg_after(&args, "-start_number"), Some("2"), "{args:?}");
        assert_eq!(arg_after(&args, "-hls_time"), Some("0.001"), "{args:?}");
        assert_eq!(mgr.sessions.lock().await[&id].start_number, 5);

        // The client does not read its playlist again: a later copy of it
        // differs only by the two seams.
        assert_eq!(
            mgr.vod_manifest(&id).await,
            Some(crate::vod_manifest::mark_discontinuities(playlist, &[4, 5]))
        );
        kill_child(&mut first, &id).await;
        kill_child(&mut second, &id).await;
        mgr.stop(&id).await;
    }

    // The same against real media, by what is in the files: after each crash
    // every segment number, old and new, holds the frames the playlist gives it.
    #[cfg(feature = "requires-ffmpeg")]
    #[tokio::test]
    async fn real_ffmpeg_a_crashed_copy_goes_on_writing_the_segments_the_playlist_lists() {
        let Some(ffmpeg) = real_ffmpeg() else { return };
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("ragged.mkv");
        // 20 s at 24 fps, keyframes at 0, 5, 6.25, 7, 11, 12.5 and 16 s.
        let made = std::process::Command::new(&ffmpeg)
            .args(["-hide_banner", "-loglevel", "error", "-y", "-f", "lavfi"])
            .args(["-i", "testsrc=size=320x240:rate=24:duration=20"])
            .args(["-f", "lavfi", "-i", "sine=frequency=440:duration=20"])
            .args(["-c:v", "libx264", "-preset", "ultrafast", "-pix_fmt"])
            .args(["yuv420p", "-bf", "2", "-g", "480", "-keyint_min", "480"])
            .args(["-sc_threshold", "0", "-force_key_frames"])
            .args(["5,6.25,7,11,12.5,16", "-c:a", "aac"])
            .arg(&src)
            .status()
            .expect("spawn ffmpeg to build the fixture");
        assert!(made.success(), "ffmpeg failed to build the fixture");
        let mgr = SessionManager::new(
            Limiter::new(Caps {
                max_total: 4,
                max_cpu: 4,
            }),
            ffmpeg.clone(),
            tmp.path().join("sessions"),
            HwEncoder::Cpu,
        );
        crate::keyframes::ensure(&mgr.cache_root, &ffmpeg, &src)
            .await
            .expect("keyframe probe");
        let id = mgr
            .start(StartOpts {
                duration_secs: Some(20),
                ..opts(src.to_str().unwrap())
            })
            .await
            .unwrap();
        let manifest = mgr.manifest_path(&id).await.unwrap();
        let playlist = mgr.vod_manifest(&id).await.expect("a whole-title playlist");
        // The frames from each keyframe to the next: the segments from 0.
        const FRAMES: [usize; 7] = [120, 30, 18, 96, 36, 84, 96];
        let on_disk = || std::fs::read_to_string(&manifest).unwrap_or_default();
        let written = || {
            on_disk()
                .lines()
                .filter_map(|l| segment_index(l).map(|i| (i, l.to_string())))
                .map(|(i, name)| {
                    let file = manifest.parent().unwrap().join(name);
                    (i as usize, packet_times(&ffmpeg, &file, "v:0").len())
                })
                .collect::<Vec<_>>()
        };
        let whole: Vec<(usize, usize)> = FRAMES.into_iter().enumerate().collect();
        wait_for(|| on_disk().contains("#EXT-X-ENDLIST")).await;
        assert_eq!(written(), whole, "the copy from the start");

        // A child that dies with `next` segments listed leaves that list and
        // a half-written file. Segment 2 is 0.75 s long, so the copy that goes
        // on there cuts at every keyframe; the one for segment 5 need not.
        for next in [2u64, 5] {
            let mut listed = String::new();
            for line in on_disk().lines() {
                listed.push_str(line);
                listed.push('\n');
                if segment_index(line) == Some(next - 1) {
                    break;
                }
            }
            std::fs::write(&manifest, listed).unwrap();
            let Respawn::Ok(mut child) = mgr.respawn(&id, RespawnMode::Crash).await else {
                panic!("crash respawn failed")
            };
            assert!(child.wait().await.unwrap().success(), "segment {next}");
            assert_eq!(written(), whole, "after a crash before segment {next}");
        }
        assert_eq!(
            mgr.vod_manifest(&id).await,
            Some(crate::vod_manifest::mark_discontinuities(playlist, &[2, 5]))
        );
        mgr.stop(&id).await;
    }

    #[tokio::test]
    async fn an_off_grid_copy_session_keeps_its_on_disk_playlist_after_the_cache_warms() {
        let tmp = tempfile::tempdir().unwrap();
        let mgr = manager_with_stub(&tmp, write_stub(tmp.path(), "run"));
        let input = tmp.path().join("copy.mkv");
        std::fs::write(&input, b"x").unwrap();
        let id = mgr
            .start(StartOpts {
                start_secs: 60,
                duration_secs: Some(180),
                ..opts(input.to_str().unwrap())
            })
            .await
            .unwrap();
        crate::keyframes::seed_for_test(
            &mgr.cache_root,
            &input,
            (0..36).map(|i| f64::from(i) * 5.0).collect(),
        )
        .await;
        assert_eq!(
            mgr.vod_manifest(&id).await,
            None,
            "its segments are numbered from the resume point, not the grid"
        );
        mgr.stop(&id).await;
    }

    #[tokio::test]
    async fn client_bitrate_cap_reaches_the_encoder_and_survives_a_respawn() {
        // The grant's cap must ride StartOpts -> Session -> every spawn's argv,
        // or a seek would silently drop the viewer's Quality pick.
        let tmp = tempfile::tempdir().unwrap();
        let mgr = manager_with_stub(&tmp, write_stub(tmp.path(), "run"));
        let id = mgr
            .start(StartOpts {
                client_max_kbps: Some(4_000),
                ..encode_opts_id("/lib/capped.mkv", 9)
            })
            .await
            .unwrap();
        let manifest = mgr.manifest_path(&id).await.unwrap();
        wait_for(|| manifest.exists()).await;
        let args = manifest.parent().unwrap().join("args.txt");
        let capped = |a: &[String]| a.windows(2).any(|w| w[0] == "-maxrate" && w[1] == "3744k");
        wait_for_args(&args, |a| capped(a)).await;

        assert!(mgr.seek(&id, 60).await, "seek must succeed");
        wait_for_args(&args, |a| {
            capped(a) && a.windows(2).any(|w| w[0] == "-ss" && w[1] == "60")
        })
        .await;
        mgr.stop(&id).await;
    }

    #[tokio::test]
    async fn idle_sweep_reaps_stale_session() {
        let tmp = tempfile::tempdir().unwrap();
        let mgr = manager_with_stub(&tmp, write_stub(tmp.path(), "run"));
        let id = mgr.start(opts("/lib/a.mkv")).await.unwrap();

        // Backdate last_seen well past the 30s idle window.
        {
            let mut g = mgr.sessions.lock().await;
            g.get_mut(&id).unwrap().last_seen = now_secs().saturating_sub(120);
        }
        let reaped = mgr.sweep_idle().await;
        assert_eq!(reaped, vec![id]);
        assert!(mgr.is_empty().await, "stale session must be reaped");
    }

    #[tokio::test]
    async fn fresh_session_is_not_reaped() {
        let tmp = tempfile::tempdir().unwrap();
        let mgr = manager_with_stub(&tmp, write_stub(tmp.path(), "run"));
        let id = mgr.start(opts("/lib/a.mkv")).await.unwrap();
        let reaped = mgr.sweep_idle().await;
        assert!(
            reaped.is_empty(),
            "a just-started session must survive the sweep"
        );
        assert_eq!(mgr.len().await, 1);
        mgr.stop(&id).await;
    }

    #[tokio::test]
    async fn busy_when_global_cap_exhausted() {
        let tmp = tempfile::tempdir().unwrap();
        let mgr = SessionManager::new(
            Limiter::new(Caps {
                max_total: 1,
                max_cpu: 1,
            }),
            write_stub(tmp.path(), "run").to_string_lossy().into_owned(),
            tmp.path().join("s"),
            HwEncoder::VideoToolbox,
        );
        let _id = mgr.start(opts("/lib/a.mkv")).await.unwrap();
        let err = mgr.start(opts("/lib/b.mkv")).await.unwrap_err();
        assert!(
            matches!(err, StartError::Busy(_)),
            "second start past cap must be Busy"
        );
    }

    fn remux_opts_id(input: &str, media_id: i64) -> StartOpts {
        StartOpts {
            source_avg_kbps: None,
            client_max_kbps: None,
            source_profile: None,
            source_odd_size: false,
            source_hdr: false,
            media_id,
            ..opts(input)
        }
    }

    fn encode_opts_id(input: &str, media_id: i64) -> StartOpts {
        StartOpts {
            source_avg_kbps: None,
            client_max_kbps: None,
            media_kind: "movie".into(),
            media_id,
            sub: "plex:42".into(),
            input_path: input.into(),
            plan: TranscodePlan::Transcode {
                segment_format: crate::plan::SegmentFormat::MpegTs,
                video: VideoOp::EncodeH264 {
                    scale_to_height: None,
                    tone_map: false,
                    burn_subtitle_index: None,
                    source_height: None,
                },
                audio: AudioOp::Copy,
                subtitle: SubtitleOp::None,
                audio_index: 0,
                extra_audio: Vec::new(),
                alt_audio: Vec::new(),
                reason: "test".into(),
            },
            start_secs: 0,
            source_codec: Some("hevc".into()),
            source_profile: None,
            source_odd_size: false,
            source_hdr: false,
            duration_secs: None,
            owner: None,
            device: None,
            subtitle: None,
            audio_tracks: Vec::new(),
            subtitle_tracks: Vec::new(),
        }
    }

    #[tokio::test]
    async fn vod_manifest_synthesized_only_for_reencode_not_copy() {
        // Regression: Arcane S1E1 (HEVC Main 10 mkv) failed on AVPlayer with
        // CoreMediaErrorDomain -4 because the HEVC-copy fMP4 path got a
        // synthesized UNIFORM manifest (ceil(dur/2) equal-length segments) while
        // ffmpeg actually cut at source keyframes into far fewer, ragged
        // segments. A copy session may ONLY synthesize from the real keyframe
        // map; with NO cached keyframes (as here — the inputs don't exist) it
        // must fall back to the on-disk playlist (vod_manifest → None). The
        // cache-HIT path is covered by `copy_vod_synthesized_when_keyframes_cached`.
        let tmp = tempfile::tempdir().unwrap();
        let mgr = SessionManager::new(
            Limiter::new(Caps {
                max_total: 4,
                max_cpu: 4,
            }),
            write_stub(tmp.path(), "run").to_string_lossy().into_owned(),
            tmp.path().join("s"),
            HwEncoder::Cpu,
        );

        // H264 copy → TS remux: variable segments → no synthesis.
        let copy_ts = mgr
            .start(StartOpts {
                duration_secs: Some(600),
                source_profile: None,
                source_odd_size: false,
                source_hdr: false,
                ..remux_opts_id("/lib/copy_ts.mkv", 1)
            })
            .await
            .unwrap();
        assert!(
            mgr.vod_manifest(&copy_ts).await.is_none(),
            "copy-to-TS remux must serve the real playlist, not a synthesized uniform one"
        );

        // HEVC copy → fMP4: the Arcane case. Variable segments → no synthesis.
        let hevc_fmp4 = mgr
            .start(StartOpts {
                duration_secs: Some(600),
                source_profile: None,
                source_odd_size: false,
                source_hdr: false,
                plan: TranscodePlan::Transcode {
                    video: VideoOp::Copy,
                    audio: AudioOp::Copy,
                    subtitle: SubtitleOp::None,
                    segment_format: crate::plan::SegmentFormat::Fmp4,
                    audio_index: 0,
                    extra_audio: Vec::new(),
                    alt_audio: Vec::new(),
                    reason: "hevc copy".into(),
                },
                ..remux_opts_id("/lib/arcane.mkv", 2)
            })
            .await
            .unwrap();
        assert!(
            mgr.vod_manifest(&hevc_fmp4).await.is_none(),
            "HEVC-copy fMP4 must serve the real playlist (Arcane -4 regression)"
        );

        // Re-encode → forced keyframes → uniform segments → synthesis is correct.
        let encode = mgr
            .start(StartOpts {
                duration_secs: Some(600),
                source_profile: None,
                source_odd_size: false,
                source_hdr: false,
                ..encode_opts_id("/lib/encode.mkv", 3)
            })
            .await
            .unwrap();
        let m = mgr
            .vod_manifest(&encode)
            .await
            .expect("a re-encode synthesizes a finite VOD playlist");
        assert!(m.contains("#EXT-X-PLAYLIST-TYPE:VOD"));
        assert!(m.trim_end().ends_with("#EXT-X-ENDLIST"));
    }

    /// ffprobe's answer to the header probe for The Lego Movie: UHD HDR10,
    /// Main 10 at the high tier and level 5.1, 23.976 fps.
    const HDR10_HEADER: &str = r#"{"streams": [{"codec_name": "hevc", "color_transfer": "smpte2084", "r_frame_rate": "24000/1001", "avg_frame_rate": "24000/1001", "extradata": "\n00000000: 0122 2000 0000 9000 0000 0000 99f0 00fc  .\" .............\n"}]}"#;

    /// A manager whose ffmpeg stub has an `ffprobe` beside it that answers the
    /// header probe with `header` (an empty one fails it), and the path of a
    /// source file with a warm keyframe cache.
    async fn manager_with_header_probe(
        tmp: &tempfile::TempDir,
        header: &str,
    ) -> (SessionManager, String) {
        let bin = tmp.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        // `ffprobe_bin` looks beside a binary that is named `ffmpeg`.
        let ffmpeg = bin.join("ffmpeg");
        std::fs::rename(write_stub(&bin, "run"), &ffmpeg).unwrap();
        let ffprobe = bin.join("ffprobe");
        let answer = match header {
            "" => String::new(),
            header => format!(
                "case \" $* \" in *\" -show_data \"*) cat <<'EOF'\n{header}\nEOF\nexit 0;; esac\n"
            ),
        };
        std::fs::write(&ffprobe, format!("#!/bin/sh\n{answer}exit 1\n")).unwrap();
        std::fs::set_permissions(&ffprobe, std::fs::Permissions::from_mode(0o755)).unwrap();
        // Linux: a thread forking while the stub was open for writing makes
        // exec fail ETXTBSY until that child execs. One clean exec settles it.
        for _ in 0..100 {
            match std::process::Command::new(&ffprobe).status() {
                Err(e) if e.raw_os_error() == Some(26) => {
                    std::thread::sleep(Duration::from_millis(10))
                }
                r => {
                    r.unwrap();
                    break;
                }
            }
        }
        let tmp_root = tmp.path().join("s");
        let mgr = SessionManager::new(
            Limiter::new(Caps {
                max_total: 4,
                max_cpu: 4,
            }),
            ffmpeg.to_string_lossy().into_owned(),
            tmp_root.clone(),
            HwEncoder::Cpu,
        );
        let src = tmp.path().join("movie.mkv");
        std::fs::write(&src, b"an identity anchor for the keyframe cache").unwrap();
        crate::keyframes::seed_for_test(
            &tmp_root.join(crate::keyframes::KFCACHE_DIRNAME),
            &src,
            vec![0.0, 1.084, 11.511, 13.347, 23.774, 25.943],
        )
        .await;
        (mgr, src.to_string_lossy().into_owned())
    }

    /// `src` as a video copy with one copied E-AC-3 track and a text subtitle.
    fn subtitled_copy(src: &str, source_hdr: bool, media_id: i64) -> StartOpts {
        StartOpts {
            duration_secs: Some(30),
            source_hdr,
            subtitle: Some(SidecarSubtitle {
                source_index: 2,
                language: Some("eng".into()),
                forced: false,
            }),
            audio_tracks: vec![media_core::models::AudioTrack {
                index: 1,
                codec: Some("eac3".into()),
                channels: Some(6),
                language: Some("eng".into()),
                title: None,
            }],
            plan: TranscodePlan::Transcode {
                video: VideoOp::Copy,
                audio: AudioOp::Copy,
                subtitle: SubtitleOp::None,
                segment_format: crate::plan::SegmentFormat::Fmp4,
                audio_index: 0,
                extra_audio: Vec::new(),
                alt_audio: Vec::new(),
                reason: "hevc copy".into(),
            },
            ..remux_opts_id(src, media_id)
        }
    }

    /// Start `opts`, put its extracted subtitle on disk, and ask for the
    /// native master.
    async fn started_master(mgr: &SessionManager, opts: StartOpts) -> (SessionId, Option<String>) {
        let id = mgr.start(opts).await.unwrap();
        let dir = mgr.sessions.lock().await[&id].dir.clone();
        std::fs::write(dir.join(SIDECAR_SUBTITLE_NAME), "WEBVTT\n\n").unwrap();
        let master = mgr.native_master(&id).await;
        (id, master)
    }

    // 2026-12-26: The Lego Movie (UHD HDR10 remux, two SubRip tracks) played
    // its first session on the Apple TV and failed every later one. By then
    // its subtitles were cached, so those sessions got a master, and the
    // master's variant carried no VIDEO-RANGE: AVPlayer failed the item with
    // CoreMediaErrorDomain -12927 as soon as it had read the init segment.
    // Declared as below, the real AVPlayer played it and listed its subtitles.
    #[tokio::test]
    async fn hdr_copy_master_declares_range_frame_rate_and_codecs() {
        let tmp = tempfile::tempdir().unwrap();
        let (mgr, src) = manager_with_header_probe(&tmp, HDR10_HEADER).await;

        // The same file as SDR: the master it always had, nothing declared.
        let (sdr, sdr_master) = started_master(&mgr, subtitled_copy(&src, false, 7)).await;
        let sdr_master = sdr_master.expect("an SDR copy with a subtitle on disk gets a master");
        let variant = "#EXT-X-STREAM-INF:BANDWIDTH=6000000,SUBTITLES=\"subs\"\n";
        assert!(sdr_master.contains(variant), "{sdr_master}");
        mgr.stop(&sdr).await;

        // As HDR: the same master, with the variant saying what the video is.
        let (hdr, hdr_master) = started_master(&mgr, subtitled_copy(&src, true, 8)).await;
        assert_eq!(
            hdr_master.expect("an HDR copy whose stream facts are known gets a master"),
            sdr_master.replace(
                variant,
                "#EXT-X-STREAM-INF:BANDWIDTH=6000000,SUBTITLES=\"subs\",\
                 CODECS=\"hvc1.2.4.H153.90,ec-3\",FRAME-RATE=23.976,VIDEO-RANGE=PQ\n"
            )
        );
        mgr.stop(&hdr).await;
    }

    #[tokio::test]
    async fn hdr_copy_is_served_without_a_native_master_when_a_fact_is_unknown() {
        // ffprobe gives no answer; then one whose transfer is not an HDR one.
        let untagged = HDR10_HEADER.replace("smpte2084", "unknown");
        for header in ["", untagged.as_str()] {
            let tmp = tempfile::tempdir().unwrap();
            let (mgr, src) = manager_with_header_probe(&tmp, header).await;
            let (hdr, master) = started_master(&mgr, subtitled_copy(&src, true, 8)).await;
            assert_eq!(
                master, None,
                "a master with no VIDEO-RANGE fails an HDR item in AVPlayer"
            );
            // The plain whole-title playlist still resolves.
            assert!(mgr.vod_manifest(&hdr).await.is_some());
            mgr.stop(&hdr).await;
        }

        // The video is known, but not a copied audio track's codec, for a
        // plain HDR copy and for a Dolby Vision one; and a Dolby Vision copy
        // over an HLG base, which no real player has been measured on.
        let tmp = tempfile::tempdir().unwrap();
        let (mgr, src) = manager_with_header_probe(&tmp, HDR10_HEADER).await;
        let mut truehd = subtitled_copy(&src, true, 8);
        truehd.audio_tracks[0].codec = Some("truehd".into());
        let mut dolby_truehd = dolby_vision_copy(&src, 1, 9);
        dolby_truehd.audio_tracks[0].codec = Some("truehd".into());
        for opts in [truehd, dolby_truehd, dolby_vision_copy(&src, 4, 10)] {
            let (id, master) = started_master(&mgr, opts).await;
            assert_eq!(master, None);
            assert!(mgr.vod_manifest(&id).await.is_some());
            mgr.stop(&id).await;
        }

        // A record that says HDR10 over a stream whose header says HLG: the
        // two contradict each other, so neither is declared. The same stream
        // with no record is an HLG copy and gets its master.
        let tmp = tempfile::tempdir().unwrap();
        let hlg = HDR10_HEADER.replace("smpte2084", "arib-std-b67");
        let (mgr, src) = manager_with_header_probe(&tmp, &hlg).await;
        let (id, master) = started_master(&mgr, dolby_vision_copy(&src, 1, 8)).await;
        assert_eq!(master, None);
        assert!(mgr.vod_manifest(&id).await.is_some());
        mgr.stop(&id).await;
        let (id, master) = started_master(&mgr, subtitled_copy(&src, true, 9)).await;
        assert!(master.is_some_and(|m| m.contains(",VIDEO-RANGE=HLG\n")));
        mgr.stop(&id).await;
    }

    /// ffprobe's answer to the header probe for a UHD Dolby Vision profile 8
    /// title over an HDR10 base: Main 10 at the main tier and level 5.0,
    /// 23.976 fps.
    const DOLBY_VISION_HEADER: &str = r#"{"streams": [{"codec_name": "hevc", "color_transfer": "smpte2084", "r_frame_rate": "24000/1001", "avg_frame_rate": "24000/1001", "extradata": "\n00000000: 0102 2000 0000 9000 0000 0000 96f0 00fc  .. .............\n"}]}"#;

    /// `src` as a copied Dolby Vision profile 8 stream (level 6) over `base`,
    /// with a copied AC-3 track, a copied AAC track beside it, and a text
    /// subtitle: the tracks of the title the declaration was measured on.
    fn dolby_vision_copy(src: &str, base: u8, media_id: i64) -> StartOpts {
        let mut opts = subtitled_copy(src, true, media_id);
        opts.audio_tracks[0].codec = Some("ac3".into());
        opts.audio_tracks.push(media_core::models::AudioTrack {
            index: 2,
            codec: Some("aac".into()),
            channels: Some(2),
            language: None,
            title: Some("Commentary".into()),
        });
        if let TranscodePlan::Transcode {
            video, extra_audio, ..
        } = &mut opts.plan
        {
            *video = VideoOp::CopyDolbyVision(crate::dovi::DoviP8 { level: 6, base });
            extra_audio.push((1, AudioOp::Copy));
        }
        opts
    }

    // 2026-12-26: a real profile 8 title over an HDR10 base, its init segment
    // carrying the `dvvC` record and its segments the per-frame metadata,
    // played on the real AVPlayer behind exactly this variant line and listed
    // its subtitles. Until then such a copy got no master, so no subtitles in
    // the Apple picker.
    #[tokio::test]
    async fn dolby_vision_copy_master_declares_its_hdr10_base_and_its_record() {
        let tmp = tempfile::tempdir().unwrap();
        let (mgr, src) = manager_with_header_probe(&tmp, DOLBY_VISION_HEADER).await;

        let (dolby, master) = started_master(&mgr, dolby_vision_copy(&src, 1, 8)).await;
        let master = master.expect("a Dolby Vision copy over an HDR10 base gets a master");
        // Byte for byte the playlist that player was given.
        assert_eq!(
            master,
            "#EXTM3U\n#EXT-X-VERSION:4\n\
             #EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"subs\",NAME=\"eng\",LANGUAGE=\"eng\",\
             AUTOSELECT=YES,DEFAULT=NO,FORCED=NO,URI=\"subs.m3u8\"\n\
             #EXT-X-STREAM-INF:BANDWIDTH=6000000,SUBTITLES=\"subs\",\
             CODECS=\"hvc1.2.4.L150.90,ac-3,mp4a.40.2\",\
             SUPPLEMENTAL-CODECS=\"dvh1.08.06/db1p\",FRAME-RATE=23.976,VIDEO-RANGE=PQ\n\
             media.m3u8\n"
        );
        mgr.stop(&dolby).await;

        // The same stream with no record is the HDR10 copy it always was: the
        // same master without the attribute.
        let mut hdr10 = dolby_vision_copy(&src, 1, 9);
        if let TranscodePlan::Transcode { video, .. } = &mut hdr10.plan {
            *video = VideoOp::Copy;
        }
        let (hdr10, hdr10_master) = started_master(&mgr, hdr10).await;
        assert_eq!(
            hdr10_master,
            Some(master.replace(",SUPPLEMENTAL-CODECS=\"dvh1.08.06/db1p\"", ""))
        );
        mgr.stop(&hdr10).await;
    }

    #[tokio::test]
    async fn hdr_master_switched_off_serves_an_hdr_copy_without_a_master() {
        let tmp = tempfile::tempdir().unwrap();
        let (mgr, src) = manager_with_header_probe(&tmp, HDR10_HEADER).await;
        // TRANSCODER_HDR_MASTER=0.
        let mgr = mgr.with_hdr_master(false);
        let (hdr, master) = started_master(&mgr, subtitled_copy(&src, true, 8)).await;
        assert_eq!(master, None);
        assert!(mgr.vod_manifest(&hdr).await.is_some());
        mgr.stop(&hdr).await;
        // A Dolby Vision copy is an HDR copy: the same switch covers it.
        let (dolby, master) = started_master(&mgr, dolby_vision_copy(&src, 1, 9)).await;
        assert_eq!(master, None);
        assert!(mgr.vod_manifest(&dolby).await.is_some());
        mgr.stop(&dolby).await;
    }

    #[tokio::test]
    async fn copy_vod_synthesized_when_keyframes_cached() {
        // With a warm keyframe cache, an HEVC-copy fMP4 session DOES synthesize a
        // finite VOD playlist from the source keyframes — a real scrubber, never
        // "live". (Cold cache → None is covered above.)
        let tmp = tempfile::tempdir().unwrap();
        let tmp_root = tmp.path().join("s");
        let mgr = SessionManager::new(
            Limiter::new(Caps {
                max_total: 4,
                max_cpu: 4,
            }),
            write_stub(tmp.path(), "run").to_string_lossy().into_owned(),
            tmp_root.clone(),
            HwEncoder::Cpu,
        );

        // A real source file so the cache's (mtime,size) identity check passes.
        let src = tmp.path().join("movie.mkv");
        std::fs::write(&src, b"not really a video, just an identity anchor").unwrap();
        let src_str = src.to_string_lossy().into_owned();
        crate::keyframes::seed_for_test(
            &tmp_root.join(crate::keyframes::KFCACHE_DIRNAME),
            &src,
            // A few ragged keyframes spanning [0, 30) (cf. the Goofy golden data).
            vec![0.0, 1.084, 11.511, 13.347, 23.774, 25.943],
        )
        .await;

        let sid = mgr
            .start(StartOpts {
                duration_secs: Some(30),
                source_profile: None,
                source_odd_size: false,
                source_hdr: false,
                plan: TranscodePlan::Transcode {
                    video: VideoOp::Copy,
                    audio: AudioOp::Copy,
                    subtitle: SubtitleOp::None,
                    segment_format: crate::plan::SegmentFormat::Fmp4,
                    audio_index: 0,
                    extra_audio: Vec::new(),
                    alt_audio: Vec::new(),
                    reason: "hevc copy".into(),
                },
                ..remux_opts_id(&src_str, 7)
            })
            .await
            .unwrap();

        let m = mgr
            .vod_manifest(&sid)
            .await
            .expect("cached keyframes → a synthesized VOD playlist");
        assert!(m.contains("#EXT-X-PLAYLIST-TYPE:VOD"));
        assert!(m.trim_end().ends_with("#EXT-X-ENDLIST"));
        assert!(!m.contains("EVENT"));
        assert!(m.contains("seg_00000.m4s\n"), "fMP4 copy segments: {m}");
        // First segment runs to the first keyframe past the 2s grid (11.511s),
        // proving the ragged copy algorithm (not uniform 2s) drove synthesis.
        assert!(m.contains("#EXTINF:11.511000,\n"), "{m}");
        assert_eq!(mgr.media_start_secs(&sid).await, Some(0.0));

        // A resume at 15 s begins at the keyframe before it; without the
        // keyframe map the start is not known.
        let resumed = |input: &str, id: i64| StartOpts {
            duration_secs: Some(30),
            source_profile: None,
            start_secs: 15,
            plan: TranscodePlan::Transcode {
                video: VideoOp::Copy,
                audio: AudioOp::Copy,
                subtitle: SubtitleOp::None,
                segment_format: crate::plan::SegmentFormat::Fmp4,
                audio_index: 0,
                extra_audio: Vec::new(),
                alt_audio: Vec::new(),
                reason: "resume".into(),
            },
            ..remux_opts_id(input, id)
        };
        let copy = mgr.start(resumed(&src_str, 8)).await.unwrap();
        assert_eq!(mgr.media_start_secs(&copy).await, Some(13.347));
        let unmapped = tmp.path().join("other.mkv").to_string_lossy().into_owned();
        let unmapped = mgr.start(resumed(&unmapped, 9)).await.unwrap();
        assert_eq!(mgr.media_start_secs(&unmapped).await, None);

        // Mapped, but stamped from before zero: ffmpeg is not given the exact
        // keyframe, so where the copy begins is not known either, and claiming
        // the mapped one would put every subtitle off by up to a GOP.
        let early = tmp.path().join("early.mkv");
        std::fs::write(&early, b"another identity anchor").unwrap();
        crate::keyframes::seed_for_test(
            &tmp_root.join(crate::keyframes::KFCACHE_DIRNAME),
            &early,
            vec![-0.083, 1.084, 11.511, 13.347, 23.774, 25.943],
        )
        .await;
        let early = mgr
            .start(resumed(&early.to_string_lossy(), 10))
            .await
            .unwrap();
        assert_eq!(mgr.media_start_secs(&early).await, None);
    }

    /// Subtitle passes a stub counted: it fails every one, so nothing is ever
    /// cached, and stays up as the live pipeline.
    fn failing_subtitle_stub(tmp: &tempfile::TempDir) -> (PathBuf, PathBuf) {
        use std::os::unix::fs::PermissionsExt;
        let (stub, passes) = (tmp.path().join("fails.sh"), tmp.path().join("passes"));
        let script = format!(
            "#!/bin/sh\nfor a in \"$@\"; do last=\"$a\"; done\n\
             case \"$last\" in *.vtt|*.vtt.partial) echo \"$@\" >> '{}'; exit 1;; esac\n\
             exec sleep 30\n",
            passes.display()
        );
        std::fs::write(&stub, script).unwrap();
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
        (stub, passes)
    }

    #[test]
    fn play_ocr_setting_defaults_to_quick_and_bounds_numeric_overflow() {
        for quick in [None, Some("quick"), Some(" QUICK ")] {
            let p = PlayOcrPolicy::from_setting(quick).expect("quick default");
            assert_eq!(
                (
                    p.rules.bytes_per_sec,
                    p.rules.quiet,
                    p.max_file_bytes,
                    p.timeout,
                    p.skip_own_quiet
                ),
                (
                    QUICK_OCR_BYTES_PER_SEC,
                    PLAY_OCR_QUIET,
                    Some(QUICK_OCR_MAX_BYTES),
                    Some(QUICK_OCR_TIMEOUT),
                    true
                )
            );
        }
        let overflow = (u64::MAX / 1_000_000 + 1).to_string();
        let max = u64::MAX.to_string();
        for off in [
            "", "   ", "off", "OFF", "0", "fast", "-5", "1.5", &overflow, &max,
        ] {
            assert!(PlayOcrPolicy::from_setting(Some(off)).is_none(), "{off}");
        }
        let n = PlayOcrPolicy::from_setting(Some(" 50 ")).unwrap();
        assert_eq!(
            (
                n.rules.bytes_per_sec,
                n.rules.quiet,
                n.max_file_bytes,
                n.timeout,
                n.skip_own_quiet
            ),
            (50_000_000, PLAY_OCR_QUIET, None, None, false)
        );
    }

    fn ocr_stub(
        tmp: &tempfile::TempDir,
        ffmpeg_body: &str,
    ) -> (crate::subs::ocr::OcrTools, PathBuf) {
        let log = tmp.path().join("ocr_log");
        let ffmpeg = tmp.path().join("ocr_ffmpeg_stub.sh");
        let tesseract = tmp.path().join("ocr_tesseract_stub.sh");
        std::fs::write(
            &ffmpeg,
            format!("#!/bin/sh\necho x >> '{}'\n{ffmpeg_body}\n", log.display()),
        )
        .unwrap();
        std::fs::write(
            &tesseract,
            "#!/bin/sh\ncase \" $* \" in *\" --list-langs \"*) printf 'List of available languages (1):\\neng\\n'; exit 0;; esac\nexit 1\n",
        )
        .unwrap();
        for bin in [&ffmpeg, &tesseract] {
            std::fs::set_permissions(bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        (
            crate::subs::ocr::OcrTools {
                ffmpeg_bin: ffmpeg.to_string_lossy().into_owned(),
                tesseract_bin: Some(tesseract.to_string_lossy().into_owned()),
                threads: 1,
                background: None,
            },
            log,
        )
    }

    #[tokio::test]
    async fn quick_ocr_enforces_size_cap_roots_symlinks_regular_files_and_overrides() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("media");
        let outside_dir = tmp.path().join("outside_dir");
        std::fs::create_dir_all(root.join("subdir")).unwrap();
        std::fs::create_dir_all(&outside_dir).unwrap();
        let sized = |name: &str, len: u64| {
            let p = root.join(name);
            std::fs::File::create(&p).unwrap().set_len(len).unwrap();
            p.to_string_lossy().into_owned()
        };
        let at_cap = sized("edge.mkv", QUICK_OCR_MAX_BYTES);
        let over_cap = sized("film.mkv", QUICK_OCR_MAX_BYTES + 1);
        let outside_path = tmp.path().join("outside.mkv");
        std::fs::write(&outside_path, b"small").unwrap();
        let outside = outside_path.to_string_lossy().into_owned();
        let dir = root.join("subdir").to_string_lossy().into_owned();
        let file_link_path = root.join("link.mkv");
        std::os::unix::fs::symlink(&at_cap, &file_link_path).unwrap();
        let file_link = file_link_path.to_string_lossy().into_owned();
        std::fs::write(outside_dir.join("escape.mkv"), b"small").unwrap();
        std::os::unix::fs::symlink(&outside_dir, root.join("escape_dir")).unwrap();
        let dir_escape = root
            .join("escape_dir/escape.mkv")
            .to_string_lossy()
            .into_owned();

        let (tools, log) = ocr_stub(&tmp, "exit 1");
        let tracks = [media_core::models::SubtitleTrack {
            index: 2,
            codec: Some("hdmv_pgs_subtitle".into()),
            language: Some("eng".into()),
            title: None,
            forced: false,
        }];
        let mut quick = PlayOcrPolicy::quick();
        quick.rules.max_load = f64::INFINITY;
        let mgr = manager_with_stub(&tmp, write_stub(tmp.path(), "run"))
            .with_media_roots(vec![root])
            .with_play_ocr_policy(Some(quick));
        for p in [&over_cap, &dir, &outside, &file_link, &dir_escape] {
            mgr.direct_viewer_asked(p);
            assert!(
                !mgr.spawn_image_subtitles(p, &tracks, Some(&tools)).await,
                "{p}"
            );
        }
        assert!(!log.exists(), "rejected files must never launch OCR");
        let disabled = mgr.clone().with_play_ocr(None);
        disabled.direct_viewer_asked(&at_cap);
        assert!(
            !disabled
                .spawn_image_subtitles(&at_cap, &tracks, Some(&tools))
                .await
        );

        mgr.direct_viewer_asked(&at_cap);
        assert!(
            mgr.spawn_image_subtitles(&at_cap, &tracks, Some(&tools))
                .await
        );
        wait_for(|| !mgr.image_subtitles_running(&at_cap)).await;
        assert!(log.exists(), "at-cap regular file should invoke ffmpeg OCR");
        assert!(
            mgr.cached_subtitles(&at_cap).await.is_none(),
            "transient extraction failure must not be cached"
        );
        assert!(
            !mgr.spawn_image_subtitles(&at_cap, &tracks, Some(&tools))
                .await,
            "transient failure must enter retry cooldown"
        );

        let full = mgr.with_play_ocr(Some(PlayOcr {
            bytes_per_sec: 50_000_000,
            quiet: Duration::ZERO,
            max_load: f64::INFINITY,
        }));
        full.direct_viewer_asked(&over_cap);
        assert!(
            full.spawn_image_subtitles(&over_cap, &tracks, Some(&tools))
                .await
        );
        wait_for(|| !full.image_subtitles_running(&over_cap)).await;
        assert!(
            full.cached_subtitles(&over_cap).await.is_none(),
            "transient failure in full mode must not be cached"
        );
    }

    #[tokio::test]
    async fn quick_ocr_skips_own_quiet_yields_to_other_or_load_and_times_out_cleanly() {
        let tmp = tempfile::tempdir().unwrap();
        let clip = tmp.path().join("clip.mkv");
        let other = tmp.path().join("other.mkv");
        std::fs::write(&clip, b"small").unwrap();
        std::fs::write(&other, b"small").unwrap();
        let (clip_s, other_s) = (
            clip.to_string_lossy().into_owned(),
            other.to_string_lossy().into_owned(),
        );
        let mut quick = PlayOcrPolicy::quick();
        quick.rules.max_load = f64::INFINITY;
        let mgr = manager_with_stub(&tmp, write_stub(tmp.path(), "run"));
        let sid1 = mgr.start(opts(&clip_s)).await.unwrap();
        assert_eq!(mgr.read_turn(&clip_s, &quick).await, ReadTurn::Go);
        assert_eq!(
            mgr.read_turn(&clip_s, &PlayOcrPolicy::full(quick.rules))
                .await,
            ReadTurn::Wait
        );
        let sid2 = mgr
            .start(StartOpts {
                media_id: 8,
                ..opts(&other_s)
            })
            .await
            .unwrap();
        assert_eq!(mgr.read_turn(&clip_s, &quick).await, ReadTurn::Wait);
        mgr.stop(&sid2).await;

        let (tools, log) = ocr_stub(&tmp, "exec sleep 30");
        let tracks = [media_core::models::SubtitleTrack {
            index: 2,
            codec: Some("hdmv_pgs_subtitle".into()),
            language: Some("eng".into()),
            title: None,
            forced: false,
        }];
        let mut loaded = PlayOcrPolicy::quick();
        loaded.rules.max_load = -1.0;
        loaded.timeout = Some(Duration::from_millis(150));
        let mgr_loaded = mgr.clone().with_play_ocr_policy(Some(loaded));
        assert!(
            mgr_loaded
                .spawn_image_subtitles(&clip_s, &tracks, Some(&tools))
                .await
        );
        mgr_loaded.direct_viewer_asked(&clip_s);
        assert!(
            mgr_loaded
                .spawn_image_subtitles(&clip_s, &tracks, Some(&tools))
                .await
        );
        wait_for(|| !mgr_loaded.image_subtitles_running(&clip_s)).await;
        assert!(
            !log.exists(),
            "high load must pause before spawning subprocesses"
        );
        assert!(
            mgr_loaded.cached_subtitles(&clip_s).await.is_none(),
            "timed-out quick OCR must not publish cache"
        );
        assert!(
            !mgr_loaded
                .spawn_image_subtitles(&clip_s, &tracks, Some(&tools))
                .await,
            "timed-out file must stay in retry cooldown"
        );
        for i in 0..=MAX_IMAGE_RETRY_ENTRIES + 4 {
            mgr_loaded.note_image_retry(&format!("/f/{i}.mkv"));
        }
        assert_eq!(
            mgr_loaded.image_retry.lock().unwrap().len(),
            MAX_IMAGE_RETRY_ENTRIES
        );
        mgr.stop(&sid1).await;
    }

    fn text_stream(index: i64) -> TextStream {
        TextStream {
            index,
            language: None,
            title: None,
            forced: false,
            sdh: false,
        }
    }

    /// The web player asks for the tracks again and again while a title plays.
    /// Each question must not read the whole film once more because a stream in
    /// it does not convert.
    #[tokio::test]
    async fn a_direct_play_extraction_that_fails_is_not_started_again() {
        let tmp = tempfile::tempdir().unwrap();
        let source = tmp.path().join("movie.mp4");
        std::fs::write(&source, b"source bytes").unwrap();
        let source = source.to_string_lossy().into_owned();
        let (stub, passes) = failing_subtitle_stub(&tmp);
        let mgr = manager_with_stub(&tmp, stub);

        assert!(mgr.spawn_quick_subtitles(&source, vec![text_stream(2)]));
        wait_for(|| !mgr.quick_subtitles_running(&source)).await;
        assert!(!mgr.spawn_quick_subtitles(&source, vec![text_stream(2)]));

        assert_eq!(std::fs::read_to_string(passes).unwrap().lines().count(), 1);
    }

    #[tokio::test]
    async fn a_play_reads_only_the_streams_not_cached_yet() {
        let tmp = tempfile::tempdir().unwrap();
        let source = tmp.path().join("movie.mkv");
        std::fs::write(&source, b"source bytes").unwrap();
        let (stub, passes) = failing_subtitle_stub(&tmp);
        let mgr = manager_with_stub(&tmp, stub);
        let cached = crate::subs::embedded::track_from_vtt(
            &text_stream(2),
            "WEBVTT\n\n00:00:01.000 --> 00:00:02.000\nHello\n".into(),
        );
        crate::subcache::merge_manifest(
            &mgr.subtitle_cache_root(),
            &source,
            crate::subs::Manifest {
                tracks: vec![cached],
                complete: false,
                rule: 0,
            },
            crate::subcache::source_identity(&source).await.unwrap(),
        )
        .await;

        let mut o = opts(&source.to_string_lossy());
        o.subtitle_tracks = vec![text_stream(2), text_stream(3)];
        let id = mgr.start(o).await.unwrap();

        wait_for(|| std::fs::read_to_string(&passes).is_ok_and(|s| s.ends_with('\n'))).await;
        let asked = std::fs::read_to_string(&passes).unwrap();
        assert!(asked.contains("0:3") && !asked.contains("0:2"), "{asked}");
        mgr.stop(&id).await;
    }

    /// A direct-play title's subtitles are read out of the file the viewer is
    /// streaming, so the pass may not take the disk: one that reads as fast as
    /// it can is stopped. The rate is judged by /proc, so only on Linux, and by
    /// what a process reads, as ffmpeg does; some `cat`s splice instead.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_direct_play_extraction_is_held_to_its_read_rate() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let source = tmp.path().join("movie.mp4");
        std::fs::write(&source, b"source bytes").unwrap();
        let pidfile = tmp.path().join("pid");
        let greedy = tmp.path().join("greedy.sh");
        let script = format!(
            "#!/bin/sh\necho $$ > '{}'\nexec sha256sum /dev/zero\n",
            pidfile.display()
        );
        std::fs::write(&greedy, script).unwrap();
        std::fs::set_permissions(&greedy, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mgr = manager_with_stub(&tmp, greedy);

        assert!(mgr.spawn_quick_subtitles(&source.to_string_lossy(), vec![text_stream(2)]));

        wait_for(|| {
            let pid = std::fs::read_to_string(&pidfile).unwrap_or_default();
            std::fs::read_to_string(format!("/proc/{}/stat", pid.trim()))
                .is_ok_and(|stat| stat.contains(") T "))
        })
        .await;
    }

    #[test]
    fn vaapi_hw_decodable_allowlist() {
        for c in ["hevc", "H265", "h264", "AVC", "avc1", " hevc "] {
            assert!(is_vaapi_hw_decodable(c), "{c} must be HW-decodable");
        }
        // AV1/VP9 decode surfaces are unusable by the downstream filters on this
        // iGPU; MPEG-4 part 2 / DivX has no Intel HW decode. All must use SW decode.
        for c in [
            "av1",
            "vp9",
            "mpeg4",
            "msmpeg4v3",
            "mpeg2video",
            "vc1",
            "mjpeg",
            "theora",
            "",
        ] {
            assert!(!is_vaapi_hw_decodable(c), "{c} must NOT be HW-decodable");
        }
    }

    #[tokio::test]
    async fn remux_does_not_charge_cpu_cap_on_cpu_encoder() {
        // No HW encoder → every session resolves to the CPU encoder. A
        // copy-remux must NOT charge the strict cpu cap, so two remuxes run
        // concurrently under max_cpu=1 (they only count against the roomy global
        // cap). Regression for the household "second title 503s" failure.
        let tmp = tempfile::tempdir().unwrap();
        let mgr = SessionManager::new(
            Limiter::new(Caps {
                max_total: 4,
                max_cpu: 1,
            }),
            write_stub(tmp.path(), "run").to_string_lossy().into_owned(),
            tmp.path().join("s"),
            HwEncoder::Cpu,
        );
        let _a = mgr.start(remux_opts_id("/lib/a.mkv", 7)).await.unwrap();
        let _b = mgr
            .start(remux_opts_id("/lib/b.mkv", 8))
            .await
            .expect("a second copy-remux must start despite cpu cap 1");
        assert_eq!(mgr.len().await, 2);
    }

    #[tokio::test]
    async fn video_reencode_charges_cpu_cap_on_cpu_encoder() {
        // A real libx264 VIDEO re-encode DOES load the CPU, so it charges the
        // cpu cap — a second concurrent encode under max_cpu=1 is refused even
        // though the global cap (4) has room.
        let tmp = tempfile::tempdir().unwrap();
        let mgr = SessionManager::new(
            Limiter::new(Caps {
                max_total: 4,
                max_cpu: 1,
            }),
            write_stub(tmp.path(), "run").to_string_lossy().into_owned(),
            tmp.path().join("s"),
            HwEncoder::Cpu,
        );
        let _a = mgr.start(encode_opts_id("/lib/a.mkv", 7)).await.unwrap();
        let err = mgr
            .start(encode_opts_id("/lib/b.mkv", 8))
            .await
            .unwrap_err();
        assert!(
            matches!(err, StartError::Busy(_)),
            "second CPU re-encode past the cpu cap must be Busy"
        );
    }

    /// Manager with a chosen encoder + caps {total 4, cpu 1} for the CPU-cap
    /// accounting matrix.
    fn cap_matrix_manager(
        tmp: &tempfile::TempDir,
        encoder: HwEncoder,
        vaapi_hw_decode: bool,
    ) -> SessionManager {
        SessionManager::new(
            Limiter::new(Caps {
                max_total: 4,
                max_cpu: 1,
            }),
            write_stub(tmp.path(), "run").to_string_lossy().into_owned(),
            tmp.path().join("s"),
            encoder,
        )
        .with_vaapi_hw_decode(vaapi_hw_decode)
    }

    #[test]
    fn full_hw_pipeline_requires_filter_usable_decode_surfaces() {
        let tmp = tempfile::tempdir().unwrap();
        let mgr = cap_matrix_manager(&tmp, HwEncoder::Vaapi, true);
        let plan = encode_opts_id("/lib/source.mkv", 7).plan;

        assert!(!mgr.uses_full_hw_pipeline(&plan, Some("av1"), None));
        assert!(!mgr.uses_full_hw_pipeline(&plan, Some("vp9"), None));
        assert!(!mgr.uses_full_hw_pipeline(&plan, Some("h264"), Some("High 10")));
        assert!(mgr.uses_full_hw_pipeline(&plan, Some("h264"), Some("High")));
        assert!(mgr.uses_full_hw_pipeline(&plan, Some("hevc"), Some("Main 10")));
    }

    #[tokio::test]
    async fn full_hw_vaapi_reencode_does_not_charge_cpu_cap() {
        // VAAPI with the full-HW pipeline confirmed + an iGPU-decodable source:
        // decode, VPP and encode all run on the GPU, so two concurrent
        // re-encodes must fit under max_cpu=1.
        let tmp = tempfile::tempdir().unwrap();
        let mgr = cap_matrix_manager(&tmp, HwEncoder::Vaapi, true);
        let _a = mgr.start(encode_opts_id("/lib/a.mkv", 7)).await.unwrap();
        let _b = mgr
            .start(encode_opts_id("/lib/b.mkv", 8))
            .await
            .expect("full-HW re-encodes must not charge the cpu cap");
        assert_eq!(mgr.limiter().active(), (2, 0));
    }

    fn dolby_vision_opts(input: &str, media_id: i64, source_codec: &str) -> StartOpts {
        let mut opts = encode_opts_id(input, media_id);
        opts.plan = TranscodePlan::Transcode {
            segment_format: crate::plan::SegmentFormat::MpegTs,
            video: VideoOp::EncodeDolbyVision {
                scale_to_height: Some(1080),
                source_height: Some(1608),
            },
            audio: AudioOp::Copy,
            subtitle: SubtitleOp::None,
            audio_index: 0,
            extra_audio: Vec::new(),
            alt_audio: Vec::new(),
            reason: "test".into(),
        };
        opts.source_codec = Some(source_codec.into());
        opts
    }

    #[tokio::test]
    async fn full_hw_dolby_vision_does_not_charge_cpu_cap() {
        // Two household members on 4K Dolby Vision titles at once: on the GPU
        // route neither touches the CPU, so both must start under max_cpu=1
        // (on the software route the second one got 503 transcoder_busy).
        let tmp = tempfile::tempdir().unwrap();
        let mgr = cap_matrix_manager(&tmp, HwEncoder::Vaapi, true);
        let _a = mgr
            .start(dolby_vision_opts("/lib/polar.mkv", 576, "hevc"))
            .await
            .unwrap();
        let _b = mgr
            .start(dolby_vision_opts("/lib/arcane.mkv", 649, "hevc"))
            .await
            .expect("full-HW Dolby Vision must not charge the cpu cap");
        assert_eq!(mgr.limiter().active(), (2, 0));
    }

    #[tokio::test]
    async fn software_dolby_vision_still_charges_cpu_cap() {
        // No full-HW probe: DV falls back to CPU decode + libx264, real CPU load.
        let tmp = tempfile::tempdir().unwrap();
        let mgr = cap_matrix_manager(&tmp, HwEncoder::Vaapi, false);
        let _a = mgr
            .start(dolby_vision_opts("/lib/polar.mkv", 576, "hevc"))
            .await
            .unwrap();
        let err = mgr
            .start(dolby_vision_opts("/lib/arcane.mkv", 649, "hevc"))
            .await
            .expect_err("software DV holds the only cpu slot");
        assert!(matches!(err, StartError::Busy(Busy { cpu_cap: true })));
    }

    #[tokio::test]
    async fn vaapi_encode_with_software_decode_charges_cpu_cap() {
        // Same VAAPI encoder, but the SOURCE codec (mpeg4) has no iGPU decode:
        // the session software-decodes (and would software-tonemap/scale), so
        // it must be charged as CPU work even though -c:v is h264_vaapi.
        let tmp = tempfile::tempdir().unwrap();
        let mgr = cap_matrix_manager(&tmp, HwEncoder::Vaapi, true);
        let sw_opts = |path: &str, id: i64| StartOpts {
            source_codec: Some("mpeg4".into()),
            source_profile: None,
            source_odd_size: false,
            source_hdr: false,
            ..encode_opts_id(path, id)
        };
        let _a = mgr.start(sw_opts("/lib/a.avi", 7)).await.unwrap();
        assert_eq!(mgr.limiter().active(), (1, 1), "sw-decode charges cpu");
        let err = mgr.start(sw_opts("/lib/b.avi", 8)).await.unwrap_err();
        assert!(
            matches!(err, StartError::Busy(Busy { cpu_cap: true })),
            "second software-decode re-encode must hit the cpu cap, got {err:?}"
        );
    }

    #[tokio::test]
    async fn vaapi_without_full_hw_probe_charges_cpu_cap() {
        // Full-HW probe failed (vaapi_hw_decode=false): every VAAPI re-encode
        // runs the software-decode path and must charge the CPU cap.
        let tmp = tempfile::tempdir().unwrap();
        let mgr = cap_matrix_manager(&tmp, HwEncoder::Vaapi, false);
        let _a = mgr.start(encode_opts_id("/lib/a.mkv", 7)).await.unwrap();
        assert_eq!(mgr.limiter().active(), (1, 1));
        let err = mgr
            .start(encode_opts_id("/lib/b.mkv", 8))
            .await
            .unwrap_err();
        assert!(matches!(err, StartError::Busy(Busy { cpu_cap: true })));
    }

    #[tokio::test]
    async fn non_vaapi_hw_encoder_reencode_charges_cpu_cap() {
        // VideoToolbox/NVENC/QSV all software-decode and CPU-filter in this
        // pipeline; only the final encode is offloaded. They charge the cap.
        let tmp = tempfile::tempdir().unwrap();
        let mgr = cap_matrix_manager(&tmp, HwEncoder::VideoToolbox, false);
        let _a = mgr.start(encode_opts_id("/lib/a.mkv", 7)).await.unwrap();
        let err = mgr
            .start(encode_opts_id("/lib/b.mkv", 8))
            .await
            .unwrap_err();
        assert!(matches!(err, StartError::Busy(Busy { cpu_cap: true })));
    }

    #[tokio::test]
    async fn remux_never_charges_cpu_cap_regardless_of_pipeline() {
        // A copy-remux does no encode work anywhere; it must stay off the CPU
        // cap on every encoder/pipeline combination.
        for (encoder, full_hw) in [
            (HwEncoder::Cpu, false),
            (HwEncoder::Vaapi, true),
            (HwEncoder::Vaapi, false),
            (HwEncoder::VideoToolbox, false),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let mgr = cap_matrix_manager(&tmp, encoder, full_hw);
            let _a = mgr.start(remux_opts_id("/lib/a.mkv", 7)).await.unwrap();
            let _b = mgr
                .start(remux_opts_id("/lib/b.mkv", 8))
                .await
                .unwrap_or_else(|e| panic!("remux must not charge cpu ({encoder:?}): {e:?}"));
            assert_eq!(mgr.limiter().active(), (2, 0), "{encoder:?}");
        }
    }

    #[tokio::test]
    async fn stop_is_idempotent_and_frees_slot() {
        let tmp = tempfile::tempdir().unwrap();
        let mgr = SessionManager::new(
            Limiter::new(Caps {
                max_total: 1,
                max_cpu: 1,
            }),
            write_stub(tmp.path(), "run").to_string_lossy().into_owned(),
            tmp.path().join("s"),
            HwEncoder::VideoToolbox,
        );
        let id = mgr.start(opts("/lib/a.mkv")).await.unwrap();
        mgr.stop(&id).await;
        mgr.stop(&id).await; // second stop is a no-op
        // The slot is free again: a new session can start.
        let id2 = mgr.start(opts("/lib/c.mkv")).await.unwrap();
        assert_eq!(mgr.len().await, 1);
        mgr.stop(&id2).await;
    }

    #[test]
    fn safe_segment_name_whitelist() {
        assert!(is_safe_segment_name("seg_00000.ts"));
        assert!(is_safe_segment_name("index.m3u8"));
        assert!(!is_safe_segment_name(""));
        assert!(!is_safe_segment_name("."));
        assert!(!is_safe_segment_name(".."));
        assert!(!is_safe_segment_name("../secret"));
        assert!(!is_safe_segment_name("a/b"));
        assert!(!is_safe_segment_name("a\\b"));
        assert!(!is_safe_segment_name("/etc/passwd"));
    }

    #[tokio::test]
    async fn asset_path_resolves_segment_and_blocks_traversal() {
        let tmp = tempfile::tempdir().unwrap();
        let mgr = manager_with_stub(&tmp, write_stub(tmp.path(), "run"));
        let id = mgr.start(opts("/lib/a.mkv")).await.unwrap();

        // A safe segment name resolves inside the session dir.
        let seg = mgr.asset_path(&id, "seg_00000.ts").await.unwrap();
        assert!(seg.ends_with("seg_00000.ts"));
        let dir = mgr.manifest_path(&id).await.unwrap();
        let dir = dir.parent().unwrap();
        assert!(
            seg.starts_with(dir),
            "segment must live under the session dir"
        );

        // Traversal attempts are rejected.
        assert!(mgr.asset_path(&id, "../../etc/passwd").await.is_none());
        assert!(mgr.asset_path(&id, "a/b.ts").await.is_none());
        // Unknown session → None even for a safe name.
        assert!(mgr.asset_path("tx:nope", "seg_00000.ts").await.is_none());

        mgr.stop(&id).await;
    }

    #[tokio::test]
    async fn manager_uses_resolved_encoder_for_ffmpeg_args() {
        // A manager built with a forced encoder must launch ffmpeg with THAT
        // encoder's -c:v, not whatever TRANSCODER_HW_ENCODER says. We assert on
        // the arg vector the manager would build for an encode plan.
        let tmp = tempfile::tempdir().unwrap();
        let mgr = SessionManager::new(
            Limiter::new(Caps {
                max_total: 4,
                max_cpu: 4,
            }),
            "ffmpeg".into(),
            tmp.path().join("s"),
            HwEncoder::Cpu,
        );
        assert_eq!(mgr.encoder(), HwEncoder::Cpu);
        let plan = TranscodePlan::Transcode {
            segment_format: crate::plan::SegmentFormat::MpegTs,
            video: VideoOp::EncodeH264 {
                scale_to_height: None,
                tone_map: false,
                burn_subtitle_index: None,
                source_height: None,
            },
            audio: AudioOp::Copy,
            subtitle: SubtitleOp::None,
            audio_index: 0,
            extra_audio: Vec::new(),
            alt_audio: Vec::new(),
            reason: "test".into(),
        };
        let args = crate::args::ffmpeg_args(&plan, "/in.mkv", "/tmp/s", 0, mgr.encoder());
        let j = args.join(" ");
        assert!(
            j.contains("-c:v libx264"),
            "resolved CPU encoder must drive ffmpeg: {j}"
        );

        // is_cpu cap keying reflects the resolved encoder.
        assert!(mgr.encoder().is_cpu());
    }

    #[tokio::test]
    async fn supervisor_tears_down_after_restart_cap_on_crashing_ffmpeg() {
        let tmp = tempfile::tempdir().unwrap();
        // A stub that always exits 1: the supervisor restarts up to the cap,
        // then reaps the session.
        let mgr = manager_with_stub(&tmp, write_stub(tmp.path(), "crash"));
        let _id = mgr.start(opts("/lib/a.mkv")).await.unwrap();
        // After MAX_RESTARTS quick backoffs (~100+200+400ms) the supervisor
        // removes the session. Poll generously.
        for _ in 0..2000 {
            if mgr.is_empty().await {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            mgr.is_empty().await,
            "crashing ffmpeg must be reaped after the restart cap"
        );
    }

    // ── Opt-in HEVC/AV1 re-encode (VideoOp::Encode, fMP4) ───────────────────

    fn hevc_plan(tone_map: bool) -> TranscodePlan {
        TranscodePlan::Transcode {
            segment_format: crate::plan::SegmentFormat::Fmp4,
            video: VideoOp::Encode {
                codec: crate::plan::VideoCodec::Hevc,
                scale_to_height: Some(1080),
                tone_map,
                burn_subtitle_index: None,
                source_height: Some(2160),
            },
            audio: AudioOp::EncodeAac { bitrate_kbps: 192 },
            subtitle: SubtitleOp::None,
            audio_index: 0,
            extra_audio: Vec::new(),
            alt_audio: Vec::new(),
            reason: "test".into(),
        }
    }

    fn hevc_opts_id(input: &str, media_id: i64) -> StartOpts {
        StartOpts {
            plan: hevc_plan(false),
            duration_secs: Some(600),
            ..encode_opts_id(input, media_id)
        }
    }

    #[test]
    fn reencode_policy_defaults_to_h264_only_and_is_settable() {
        let tmp = tempfile::tempdir().unwrap();
        let mut mgr = cap_matrix_manager(&tmp, HwEncoder::Vaapi, true);
        assert!(mgr.reencode_policy().codecs.is_empty());
        mgr.set_reencode_policy(crate::plan::ReencodePolicy {
            codecs: vec![crate::plan::VideoCodec::Hevc],
        });
        assert_eq!(
            mgr.reencode_policy().codecs,
            vec![crate::plan::VideoCodec::Hevc]
        );
        // Clones (the manager is shared by cloning) see the same policy.
        assert_eq!(mgr.clone().reencode_policy(), mgr.reencode_policy());
    }

    #[test]
    fn hevc_reencode_rides_the_full_hw_pipeline_like_h264() {
        let tmp = tempfile::tempdir().unwrap();
        let mgr = cap_matrix_manager(&tmp, HwEncoder::Vaapi, true);
        for (plan, label) in [(hevc_plan(false), "plain"), (hevc_plan(true), "tone-map")] {
            assert!(
                mgr.uses_full_hw_pipeline(&plan, Some("hevc"), Some("Main 10")),
                "{label}"
            );
            assert!(
                mgr.uses_full_hw_pipeline(&plan, Some("h264"), Some("High")),
                "{label}"
            );
            assert!(
                !mgr.uses_full_hw_pipeline(&plan, Some("h264"), Some("High 10")),
                "{label}: no fixed-function 10-bit AVC decode"
            );
            assert!(
                !mgr.uses_full_hw_pipeline(&plan, Some("mpeg4"), None),
                "{label}: undecodable source"
            );
        }
        // AV1/VP9 SOURCE: never full-HW, exactly as for an H.264 re-encode.
        assert!(!mgr.uses_full_hw_pipeline(&hevc_plan(false), Some("av1"), None));
        assert!(!mgr.uses_full_hw_pipeline(&hevc_plan(true), Some("vp9"), None));
        // The answer is the H.264 plan's answer for every source.
        let h264_plan = encode_opts_id("/lib/source.mkv", 7).plan;
        for (codec, profile) in [
            (Some("hevc"), Some("Main 10")),
            (Some("h264"), Some("High")),
            (Some("h264"), Some("High 10")),
            (Some("av1"), None),
            (Some("mpeg4"), None),
            (None, None),
        ] {
            assert_eq!(
                mgr.uses_full_hw_pipeline(&hevc_plan(false), codec, profile),
                mgr.uses_full_hw_pipeline(&h264_plan, codec, profile),
                "{codec:?} {profile:?}"
            );
        }
        // Probe failed or another family: never.
        let off = cap_matrix_manager(&tmp, HwEncoder::Vaapi, false);
        assert!(!off.uses_full_hw_pipeline(&hevc_plan(false), Some("hevc"), None));
        let cpu = cap_matrix_manager(&tmp, HwEncoder::Cpu, true);
        assert!(!cpu.uses_full_hw_pipeline(&hevc_plan(false), Some("hevc"), None));
    }

    #[tokio::test]
    async fn hevc_reencode_charges_the_cpu_cap_like_any_reencode() {
        // CPU family (libx265): real CPU work, one slot.
        let tmp = tempfile::tempdir().unwrap();
        let mgr = cap_matrix_manager(&tmp, HwEncoder::Cpu, false);
        let _a = mgr.start(hevc_opts_id("/lib/a.mkv", 7)).await.unwrap();
        assert_eq!(mgr.limiter().active(), (1, 1));
        let err = mgr
            .start(hevc_opts_id("/lib/b.mkv", 8))
            .await
            .expect_err("an HEVC re-encode holds the only cpu slot");
        assert!(matches!(err, StartError::Busy(Busy { cpu_cap: true })));

        // Full-HW VAAPI (hevc_vaapi): no CPU charge, both fit under max_cpu=1.
        let tmp = tempfile::tempdir().unwrap();
        let mgr = cap_matrix_manager(&tmp, HwEncoder::Vaapi, true);
        let _a = mgr.start(hevc_opts_id("/lib/a.mkv", 7)).await.unwrap();
        let _b = mgr.start(hevc_opts_id("/lib/b.mkv", 8)).await.unwrap();
        assert_eq!(mgr.limiter().active(), (2, 0));
    }

    #[tokio::test]
    async fn hevc_session_spawns_fmp4_argv_and_seeks_on_the_grid() {
        let tmp = tempfile::tempdir().unwrap();
        // manager_with_stub resolves the VideoToolbox family.
        let mgr = manager_with_stub(&tmp, write_stub(tmp.path(), "run"));
        let id = mgr.start(hevc_opts_id("/lib/a.mkv", 7)).await.unwrap();
        let dir = mgr
            .manifest_path(&id)
            .await
            .unwrap()
            .parent()
            .unwrap()
            .to_path_buf();
        let args = wait_for_args(&dir.join("args.txt"), |a| a.iter().any(|s| s == "-c:v"))
            .await
            .join("\n");
        assert!(args.contains("-c:v\nhevc_videotoolbox\n"), "{args}");
        assert!(args.contains("-tag:v\nhvc1\n"), "{args}");
        assert!(
            args.contains("-hls_segment_type\nfmp4\n-hls_fmp4_init_filename\ninit.mp4\n"),
            "{args}"
        );
        assert!(args.contains("/seg_%05d.m4s\n"), "{args}");
        assert!(!args.contains("-start_number"), "fresh session: {args}");

        // A seek re-spawns on the synthesized manifest's 2 s grid, still fMP4.
        std::fs::remove_file(dir.join("args.txt")).unwrap();
        assert!(mgr.seek(&id, 125).await);
        let args = wait_for_args(&dir.join("args.txt"), |a| {
            a.iter().any(|s| s == "-start_number")
        })
        .await;
        let after = |flag: &str| args[args.iter().position(|s| s == flag).unwrap() + 1].clone();
        assert_eq!(after("-ss"), "124", "{args:?}");
        assert_eq!(after("-start_number"), "62", "{args:?}");
        assert_eq!(after("-c:v"), "hevc_videotoolbox", "{args:?}");
        assert_eq!(after("-hls_segment_type"), "fmp4", "{args:?}");
        assert_eq!(after("-hls_fmp4_init_filename"), "init.mp4", "{args:?}");
        mgr.stop(&id).await;
    }

    #[tokio::test]
    async fn hevc_reencode_gets_a_uniform_fmp4_vod_manifest() {
        let tmp = tempfile::tempdir().unwrap();
        let mgr = manager_with_stub(&tmp, write_stub(tmp.path(), "run"));
        let id = mgr
            .start(StartOpts {
                duration_secs: Some(601),
                ..hevc_opts_id("/lib/a.mkv", 7)
            })
            .await
            .unwrap();
        let m = mgr
            .vod_manifest(&id)
            .await
            .expect("an HEVC re-encode forces keyframes, so it synthesizes");
        assert!(
            m.starts_with(
                "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:0\n\
                 #EXT-X-PLAYLIST-TYPE:VOD\n#EXT-X-MAP:URI=\"init.mp4\"\n\
                 #EXTINF:2.000000,\nseg_00000.m4s\n"
            ),
            "{m}"
        );
        // ceil(601 / 2) uniform segments, the last one carrying the remainder.
        assert_eq!(m.matches("#EXTINF:").count(), 301);
        assert!(
            m.ends_with("#EXTINF:1.000000,\nseg_00300.m4s\n#EXT-X-ENDLIST\n"),
            "{m}"
        );
        assert!(!m.contains(".ts"), "{m}");
        mgr.stop(&id).await;
    }

    #[tokio::test]
    async fn hevc_crash_respawn_appends_to_the_fmp4_timeline() {
        let tmp = tempfile::tempdir().unwrap();
        let mgr = manager_with_stub(&tmp, write_stub(tmp.path(), "run"));
        let id = mgr.start(hevc_opts_id("/lib/a.mkv", 7)).await.unwrap();
        let dir = mgr
            .manifest_path(&id)
            .await
            .unwrap()
            .parent()
            .unwrap()
            .to_path_buf();
        wait_for(|| dir.join("args.txt").exists()).await;
        std::fs::remove_file(dir.join("args.txt")).unwrap();
        let mut listed = String::from("#EXTM3U\n#EXT-X-MAP:URI=\"init.mp4\"\n");
        std::fs::write(dir.join("init.mp4"), b"init").unwrap();
        for i in 10..16u64 {
            std::fs::write(dir.join(format!("seg_{i:05}.m4s")), b"seg").unwrap();
            if i < 15 {
                listed.push_str(&format!("#EXTINF:2.0,\nseg_{i:05}.m4s\n"));
            }
        }
        std::fs::write(dir.join("index.m3u8"), listed).unwrap();

        let Respawn::Ok(mut child) = mgr.respawn(&id, RespawnMode::Crash).await else {
            panic!("crash respawn failed")
        };
        for i in 10..15 {
            assert!(
                dir.join(format!("seg_{i:05}.m4s")).exists(),
                "finished fMP4 segment {i} must survive"
            );
        }
        assert!(
            !dir.join("seg_00015.m4s").exists(),
            "the half-written segment is re-encoded"
        );
        assert!(
            dir.join("init.mp4").exists(),
            "the init segment the surviving segments need stays"
        );
        let args = wait_for_args(&dir.join("args.txt"), |a| {
            a.iter().any(|s| s == "-start_number")
        })
        .await
        .join("\n");
        assert!(args.contains("-start_number\n10\n"), "{args}");
        assert!(args.contains("append_list"), "{args}");
        assert!(args.contains("-hls_segment_type\nfmp4\n"), "{args}");
        assert!(args.contains("-c:v\nhevc_videotoolbox\n"), "{args}");
        // The next segment (15) is 15 segments past this session's first
        // (0, spawned at 0 s): the new child resumes at 30 s.
        assert!(args.contains("-ss\n30\n"), "{args}");
        assert_eq!(mgr.sessions.lock().await[&id].crash_junctions, vec![15]);
        // The synthesized native manifest marks the seam before segment 15.
        let m = mgr.vod_manifest(&id).await.unwrap();
        assert!(
            m.contains("seg_00014.m4s\n#EXT-X-DISCONTINUITY\n#EXTINF:2.000000,\nseg_00015.m4s\n"),
            "{m}"
        );
        kill_child(&mut child, &id).await;
        mgr.stop(&id).await;
    }

    #[tokio::test]
    async fn masters_declare_codecs_for_hevc_and_stay_silent_for_h264() {
        let tmp = tempfile::tempdir().unwrap();
        let mgr = manager_with_stub(&tmp, write_stub(tmp.path(), "run"));
        let tracks = vec![
            audio_track(Some("eng"), None),
            audio_track(Some("spa"), None),
        ];
        let with_alt = |mut plan: TranscodePlan| {
            if let TranscodePlan::Transcode { alt_audio, .. } = &mut plan {
                alt_audio.push((1, AudioOp::EncodeAac { bitrate_kbps: 192 }));
            }
            plan
        };

        let hevc = mgr
            .start(StartOpts {
                plan: with_alt(hevc_plan(false)),
                audio_tracks: tracks.clone(),
                source_avg_kbps: Some(5_000),
                ..hevc_opts_id("/lib/hevc.mkv", 7)
            })
            .await
            .unwrap();
        // Scaled to 1080p: level 4.1, plus the AAC every audio slot delivers.
        let codecs = "CODECS=\"hvc1.1.6.L123.90,mp4a.40.2\"";
        let trick = mgr.trickplay_master(&hevc).await.unwrap();
        assert!(
            trick.contains(&format!(
                "#EXT-X-STREAM-INF:BANDWIDTH=5000000,{codecs}\nmedia.m3u8\n"
            )),
            "{trick}"
        );
        assert!(
            trick.contains("#EXT-X-I-FRAME-STREAM-INF:BANDWIDTH=120000,URI=\"iframe.m3u8\"\n"),
            "the I-frame rendition line is untouched: {trick}"
        );
        let web = mgr.web_master(&hevc).await.unwrap();
        assert!(
            web.ends_with(&format!(
                "#EXT-X-STREAM-INF:BANDWIDTH=5000000,AUDIO=\"aud\",{codecs}\nindex.m3u8\n"
            )),
            "{web}"
        );

        let h264 = mgr
            .start(StartOpts {
                plan: with_alt(encode_opts_id("/lib/h264.mkv", 8).plan),
                audio_tracks: tracks,
                source_avg_kbps: Some(5_000),
                duration_secs: Some(600),
                ..encode_opts_id("/lib/h264.mkv", 8)
            })
            .await
            .unwrap();
        for master in [
            mgr.trickplay_master(&h264).await.unwrap(),
            mgr.web_master(&h264).await.unwrap(),
        ] {
            assert!(!master.contains("CODECS"), "H.264 master changed: {master}");
        }
        assert_eq!(
            mgr.web_master(&h264).await.unwrap(),
            crate::trickplay::audio_master(5_000_000, &{
                let guard = mgr.sessions.lock().await;
                guard[&h264].web_audio_renditions()
            })
        );
        mgr.stop(&hevc).await;
        mgr.stop(&h264).await;
    }
}

#[cfg(test)]
mod rendition_name_props {
    use super::*;
    use proptest::prelude::*;
    use std::collections::HashSet;

    proptest! {
        /// Fix 1c00194: an English main track and an English commentary both
        /// went out as NAME="eng" in one group (RFC 8216 4.3.4.1.1 violation)
        /// and AVPlayer hid the commentary. Every NAME in a group differs after
        /// the pass; a rendition keeps its name unless an earlier one already
        /// holds it, and a renamed one still starts with its own name.
        #[test]
        fn every_rendition_in_a_group_gets_a_distinct_name(
            names in prop::collection::vec(
                prop::sample::select(vec![
                    "eng", "spa", "Commentary", "Audio 2", "eng (2)", "eng (3)", "eng (2) (2)",
                ]),
                0..9,
            ),
        ) {
            let mut group: Vec<AudioRendition> = names
                .iter()
                .enumerate()
                .map(|(i, n)| AudioRendition {
                    name: n.to_string(),
                    language: None,
                    is_default: i == 0,
                    uri: (i > 0).then(|| format!("audio_{i}.m3u8")),
                })
                .collect();
            dedupe_rendition_names(&mut group);
            let mut earlier: HashSet<String> = HashSet::new();
            for (r, original) in group.iter().zip(&names) {
                if earlier.contains(*original) {
                    prop_assert!(r.name != *original && r.name.starts_with(original), "{:?}", group);
                } else {
                    prop_assert_eq!(r.name.as_str(), *original, "{:?}", group);
                }
                prop_assert!(earlier.insert(r.name.clone()), "NAME {:?} repeats: {:?}", r.name, group);
            }
        }
    }
}
