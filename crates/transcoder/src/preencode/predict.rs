//! Which titles to pre-encode overnight, under a disk budget.
//!
//! Pure logic, no IO and no clock: [`predict`] is a function of its input, so
//! the replay grader ([`super::replay`]) can run it night after night over an
//! exported history and get the same answer every time.
//!
//! Each signal estimates, per member and file, the probability of a play in the
//! next [`PredictConfig::horizon_days`]. A file that direct-plays for the
//! member's client profile is dropped there and then: it is never pre-encoded.
//! What is left is ranked by expected seconds of waiting saved per GB of store.

use std::collections::{BTreeMap, BTreeSet};

use media_core::capability::ClientCaps;
use media_core::models::{AudioTrack, MediaFileRow};
use serde::{Deserialize, Serialize};

use super::types::CapsProfile;
use crate::plan::{
    TranscodePlan, VideoOp, may_copy_dolby_vision, plan_transcode, plan_transcode_forced,
};

/// Unix seconds, UTC.
pub type Ts = i64;
pub type FileId = i64;

const DAY: f64 = 86_400.0;
const GB: f64 = 1_000_000_000.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TitleClass {
    Movie,
    Episode,
}

impl TitleClass {
    pub fn label(self) -> &'static str {
        match self {
            TitleClass::Movie => "movie",
            TitleClass::Episode => "episode",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioFacts {
    #[serde(default)]
    pub codec: Option<String>,
    #[serde(default)]
    pub channels: Option<i64>,
    #[serde(default)]
    pub language: Option<String>,
}

/// What is known about one library file: enough to order it within its show
/// and to run [`plan_transcode`] against a caps profile. No title, no path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileFacts {
    pub file_id: FileId,
    pub kind: TitleClass,
    #[serde(default)]
    pub show_id: Option<i64>,
    #[serde(default)]
    pub season: Option<i64>,
    #[serde(default)]
    pub episode: Option<i64>,
    pub added_at: Ts,
    #[serde(default)]
    pub container: Option<String>,
    #[serde(default)]
    pub video_codec: Option<String>,
    #[serde(default)]
    pub video_codec_tag: Option<String>,
    #[serde(default)]
    pub video_profile: Option<String>,
    #[serde(default)]
    pub video_height: Option<i64>,
    #[serde(default)]
    pub hdr_format: Option<String>,
    #[serde(default)]
    pub duration_secs: Option<i64>,
    pub size_bytes: i64,
    #[serde(default)]
    pub audio: Vec<AudioFacts>,
}

impl FileFacts {
    fn media_row(&self) -> MediaFileRow {
        let tracks: Vec<AudioTrack> = self
            .audio
            .iter()
            .enumerate()
            .map(|(i, a)| AudioTrack {
                index: i as i64,
                codec: a.codec.clone(),
                channels: a.channels,
                language: a.language.clone(),
                title: None,
            })
            .collect();
        MediaFileRow {
            id: self.file_id,
            path: String::new(),
            size_bytes: self.size_bytes,
            mtime: String::new(),
            container: self.container.clone(),
            duration_secs: self.duration_secs,
            video_codec: self.video_codec.clone(),
            video_height: self.video_height,
            video_profile: self.video_profile.clone(),
            video_codec_tag: self.video_codec_tag.clone(),
            hdr_format: self.hdr_format.clone(),
            audio_tracks_json: serde_json::to_string(&tracks).unwrap_or_else(|_| "[]".into()),
            subtitle_tracks_json: "[]".into(),
            scanned_at: String::new(),
        }
    }

    fn duration(&self) -> f64 {
        self.duration_secs.unwrap_or(0).max(0) as f64
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlaySource {
    /// `media_watch_state`: the latest state of one (member, title), not a log.
    EmeraldState,
    /// Plex `metadata_item_views`: one row per finished viewing.
    PlexView,
    /// The pre-encode store's own `(file_id, profile, timestamp)` session log.
    TranscodeLog,
    Synthetic,
}

/// One play, as far as the data records it. `start` is derived (the databases
/// keep only the time of the last report), see `history::play_span`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlayEvent {
    pub member: String,
    pub file_id: FileId,
    pub start: Ts,
    pub end: Ts,
    pub position_secs: i64,
    pub completed: bool,
    /// The caps profile the play used, when something recorded it.
    pub profile: Option<String>,
    pub source: PlaySource,
}

// ── Client profiles and the need for a transcode ─────────────────────────

// The named profiles are stand-ins for the offline replay, where no real
// client profile was recorded. They follow what the clients send (the web's
// `buildProbedCaps()` in `src/lib/api/media.ts`; the Apple apps'
// `PlaybackCaps.appleNative`), but a browser's probe depends on the machine it
// runs on, so they are approximations and are NEVER written to a queue: only a
// profile recorded in `plays.jsonl` is.

/// A browser with hls.js and no hardware HEVC (what Chrome and Firefox probe
/// to on most machines): H.264, stereo AAC, alternate audio.
pub const PROFILE_WEB_H264: &str = "web_h264";
/// A browser whose probe proved HEVC decode (fMP4 HEVC over hls.js).
pub const PROFILE_WEB_HEVC: &str = "web_hevc";
/// The Apple apps' `PlaybackCaps.appleNative`.
pub const PROFILE_APPLE_NATIVE: &str = "apple_native";
pub const PROFILES: [&str; 3] = [PROFILE_WEB_H264, PROFILE_WEB_HEVC, PROFILE_APPLE_NATIVE];

fn strs(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| (*s).to_string()).collect()
}

/// The stand-in a named profile stands for, or `None` for an unknown name.
pub fn profile_caps(name: &str) -> Option<CapsProfile> {
    let caps = match name {
        PROFILE_WEB_H264 => ClientCaps {
            containers: strs(&["mp4"]),
            video_codecs: strs(&["h264"]),
            max_height: Some(2160),
            alt_audio: true,
            ..ClientCaps::default()
        },
        PROFILE_WEB_HEVC => ClientCaps {
            containers: strs(&["mp4"]),
            video_codecs: strs(&["h264", "hevc"]),
            max_height: Some(2160),
            hls_fmp4_hevc: true,
            alt_audio: true,
            ..ClientCaps::default()
        },
        PROFILE_APPLE_NATIVE => ClientCaps {
            containers: strs(&["mp4"]),
            video_codecs: strs(&["h264", "hevc"]),
            max_height: Some(2160),
            hdr: true,
            audio_codecs: strs(&["aac", "ac3", "eac3"]),
            aac_max_channels: 6,
            hls_fmp4_hevc: true,
            native_hls: true,
            ..ClientCaps::default()
        },
        _ => return None,
    };
    Some(CapsProfile::from_request(&caps, false))
}

/// The client profiles a prediction may name: the ones really recorded in the
/// play log, by [`CapsProfile::key`], and behind them the named stand-ins.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProfileBook {
    real: BTreeMap<String, CapsProfile>,
}

impl ProfileBook {
    /// Record a profile a client really sent; returns its key.
    pub fn insert(&mut self, profile: &CapsProfile) -> String {
        let canonical = profile.canonical();
        let key = canonical.key();
        self.real.insert(key.clone(), canonical);
        key
    }

    /// The profile `name` stands for: a recorded one, else a named stand-in.
    pub fn get(&self, name: &str) -> Option<CapsProfile> {
        self.real.get(name).cloned().or_else(|| profile_caps(name))
    }

    /// True when `name` is a profile a client really sent.
    pub fn is_real(&self, name: &str) -> bool {
        self.real.contains_key(name)
    }

    pub fn has_real(&self) -> bool {
        !self.real.is_empty()
    }

    /// Keys of the recorded profiles, in order.
    pub fn real_keys(&self) -> Vec<String> {
        self.real.keys().cloned().collect()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Need {
    /// Sent as-is. Never pre-encoded, never counted by the grader.
    DirectPlay,
    /// Video copied into HLS segments; only the container or audio changes.
    Remux,
    /// Video re-encoded: the slow cold start pre-encoding exists to remove.
    Reencode,
}

impl Need {
    pub fn label(self) -> &'static str {
        match self {
            Need::DirectPlay => "direct_play",
            Need::Remux => "remux",
            Need::Reencode => "reencode",
        }
    }
}

/// What the transcoder would produce for a file and profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EncodeShape {
    pub need: Need,
    /// Output height of a re-encode (scale target, else the source height).
    pub out_height: Option<i64>,
}

/// Runs the transcoder's own planner, so "would this play transcode" means
/// here exactly what it means at Play.
pub fn encode_shape(file: &FileFacts, profile: &CapsProfile) -> EncodeShape {
    let (row, caps) = (file.media_row(), profile.to_caps());
    let plan = if profile.force_transcode {
        plan_transcode_forced(&row, &caps)
    } else {
        plan_transcode(&row, &caps)
    };
    // The grant sends a profile 8 title untouched to an HDR client, once the
    // file's own record confirms it; a forced session re-encodes it.
    let copied_dv = !profile.force_transcode && may_copy_dolby_vision(&row, &caps);
    match plan {
        TranscodePlan::Transcode {
            video: VideoOp::EncodeDolbyVision { .. },
            ..
        } if copied_dv => EncodeShape {
            need: Need::Remux,
            out_height: file.video_height,
        },
        TranscodePlan::DirectPlay { .. } => EncodeShape {
            need: Need::DirectPlay,
            out_height: None,
        },
        TranscodePlan::Transcode { video, .. } => match video {
            VideoOp::Copy | VideoOp::CopyDolbyVision { .. } => EncodeShape {
                need: Need::Remux,
                out_height: file.video_height,
            },
            VideoOp::EncodeH264 {
                scale_to_height,
                source_height,
                ..
            }
            | VideoOp::Encode {
                scale_to_height,
                source_height,
                ..
            }
            | VideoOp::EncodeDolbyVision {
                scale_to_height,
                source_height,
            } => EncodeShape {
                need: Need::Reencode,
                out_height: scale_to_height.or(source_height),
            },
        },
    }
}

/// Default size estimate: duration x the H.264 ladder rate for the output
/// height (the arms of `args::h264_bitrate_kbps`, capped at 90% of the source
/// average) plus 192 kbps of audio. A remux is the size of its source.
pub fn ladder_size_bytes(file: &FileFacts, shape: &EncodeShape) -> u64 {
    let duration = file.duration();
    let size = file.size_bytes.max(0) as u64;
    match shape.need {
        Need::DirectPlay => 0,
        Need::Remux => size,
        Need::Reencode => {
            let ladder: f64 = match shape.out_height.unwrap_or(1080) {
                h if h <= 480 => 2_000.0,
                h if h <= 720 => 4_000.0,
                h if h <= 1080 => 10_000.0,
                _ => 14_000.0,
            };
            let video_kbps = if duration > 0.0 && size > 0 {
                let source_kbps = size as f64 * 8.0 / duration / 1000.0;
                ladder.min((source_kbps * 0.9).max(1_000.0))
            } else {
                ladder
            };
            ((video_kbps + 192.0) * 1000.0 / 8.0 * duration) as u64
        }
    }
}

// ── Configuration ────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Signal {
    /// The next unwatched episodes of a series the member is working through.
    NextEpisode,
    /// A title left part-way.
    Resume,
    /// A newly added episode of a series the member is caught up on.
    NewEpisode,
    /// A newly added movie.
    NewMovie,
    /// A title the member has played more than once.
    Rewatch,
    /// Weekday habit: scales the member's other signals, adds none of its own.
    Habit,
    /// Scores supplied from outside (a recommender), when there are any.
    External,
}

impl Signal {
    pub const ALL: [Signal; 7] = [
        Signal::NextEpisode,
        Signal::Resume,
        Signal::NewEpisode,
        Signal::NewMovie,
        Signal::Rewatch,
        Signal::Habit,
        Signal::External,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Signal::NextEpisode => "next_episode",
            Signal::Resume => "resume",
            Signal::NewEpisode => "new_episode",
            Signal::NewMovie => "new_movie",
            Signal::Rewatch => "rewatch",
            Signal::Habit => "habit",
            Signal::External => "external",
        }
    }
}

/// Every tunable. Defaults are starting points, not measurements; `tune`
/// overwrites the ones it searches.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PredictConfig {
    /// N: a candidate's probability is of a play within this many days.
    pub horizon_days: f64,
    pub disabled: BTreeSet<Signal>,
    /// How many episodes past the last one played to consider.
    pub next_ep_max_ahead: usize,
    /// Floor probability for the very next episode, before decay.
    pub next_ep_base: f64,
    /// Decay constant (days since the series was last played).
    pub next_ep_follow_days: f64,
    /// Window over which the member's pace on a series is measured.
    pub pace_window_days: f64,
    pub resume_base: f64,
    pub resume_tau_days: f64,
    pub new_ep_base: f64,
    pub new_ep_tau_days: f64,
    /// Probability of one new movie for a member who plays one movie a week.
    pub new_movie_base: f64,
    pub new_movie_tau_days: f64,
    /// Per extra past play of the same title.
    pub rewatch_base: f64,
    pub rewatch_tau_days: f64,
    /// 0 ignores the weekday habit, 1 applies it in full.
    pub habit_strength: f64,
    pub external_weight: f64,
    /// Seconds a member waits for a cold video re-encode to start.
    pub wait_secs_reencode: f64,
    /// Seconds a member waits for a cold copy-remux to start.
    pub wait_secs_remux: f64,
    /// False keeps copy-remux plays out of the store (they still count as
    /// transcoding plays in the grader).
    pub include_remux: bool,
    /// Share of its duration a remux costs the nightly encode window.
    pub remux_cost_fraction: f64,
    /// Below this a candidate is dropped and a stored entry is let go.
    pub min_probability: f64,
    /// A stored entry this old goes unless it is still a strong prediction.
    pub max_age_days: f64,
    /// What "still a strong prediction" means for `max_age_days`.
    pub keep_strong_probability: f64,
    /// Priority multiplier for entries already in the store, so the store
    /// does not swap near-equal titles back and forth.
    pub retention_bonus: f64,
    /// Local time = UTC + this; only the weekday habit reads it.
    pub tz_offset_secs: i64,
}

impl Default for PredictConfig {
    fn default() -> Self {
        PredictConfig {
            horizon_days: 3.0,
            disabled: BTreeSet::new(),
            next_ep_max_ahead: 4,
            next_ep_base: 0.5,
            next_ep_follow_days: 21.0,
            pace_window_days: 10.0,
            resume_base: 0.5,
            resume_tau_days: 5.0,
            new_ep_base: 0.6,
            new_ep_tau_days: 4.0,
            new_movie_base: 0.08,
            new_movie_tau_days: 10.0,
            rewatch_base: 0.05,
            rewatch_tau_days: 60.0,
            habit_strength: 1.0,
            external_weight: 0.3,
            wait_secs_reencode: 12.0,
            wait_secs_remux: 2.0,
            include_remux: true,
            remux_cost_fraction: 0.02,
            min_probability: 0.02,
            max_age_days: 14.0,
            keep_strong_probability: 0.3,
            retention_bonus: 1.25,
            tz_offset_secs: 0,
        }
    }
}

impl PredictConfig {
    fn on(&self, s: Signal) -> bool {
        !self.disabled.contains(&s)
    }

    pub fn wait_saved(&self, need: Need) -> f64 {
        match need {
            Need::DirectPlay => 0.0,
            Need::Remux => self.wait_secs_remux,
            Need::Reencode => self.wait_secs_reencode,
        }
    }

    /// Seconds of the nightly window's video capacity an encode consumes.
    pub fn capacity_cost(&self, file: &FileFacts, need: Need) -> f64 {
        match need {
            Need::DirectPlay => 0.0,
            Need::Remux => file.duration() * self.remux_cost_fraction,
            Need::Reencode => file.duration(),
        }
    }
}

// ── Input and output ─────────────────────────────────────────────────────

/// An entry already in the pre-encode store.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoreEntry {
    pub file_id: FileId,
    pub profile: String,
    pub bytes: u64,
    pub created_at: Ts,
}

/// A score from outside the watch history, in `0..=1`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExternalScore {
    pub member: String,
    pub file_id: FileId,
    pub score: f64,
}

pub struct PredictInput<'a> {
    /// T. Nothing in `history` or `files` may be at or after it.
    pub now: Ts,
    pub files: &'a [FileFacts],
    /// Ordered by `start`.
    pub history: &'a [PlayEvent],
    /// Member to profile name; members not listed get `default_profile`.
    pub member_profiles: &'a BTreeMap<String, String>,
    pub default_profile: &'a str,
    /// What the profile names stand for.
    pub profiles: &'a ProfileBook,
    pub store: &'a [StoreEntry],
    pub external: &'a [ExternalScore],
    pub budget_bytes: u64,
    /// Seconds of video the window can encode: window length x speed factor.
    pub capacity_video_secs: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Reason {
    pub signal: Signal,
    pub member: String,
    pub p: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Candidate {
    pub file_id: FileId,
    pub profile: String,
    pub need: Need,
    /// Probability of at least one transcoding play within the horizon.
    pub p: f64,
    pub est_bytes: u64,
    /// Seconds of the window's video capacity this encode costs.
    pub capacity_secs: f64,
    /// p x seconds of waiting saved, per GB. Retention bonus not included.
    pub priority: f64,
    pub reasons: Vec<Reason>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EvictReason {
    /// The file left the library, or its profile is unknown.
    Gone,
    /// Probability fell under the floor: watched, or interest decayed.
    Cold,
    /// Older than `max_age_days` and no longer a strong prediction.
    AgedOut,
    /// Room was needed for a higher-priority job.
    Displaced,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Eviction {
    pub file_id: FileId,
    pub profile: String,
    pub reason: EvictReason,
    pub priority: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Kept {
    pub file_id: FileId,
    pub profile: String,
    pub bytes: u64,
    pub priority: f64,
}

/// The night's decision. `jobs` are in encode order; `keep` is highest
/// priority first, so its reverse is the store's eviction order; `evict` is
/// what goes now, least valuable first.
#[derive(Debug, Clone, PartialEq, Default, Serialize)]
pub struct Plan {
    pub jobs: Vec<Candidate>,
    pub keep: Vec<Kept>,
    pub evict: Vec<Eviction>,
    /// Every candidate over the probability floor, ranked, selected or not.
    pub ranked: Vec<Candidate>,
}

// ── Signals ──────────────────────────────────────────────────────────────

/// One signal's estimate for one member and file.
#[derive(Debug, Clone, PartialEq)]
pub struct SignalHit {
    pub member: String,
    pub file_id: FileId,
    pub signal: Signal,
    pub p: f64,
}

struct MemberHistory<'a> {
    plays: Vec<&'a PlayEvent>,
    by_file: BTreeMap<FileId, Vec<&'a PlayEvent>>,
}

impl MemberHistory<'_> {
    fn completed(&self, file_id: FileId) -> bool {
        self.by_file
            .get(&file_id)
            .is_some_and(|v| v.iter().any(|e| e.completed))
    }

    fn played(&self, file_id: FileId) -> bool {
        self.by_file.contains_key(&file_id)
    }
}

struct Library<'a> {
    by_id: BTreeMap<FileId, &'a FileFacts>,
    /// Episodes of each show in play order.
    shows: BTreeMap<i64, Vec<&'a FileFacts>>,
}

impl<'a> Library<'a> {
    fn new(files: &'a [FileFacts], now: Ts) -> Self {
        let mut by_id = BTreeMap::new();
        let mut shows: BTreeMap<i64, Vec<&FileFacts>> = BTreeMap::new();
        for f in files.iter().filter(|f| f.added_at < now) {
            by_id.insert(f.file_id, f);
            if let (TitleClass::Episode, Some(show)) = (f.kind, f.show_id) {
                shows.entry(show).or_default().push(f);
            }
        }
        for eps in shows.values_mut() {
            eps.sort_by_key(|f| (f.season.unwrap_or(0), f.episode.unwrap_or(0), f.file_id));
        }
        Library { by_id, shows }
    }
}

fn days_between(earlier: Ts, later: Ts) -> f64 {
    ((later - earlier).max(0)) as f64 / DAY
}

fn decay(age_days: f64, tau_days: f64) -> f64 {
    if tau_days <= 0.0 {
        return 0.0;
    }
    (-age_days / tau_days).exp()
}

/// P(X >= k) for X ~ Poisson(mean).
pub fn poisson_tail(mean: f64, k: usize) -> f64 {
    if k == 0 {
        return 1.0;
    }
    if mean <= 0.0 {
        return 0.0;
    }
    let mut term = (-mean).exp();
    let mut below = term;
    for j in 1..k {
        term *= mean / j as f64;
        below += term;
    }
    (1.0 - below).clamp(0.0, 1.0)
}

const P_CAP: f64 = 0.97;

fn signal_next_episode(
    member: &str,
    h: &MemberHistory,
    lib: &Library,
    now: Ts,
    cfg: &PredictConfig,
    out: &mut Vec<SignalHit>,
) {
    // The member's latest play in each show.
    let mut latest: BTreeMap<i64, &PlayEvent> = BTreeMap::new();
    let mut recent: BTreeMap<i64, usize> = BTreeMap::new();
    let pace_from = now - (cfg.pace_window_days * DAY) as Ts;
    for e in &h.plays {
        let Some(show) = lib.by_id.get(&e.file_id).and_then(|f| f.show_id) else {
            continue;
        };
        latest.insert(show, e);
        if e.start >= pace_from {
            *recent.entry(show).or_default() += 1;
        }
    }
    for (show, last) in latest {
        let eps = &lib.shows[&show];
        let Some(at) = eps.iter().position(|f| f.file_id == last.file_id) else {
            continue;
        };
        let last_file = eps[at];
        // A replay of an episode already finished earlier is a rewatch run:
        // the episodes after it are finished too, and are still what is next.
        let rewatching = h.by_file[&last.file_id]
            .iter()
            .any(|e| e.completed && e.end < last.start);
        let age = days_between(last.end, now);
        let follow = decay(age, cfg.next_ep_follow_days);
        let pace = recent.get(&show).copied().unwrap_or(0) as f64 / cfg.pace_window_days.max(1.0);
        let mean = pace * cfg.horizon_days * follow;
        // An unfinished latest episode has to be finished first.
        let offset = usize::from(!last.completed);
        let upcoming = eps[at + 1..].iter().filter(|f| {
            f.file_id != last_file.file_id
                && (f.season != Some(0) || last_file.season == Some(0))
                && (rewatching || !h.completed(f.file_id))
        });
        for (i, f) in upcoming.take(cfg.next_ep_max_ahead).enumerate() {
            let nth = i + 1 + offset;
            let floor = if nth == 1 {
                cfg.next_ep_base * follow
            } else {
                0.0
            };
            let p = poisson_tail(mean, nth).max(floor).min(P_CAP);
            if p < cfg.min_probability {
                break;
            }
            out.push(SignalHit {
                member: member.to_string(),
                file_id: f.file_id,
                signal: Signal::NextEpisode,
                p,
            });
        }
    }
}

fn signal_resume(
    member: &str,
    h: &MemberHistory,
    now: Ts,
    cfg: &PredictConfig,
    out: &mut Vec<SignalHit>,
) {
    for (file_id, plays) in &h.by_file {
        let last = plays[plays.len() - 1];
        if last.completed || last.position_secs < 60 {
            continue;
        }
        let p = cfg.resume_base * decay(days_between(last.end, now), cfg.resume_tau_days);
        out.push(SignalHit {
            member: member.to_string(),
            file_id: *file_id,
            signal: Signal::Resume,
            p: p.min(P_CAP),
        });
    }
}

fn signal_new_episode(
    member: &str,
    h: &MemberHistory,
    lib: &Library,
    now: Ts,
    cfg: &PredictConfig,
    out: &mut Vec<SignalHit>,
) {
    let window = (cfg.new_ep_tau_days * 3.0 * DAY) as Ts;
    for eps in lib.shows.values() {
        for (i, f) in eps.iter().enumerate() {
            if f.added_at < now - window || i == 0 || h.played(f.file_id) {
                continue;
            }
            // A follower has finished the episode before this one and at
            // least one more of the show.
            let finished = eps[..i].iter().filter(|e| h.completed(e.file_id)).count();
            if finished < 2 || !h.completed(eps[i - 1].file_id) {
                continue;
            }
            let p = cfg.new_ep_base * decay(days_between(f.added_at, now), cfg.new_ep_tau_days);
            out.push(SignalHit {
                member: member.to_string(),
                file_id: f.file_id,
                signal: Signal::NewEpisode,
                p: p.min(P_CAP),
            });
        }
    }
}

fn signal_new_movie(
    member: &str,
    h: &MemberHistory,
    lib: &Library,
    now: Ts,
    cfg: &PredictConfig,
    out: &mut Vec<SignalHit>,
) {
    // Movies a week over the last eight weeks.
    let since = now - 56 * DAY as Ts;
    let movies = h
        .plays
        .iter()
        .filter(|e| e.start >= since)
        .filter(|e| lib.by_id.get(&e.file_id).map(|f| f.kind) == Some(TitleClass::Movie))
        .count();
    let per_week = (movies as f64 / 8.0).min(3.0);
    if per_week <= 0.0 {
        return;
    }
    let window = (cfg.new_movie_tau_days * 3.0 * DAY) as Ts;
    for f in lib.by_id.values() {
        if f.kind != TitleClass::Movie || f.added_at < now - window || h.played(f.file_id) {
            continue;
        }
        let p = cfg.new_movie_base
            * per_week
            * decay(days_between(f.added_at, now), cfg.new_movie_tau_days);
        out.push(SignalHit {
            member: member.to_string(),
            file_id: f.file_id,
            signal: Signal::NewMovie,
            p: p.min(P_CAP),
        });
    }
}

fn signal_rewatch(
    member: &str,
    h: &MemberHistory,
    now: Ts,
    cfg: &PredictConfig,
    out: &mut Vec<SignalHit>,
) {
    for (file_id, plays) in &h.by_file {
        let finished = plays.iter().filter(|e| e.completed).count();
        if finished < 2 {
            continue;
        }
        let last = plays[plays.len() - 1];
        let p = (cfg.rewatch_base * (finished - 1) as f64).min(0.5)
            * decay(days_between(last.end, now), cfg.rewatch_tau_days);
        out.push(SignalHit {
            member: member.to_string(),
            file_id: *file_id,
            signal: Signal::Rewatch,
            p,
        });
    }
}

/// Day of week, 0 = Monday, of a UTC timestamp shifted to local time.
pub fn weekday(ts: Ts, tz_offset_secs: i64) -> usize {
    // 1970-01-01 was a Thursday.
    (((ts + tz_offset_secs).div_euclid(86_400) + 3).rem_euclid(7)) as usize
}

/// How much more (or less) active than average the member is on the weekdays
/// the horizon covers, from the last eight weeks. In `0.5..=1.5`; 1 with no
/// history.
pub fn habit_multiplier(plays: &[&PlayEvent], now: Ts, cfg: &PredictConfig) -> f64 {
    let since = now - 56 * DAY as Ts;
    // Laplace smoothing: one phantom play a weekday.
    let mut counts = [1.0f64; 7];
    for e in plays.iter().filter(|e| e.start >= since) {
        counts[weekday(e.start, cfg.tz_offset_secs)] += 1.0;
    }
    let total: f64 = counts.iter().sum();
    let days = cfg.horizon_days.ceil().clamp(1.0, 7.0) as usize;
    let covered: f64 = (0..days)
        .map(|d| counts[weekday(now + d as Ts * 86_400, cfg.tz_offset_secs)])
        .sum();
    let ratio = (covered / total) / (days as f64 / 7.0);
    let full = ratio.clamp(0.5, 1.5);
    1.0 + (full - 1.0) * cfg.habit_strength.clamp(0.0, 1.0)
}

/// Every enabled signal's estimate for every member, before members and
/// signals are combined. Ordered by member, then signal, then file.
pub fn signal_hits(input: &PredictInput, cfg: &PredictConfig) -> Vec<SignalHit> {
    let lib = Library::new(input.files, input.now);
    let mut members: BTreeMap<&str, MemberHistory> = BTreeMap::new();
    for e in input.history.iter().filter(|e| e.start < input.now) {
        let h = members
            .entry(e.member.as_str())
            .or_insert_with(|| MemberHistory {
                plays: Vec::new(),
                by_file: BTreeMap::new(),
            });
        h.plays.push(e);
        h.by_file.entry(e.file_id).or_default().push(e);
    }
    let mut all = Vec::new();
    for (member, h) in &members {
        let mut out = Vec::new();
        if cfg.on(Signal::NextEpisode) {
            signal_next_episode(member, h, &lib, input.now, cfg, &mut out);
        }
        if cfg.on(Signal::Resume) {
            signal_resume(member, h, input.now, cfg, &mut out);
        }
        if cfg.on(Signal::NewEpisode) {
            signal_new_episode(member, h, &lib, input.now, cfg, &mut out);
        }
        if cfg.on(Signal::NewMovie) {
            signal_new_movie(member, h, &lib, input.now, cfg, &mut out);
        }
        if cfg.on(Signal::Rewatch) {
            signal_rewatch(member, h, input.now, cfg, &mut out);
        }
        if cfg.on(Signal::Habit) {
            let m = habit_multiplier(&h.plays, input.now, cfg);
            for hit in &mut out {
                hit.p = (hit.p * m).min(P_CAP);
            }
        }
        all.append(&mut out);
    }
    if cfg.on(Signal::External) {
        for x in input.external {
            let seen = members
                .get(x.member.as_str())
                .is_some_and(|h| h.played(x.file_id));
            if !seen && lib.by_id.contains_key(&x.file_id) {
                all.push(SignalHit {
                    member: x.member.clone(),
                    file_id: x.file_id,
                    signal: Signal::External,
                    p: (cfg.external_weight * x.score.clamp(0.0, 1.0)).min(P_CAP),
                });
            }
        }
    }
    all.retain(|h| h.p.is_finite() && h.p > 0.0);
    all.sort_by(|a, b| {
        (a.member.as_str(), a.signal, a.file_id).cmp(&(b.member.as_str(), b.signal, b.file_id))
    });
    all
}

// ── Ranking, budget, capacity, eviction ──────────────────────────────────

fn noisy_or(ps: impl Iterator<Item = f64>) -> f64 {
    1.0 - ps.fold(1.0, |acc, p| acc * (1.0 - p.clamp(0.0, 1.0)))
}

fn rank_order(a: &(f64, &Candidate), b: &(f64, &Candidate)) -> std::cmp::Ordering {
    b.0.total_cmp(&a.0)
        .then(a.1.file_id.cmp(&b.1.file_id))
        .then(a.1.profile.cmp(&b.1.profile))
}

/// Score every (file, profile) that would transcode, highest priority first.
pub fn rank(
    input: &PredictInput,
    cfg: &PredictConfig,
    size_fn: &dyn Fn(&FileFacts, &EncodeShape) -> u64,
) -> Vec<Candidate> {
    let files: BTreeMap<FileId, &FileFacts> = input.files.iter().map(|f| (f.file_id, f)).collect();
    let mut grouped: BTreeMap<(FileId, String), Vec<Reason>> = BTreeMap::new();
    for hit in signal_hits(input, cfg) {
        let profile = input
            .member_profiles
            .get(&hit.member)
            .map_or(input.default_profile, String::as_str);
        grouped
            .entry((hit.file_id, profile.to_string()))
            .or_default()
            .push(Reason {
                signal: hit.signal,
                member: hit.member,
                p: hit.p,
            });
    }
    let mut ranked = Vec::new();
    for ((file_id, profile), reasons) in grouped {
        let (Some(file), Some(caps)) = (files.get(&file_id), input.profiles.get(&profile)) else {
            continue;
        };
        let shape = encode_shape(file, &caps);
        if shape.need == Need::DirectPlay || (shape.need == Need::Remux && !cfg.include_remux) {
            continue;
        }
        let p = noisy_or(reasons.iter().map(|r| r.p));
        if p < cfg.min_probability {
            continue;
        }
        let est_bytes = size_fn(file, &shape).max(1);
        ranked.push(Candidate {
            file_id,
            profile,
            need: shape.need,
            p,
            est_bytes,
            capacity_secs: cfg.capacity_cost(file, shape.need),
            priority: p * cfg.wait_saved(shape.need) / (est_bytes as f64 / GB),
            reasons,
        });
    }
    ranked.sort_by(|a, b| rank_order(&(a.priority, a), &(b.priority, b)));
    ranked
}

/// The night's plan: what to encode within the window's capacity, what to
/// keep, and what to evict, never exceeding the disk budget.
pub fn predict(
    input: &PredictInput,
    cfg: &PredictConfig,
    size_fn: &dyn Fn(&FileFacts, &EncodeShape) -> u64,
) -> Plan {
    let ranked = rank(input, cfg, size_fn);
    let stored: BTreeMap<(FileId, &str), &StoreEntry> = input
        .store
        .iter()
        .map(|e| ((e.file_id, e.profile.as_str()), e))
        .collect();
    let scored: BTreeMap<(FileId, &str), &Candidate> = ranked
        .iter()
        .map(|c| ((c.file_id, c.profile.as_str()), c))
        .collect();

    // Entries that go whatever the budget.
    let mut evict = Vec::new();
    let mut gone: BTreeSet<(FileId, &str)> = BTreeSet::new();
    let known: BTreeSet<FileId> = input.files.iter().map(|f| f.file_id).collect();
    for (key, entry) in &stored {
        let cand = scored.get(key);
        let age = days_between(entry.created_at, input.now);
        let reason = if !known.contains(&entry.file_id)
            || input.profiles.get(&entry.profile).is_none()
        {
            Some(EvictReason::Gone)
        } else if cand.is_none() {
            Some(EvictReason::Cold)
        } else if age > cfg.max_age_days && cand.is_some_and(|c| c.p < cfg.keep_strong_probability)
        {
            Some(EvictReason::AgedOut)
        } else {
            None
        };
        if let Some(reason) = reason {
            gone.insert(*key);
            evict.push(Eviction {
                file_id: entry.file_id,
                profile: entry.profile.clone(),
                reason,
                priority: cand.map_or(0.0, |c| c.priority),
            });
        }
    }

    // One pass in effective-priority order: a stored entry is kept if it
    // fits, a new one becomes a job if it fits the budget and the window.
    let mut order: Vec<(f64, &Candidate)> = ranked
        .iter()
        .filter(|c| !gone.contains(&(c.file_id, c.profile.as_str())))
        .map(|c| {
            let held = stored.contains_key(&(c.file_id, c.profile.as_str()));
            let bonus = if held {
                cfg.retention_bonus.max(1.0)
            } else {
                1.0
            };
            (c.priority * bonus, c)
        })
        .collect();
    order.sort_by(rank_order);

    let mut used: u64 = 0;
    let mut capacity = input.capacity_video_secs.max(0.0);
    let mut jobs = Vec::new();
    let mut keep = Vec::new();
    let mut unselected = Vec::new();
    for (_, c) in &order {
        match stored.get(&(c.file_id, c.profile.as_str())) {
            Some(entry) if used + entry.bytes <= input.budget_bytes => {
                used += entry.bytes;
                keep.push(Kept {
                    file_id: c.file_id,
                    profile: c.profile.clone(),
                    bytes: entry.bytes,
                    priority: c.priority,
                });
            }
            Some(entry) => unselected.push((*c, *entry)),
            None => {
                if used + c.est_bytes <= input.budget_bytes && c.capacity_secs <= capacity {
                    used += c.est_bytes;
                    capacity -= c.capacity_secs;
                    jobs.push((*c).clone());
                }
            }
        }
    }
    // Entries that lost their place stay while there is room for them, and
    // are displaced least valuable first once there is not.
    for (c, entry) in unselected {
        if used + entry.bytes <= input.budget_bytes {
            used += entry.bytes;
            keep.push(Kept {
                file_id: c.file_id,
                profile: c.profile.clone(),
                bytes: entry.bytes,
                priority: c.priority,
            });
        } else {
            evict.push(Eviction {
                file_id: c.file_id,
                profile: c.profile.clone(),
                reason: EvictReason::Displaced,
                priority: c.priority,
            });
        }
    }
    evict.sort_by(|a, b| {
        a.priority
            .total_cmp(&b.priority)
            .then(a.file_id.cmp(&b.file_id))
            .then(a.profile.cmp(&b.profile))
    });
    Plan {
        jobs,
        keep,
        evict,
        ranked,
    }
}

#[cfg(test)]
pub(crate) mod testkit {
    use super::*;

    pub const T0: Ts = 1_700_000_000;
    pub const D: Ts = 86_400;

    /// An HEVC Matroska episode: re-encodes for `web_h264`.
    pub fn episode(file_id: FileId, show: i64, season: i64, ep: i64, added_at: Ts) -> FileFacts {
        FileFacts {
            file_id,
            kind: TitleClass::Episode,
            show_id: Some(show),
            season: Some(season),
            episode: Some(ep),
            added_at,
            container: Some("matroska".into()),
            video_codec: Some("hevc".into()),
            video_codec_tag: None,
            video_profile: Some("Main".into()),
            video_height: Some(1080),
            hdr_format: None,
            duration_secs: Some(2400),
            size_bytes: 1_500_000_000,
            audio: vec![AudioFacts {
                codec: Some("eac3".into()),
                channels: Some(6),
                language: Some("eng".into()),
            }],
        }
    }

    pub fn movie(file_id: FileId, added_at: Ts) -> FileFacts {
        FileFacts {
            kind: TitleClass::Movie,
            show_id: None,
            season: None,
            episode: None,
            duration_secs: Some(6000),
            size_bytes: 6_000_000_000,
            ..episode(file_id, 0, 0, 0, added_at)
        }
    }

    /// An H.264 MP4 with AAC: direct-plays everywhere.
    pub fn direct(mut f: FileFacts) -> FileFacts {
        f.container = Some("mov".into());
        f.video_codec = Some("h264".into());
        f.video_profile = Some("High".into());
        f.audio = vec![AudioFacts {
            codec: Some("aac".into()),
            channels: Some(2),
            language: Some("eng".into()),
        }];
        f
    }

    pub fn play(member: &str, file_id: FileId, end: Ts, completed: bool) -> PlayEvent {
        PlayEvent {
            member: member.into(),
            file_id,
            start: end - 2400,
            end,
            position_secs: if completed { 2400 } else { 900 },
            completed,
            profile: None,
            source: PlaySource::Synthetic,
        }
    }

    pub struct Fixture {
        pub files: Vec<FileFacts>,
        pub history: Vec<PlayEvent>,
        pub profiles: BTreeMap<String, String>,
        pub book: ProfileBook,
        pub store: Vec<StoreEntry>,
        pub external: Vec<ExternalScore>,
        pub budget_bytes: u64,
        pub capacity: f64,
    }

    impl Fixture {
        pub fn new(files: Vec<FileFacts>, mut history: Vec<PlayEvent>) -> Self {
            history.sort_by_key(|e| e.start);
            Fixture {
                files,
                history,
                profiles: BTreeMap::new(),
                book: ProfileBook::default(),
                store: Vec::new(),
                external: Vec::new(),
                budget_bytes: 1_000_000_000_000,
                capacity: 1e9,
            }
        }

        pub fn input(&self, now: Ts) -> PredictInput<'_> {
            PredictInput {
                now,
                files: &self.files,
                history: &self.history,
                member_profiles: &self.profiles,
                default_profile: PROFILE_WEB_H264,
                profiles: &self.book,
                store: &self.store,
                external: &self.external,
                budget_bytes: self.budget_bytes,
                capacity_video_secs: self.capacity,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::testkit::*;
    use super::*;

    fn only(signal: Signal) -> PredictConfig {
        PredictConfig {
            disabled: Signal::ALL.into_iter().filter(|s| *s != signal).collect(),
            ..PredictConfig::default()
        }
    }

    fn season(show: i64, n: i64) -> Vec<FileFacts> {
        (1..=n)
            .map(|e| episode(show * 100 + e, show, 1, e, T0 - 100 * D))
            .collect()
    }

    fn hits(fx: &Fixture, now: Ts, cfg: &PredictConfig) -> Vec<(FileId, f64)> {
        signal_hits(&fx.input(now), cfg)
            .into_iter()
            .map(|h| (h.file_id, h.p))
            .collect()
    }

    #[test]
    fn a_profile_8_title_is_a_copy_for_an_hdr_client_only() {
        let mut row = serde_json::from_value::<FileFacts>(serde_json::json!({
            "file_id": 1, "kind": "movie", "added_at": 0, "container": "matroska",
            "video_codec": "hevc", "video_profile": "Main 10", "video_height": 2160,
            "hdr_format": "Dolby Vision P8", "duration_secs": 7200,
            "size_bytes": 20_000_000_000i64, "audio": [{"codec": "eac3", "channels": 6}]
        }))
        .unwrap();
        let hdr = ClientCaps {
            containers: vec!["mp4".into()],
            video_codecs: vec!["h264".into(), "hevc".into()],
            max_height: Some(2160),
            hdr: true,
            hls_fmp4_hevc: true,
            ..ClientCaps::default()
        };
        let sdr = ClientCaps {
            hdr: false,
            ..hdr.clone()
        };
        assert_eq!(
            encode_shape(&row, &CapsProfile::from_request(&hdr, false)).need,
            Need::Remux
        );
        assert_eq!(
            encode_shape(&row, &CapsProfile::from_request(&sdr, false)).need,
            Need::Reencode
        );
        row.hdr_format = Some("Dolby Vision P5".into());
        assert_eq!(
            encode_shape(&row, &CapsProfile::from_request(&hdr, false)).need,
            Need::Reencode
        );
    }

    #[test]
    fn poisson_tail_matches_closed_forms() {
        assert_eq!(poisson_tail(2.0, 0), 1.0);
        assert_eq!(poisson_tail(0.0, 1), 0.0);
        assert!((poisson_tail(1.0, 1) - (1.0 - (-1.0f64).exp())).abs() < 1e-12);
        assert!((poisson_tail(2.0, 2) - (1.0 - 3.0 * (-2.0f64).exp())).abs() < 1e-12);
        assert!(poisson_tail(1.5, 3) < poisson_tail(1.5, 2));
    }

    #[test]
    fn weekday_is_monday_based_and_follows_the_offset() {
        // 2023-11-14 22:13:20 UTC was a Tuesday.
        assert_eq!(weekday(T0, 0), 1);
        assert_eq!(weekday(T0, 2 * 3600), 2);
        assert_eq!(weekday(0, 0), 3);
        assert_eq!(weekday(-1, 0), 2);
    }

    #[test]
    fn next_episode_predicts_in_order_with_falling_probability() {
        let fx = Fixture::new(
            season(1, 8),
            vec![
                play("m1", 101, T0 - 2 * D, true),
                play("m1", 102, T0 - D, true),
                play("m1", 103, T0 - D + 3000, true),
            ],
        );
        let got = hits(&fx, T0, &only(Signal::NextEpisode));
        let ids: Vec<FileId> = got.iter().map(|h| h.0).collect();
        assert_eq!(ids[..2], [104, 105]);
        assert!(ids.windows(2).all(|w| w[1] == w[0] + 1), "{ids:?}");
        assert!(got.windows(2).all(|w| w[0].1 > w[1].1), "{got:?}");
        // The very next episode never falls under the decayed floor.
        assert!(got[0].1 >= 0.5 * decay(1.0, 21.0) - 1e-9);
    }

    #[test]
    fn next_episode_looks_further_ahead_for_a_faster_pace() {
        let slow = Fixture::new(season(1, 12), vec![play("m1", 101, T0 - D, true)]);
        let fast = Fixture::new(
            season(1, 12),
            (1..=8)
                .map(|e| play("m1", 100 + e, T0 - 2 * D + e * 3000, true))
                .collect(),
        );
        let cfg = only(Signal::NextEpisode);
        let (slow, fast) = (hits(&slow, T0, &cfg), hits(&fast, T0, &cfg));
        assert!(slow.len() < fast.len(), "{slow:?} {fast:?}");
        assert_eq!(fast.len(), cfg.next_ep_max_ahead);
        assert!(fast[1].1 > slow[1].1);
    }

    #[test]
    fn next_episode_skips_finished_episodes_specials_and_stale_series() {
        let mut files = season(1, 5);
        files.push(episode(190, 1, 0, 1, T0 - 100 * D));
        let fx = Fixture::new(
            files,
            vec![
                play("m1", 103, T0 - 9 * D, true),
                play("m1", 102, T0 - D, true),
            ],
        );
        let cfg = only(Signal::NextEpisode);
        let ids: Vec<FileId> = hits(&fx, T0, &cfg).iter().map(|h| h.0).collect();
        assert_eq!(
            ids,
            vec![104, 105],
            "103 is finished and the special is skipped"
        );
        // Three months on, the series has gone cold.
        assert!(hits(&fx, T0 + 90 * D, &cfg).is_empty());
    }

    #[test]
    fn next_episode_follows_a_rewatch_run_through_finished_episodes() {
        let mut history: Vec<PlayEvent> = (1..=5)
            .map(|e| play("m1", 100 + e, T0 - 60 * D + e * 3000, true))
            .collect();
        history.push(play("m1", 101, T0 - D, true));
        let fx = Fixture::new(season(1, 5), history);
        let ids: Vec<FileId> = hits(&fx, T0, &only(Signal::NextEpisode))
            .iter()
            .map(|h| h.0)
            .collect();
        assert_eq!(ids.first(), Some(&102));
    }

    #[test]
    fn an_unfinished_episode_pushes_the_next_one_back() {
        let done = Fixture::new(season(1, 4), vec![play("m1", 101, T0 - D, true)]);
        let part = Fixture::new(season(1, 4), vec![play("m1", 101, T0 - D, false)]);
        let cfg = only(Signal::NextEpisode);
        let p_done = hits(&done, T0, &cfg)[0].1;
        let p_part = hits(&part, T0, &cfg).first().map_or(0.0, |h| h.1);
        assert!(p_part < p_done);
    }

    #[test]
    fn resume_predicts_part_watched_titles_and_decays() {
        let fx = Fixture::new(
            vec![movie(1, T0 - 50 * D), movie(2, T0 - 50 * D)],
            vec![play("m1", 1, T0 - D, false), play("m1", 2, T0 - D, true)],
        );
        let cfg = only(Signal::Resume);
        let soon = hits(&fx, T0, &cfg);
        assert_eq!(soon.len(), 1);
        assert_eq!(soon[0].0, 1);
        let later = hits(&fx, T0 + 10 * D, &cfg);
        assert!(later[0].1 < soon[0].1);
    }

    #[test]
    fn resume_ignores_a_title_finished_after_the_partial_play() {
        let fx = Fixture::new(
            vec![movie(1, T0 - 50 * D)],
            vec![
                play("m1", 1, T0 - 2 * D, false),
                play("m1", 1, T0 - D, true),
            ],
        );
        assert!(hits(&fx, T0, &only(Signal::Resume)).is_empty());
    }

    #[test]
    fn new_episode_needs_a_follower_who_finished_the_one_before() {
        let mut files = season(1, 3);
        files.push(episode(104, 1, 1, 4, T0 - D));
        let follower = (1..=3).map(|e| play("m1", 100 + e, T0 - 20 * D + e * 3000, true));
        // m2 stopped an episode short, m3 never watched the show.
        let lapsed = (1..=2).map(|e| play("m2", 100 + e, T0 - 20 * D + e * 3000, true));
        let fx = Fixture::new(files, follower.chain(lapsed).collect());
        let got = signal_hits(&fx.input(T0), &only(Signal::NewEpisode));
        assert_eq!(got.len(), 1);
        assert_eq!((got[0].member.as_str(), got[0].file_id), ("m1", 104));
        // Old arrivals are not news.
        assert!(signal_hits(&fx.input(T0 + 30 * D), &only(Signal::NewEpisode)).is_empty());
    }

    #[test]
    fn new_movie_scales_with_how_many_movies_the_member_plays() {
        let mut files: Vec<FileFacts> = (1..=9).map(|i| movie(i, T0 - 300 * D)).collect();
        files.push(movie(50, T0 - D));
        let mut history: Vec<PlayEvent> = (1..=8)
            .map(|i| play("keen", i, T0 - i * 6 * D, true))
            .collect();
        history.push(play("rare", 9, T0 - 10 * D, true));
        history.push(play("never", 9, T0 - 100 * D, true));
        let fx = Fixture::new(files, history);
        let got = signal_hits(&fx.input(T0), &only(Signal::NewMovie));
        let p = |m: &str| got.iter().find(|h| h.member == m).map(|h| h.p);
        assert!(got.iter().all(|h| h.file_id == 50));
        assert!(p("keen").unwrap() > p("rare").unwrap());
        assert_eq!(p("never"), None, "no movie in eight weeks, no prediction");
    }

    #[test]
    fn rewatch_needs_two_finished_plays() {
        let fx = Fixture::new(
            vec![movie(1, T0 - 300 * D), movie(2, T0 - 300 * D)],
            vec![
                play("m1", 1, T0 - 90 * D, true),
                play("m1", 1, T0 - 30 * D, true),
                play("m1", 2, T0 - 30 * D, true),
            ],
        );
        let got = hits(&fx, T0, &only(Signal::Rewatch));
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].0, 1);
    }

    #[test]
    fn habit_raises_the_days_a_member_watches_and_lowers_the_rest() {
        // Plays on the same weekday as T0, eight weeks running.
        let plays: Vec<PlayEvent> = (1..=8)
            .map(|w| play("m1", 1, T0 - w * 7 * D + 3000, true))
            .collect();
        let refs: Vec<&PlayEvent> = plays.iter().collect();
        let cfg = PredictConfig {
            horizon_days: 1.0,
            ..PredictConfig::default()
        };
        let on_day = habit_multiplier(&refs, T0, &cfg);
        let off_day = habit_multiplier(&refs, T0 + 3 * D, &cfg);
        assert!(on_day > 1.0 && off_day < 1.0, "{on_day} {off_day}");
        assert!((0.5..=1.5).contains(&on_day) && (0.5..=1.5).contains(&off_day));
        assert_eq!(habit_multiplier(&[], T0, &cfg), 1.0);
        let flat = PredictConfig {
            habit_strength: 0.0,
            ..cfg
        };
        assert_eq!(habit_multiplier(&refs, T0, &flat), 1.0);
    }

    #[test]
    fn external_scores_count_only_for_unplayed_library_files() {
        let mut fx = Fixture::new(
            vec![movie(1, T0 - 9 * D), movie(2, T0 - 9 * D)],
            vec![play("m1", 2, T0 - D, true)],
        );
        let score = |file_id| ExternalScore {
            member: "m1".into(),
            file_id,
            score: 0.9,
        };
        fx.external = vec![score(1), score(2), score(77)];
        let got = hits(&fx, T0, &only(Signal::External));
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].0, 1);
        assert!((got[0].1 - 0.27).abs() < 1e-9);
    }

    #[test]
    fn disabling_a_signal_removes_exactly_its_hits() {
        let mut files = season(1, 6);
        files.push(movie(900, T0 - D));
        let fx = Fixture::new(
            files,
            vec![
                play("m1", 101, T0 - 2 * D, true),
                play("m1", 102, T0 - D, false),
            ],
        );
        let all = signal_hits(&fx.input(T0), &PredictConfig::default());
        for s in [Signal::NextEpisode, Signal::Resume] {
            assert!(all.iter().any(|h| h.signal == s), "{s:?} fired");
            let mut cfg = PredictConfig::default();
            cfg.disabled.insert(s);
            let without = signal_hits(&fx.input(T0), &cfg);
            assert!(without.iter().all(|h| h.signal != s));
            assert_eq!(without.len(), all.iter().filter(|h| h.signal != s).count());
        }
    }

    #[test]
    fn a_title_that_direct_plays_is_never_a_candidate() {
        let files: Vec<FileFacts> = season(1, 4).into_iter().map(direct).collect();
        let fx = Fixture::new(files, vec![play("m1", 101, T0 - D, true)]);
        assert!(!signal_hits(&fx.input(T0), &PredictConfig::default()).is_empty());
        let plan = predict(&fx.input(T0), &PredictConfig::default(), &ladder_size_bytes);
        assert!(plan.ranked.is_empty() && plan.jobs.is_empty());
    }

    #[test]
    fn need_depends_on_the_members_profile() {
        let hevc = episode(1, 1, 1, 1, T0);
        let web = encode_shape(&hevc, &profile_caps(PROFILE_WEB_H264).unwrap());
        let apple = encode_shape(&hevc, &profile_caps(PROFILE_APPLE_NATIVE).unwrap());
        assert_eq!(web.need, Need::Reencode);
        assert_eq!(apple.need, Need::Remux);
        let mp4 = direct(episode(2, 1, 1, 2, T0));
        for name in PROFILES {
            assert_eq!(
                encode_shape(&mp4, &profile_caps(name).unwrap()).need,
                Need::DirectPlay
            );
        }
        assert!(profile_caps("nope").is_none());

        let mut fx = Fixture::new(season(1, 3), vec![play("m1", 101, T0 - D, true)]);
        fx.profiles.insert("m1".into(), PROFILE_APPLE_NATIVE.into());
        let cfg = PredictConfig::default();
        let plan = predict(&fx.input(T0), &cfg, &ladder_size_bytes);
        assert!(plan.jobs.iter().all(|j| j.need == Need::Remux));
        let no_remux = PredictConfig {
            include_remux: false,
            ..cfg
        };
        assert!(
            predict(&fx.input(T0), &no_remux, &ladder_size_bytes)
                .jobs
                .is_empty()
        );
    }

    #[test]
    fn ladder_size_is_duration_times_rate_capped_by_the_source() {
        let f = episode(1, 1, 1, 1, T0);
        let shape = |h| EncodeShape {
            need: Need::Reencode,
            out_height: Some(h),
        };
        // Source averages 5 Mbps, so the 10 Mbps arm is capped at 4.5 Mbps.
        assert_eq!(
            ladder_size_bytes(&f, &shape(1080)),
            (4500 + 192) * 125 * 2400
        );
        assert_eq!(
            ladder_size_bytes(&f, &shape(480)),
            (2000 + 192) * 125 * 2400
        );
        let remux = EncodeShape {
            need: Need::Remux,
            out_height: None,
        };
        assert_eq!(ladder_size_bytes(&f, &remux), 1_500_000_000);
    }

    #[test]
    fn members_combine_and_priority_is_value_per_gb() {
        let fx = Fixture::new(
            season(1, 3),
            vec![play("m1", 101, T0 - D, true), play("m2", 101, T0 - D, true)],
        );
        let cfg = PredictConfig::default();
        let ranked = rank(&fx.input(T0), &cfg, &ladder_size_bytes);
        let top = &ranked[0];
        assert_eq!(top.file_id, 102);
        assert_eq!(top.reasons.len(), 2);
        let single = top.reasons[0].p;
        assert!((top.p - (1.0 - (1.0 - single).powi(2))).abs() < 1e-9);
        let gb = top.est_bytes as f64 / 1e9;
        assert!((top.priority - top.p * 12.0 / gb).abs() < 1e-9);
        // Half the size, twice the priority.
        let half = |f: &FileFacts, s: &EncodeShape| ladder_size_bytes(f, s) / 2;
        let cheaper = rank(&fx.input(T0), &cfg, &half);
        assert!((cheaper[0].priority / top.priority - 2.0).abs() < 1e-6);
    }

    fn busy_household() -> Fixture {
        let mut files = Vec::new();
        let mut history = Vec::new();
        for show in 1..=6 {
            files.extend(season(show, 10));
            for e in 1..=3 {
                history.push(play(
                    "m1",
                    show * 100 + e,
                    T0 - (4 - e) * D + show * 60,
                    true,
                ));
            }
            history.push(play(
                "m2",
                show * 100 + 1,
                T0 - D + show * 90,
                show % 2 == 0,
            ));
        }
        for i in 0..10 {
            files.push(movie(5000 + i, T0 - (i + 1) * D));
            history.push(play("m1", 5000 + i, T0 - (i + 2) * 5 * D, true));
        }
        Fixture::new(files, history)
    }

    #[test]
    fn ranking_is_deterministic_and_independent_of_input_order() {
        let fx = busy_household();
        let cfg = PredictConfig::default();
        let a = predict(&fx.input(T0), &cfg, &ladder_size_bytes);
        let b = predict(&fx.input(T0), &cfg, &ladder_size_bytes);
        assert_eq!(a, b);
        assert!(a.jobs.len() > 5);
        let mut shuffled = busy_household();
        shuffled.files.reverse();
        let c = predict(&shuffled.input(T0), &cfg, &ladder_size_bytes);
        assert_eq!(a, c);
        for w in a.ranked.windows(2) {
            assert!(w[0].priority >= w[1].priority);
        }
    }

    #[test]
    fn jobs_never_exceed_the_disk_budget() {
        let mut fx = busy_household();
        let cfg = PredictConfig::default();
        let everything = predict(&fx.input(T0), &cfg, &ladder_size_bytes);
        let total: u64 = everything.jobs.iter().map(|j| j.est_bytes).sum();
        fx.budget_bytes = total / 3;
        let plan = predict(&fx.input(T0), &cfg, &ladder_size_bytes);
        let used: u64 = plan.jobs.iter().map(|j| j.est_bytes).sum();
        assert!(used <= fx.budget_bytes);
        assert!(!plan.jobs.is_empty() && plan.jobs.len() < everything.jobs.len());
        fx.budget_bytes = 0;
        assert!(
            predict(&fx.input(T0), &cfg, &ladder_size_bytes)
                .jobs
                .is_empty()
        );
    }

    #[test]
    fn jobs_never_exceed_the_nightly_capacity() {
        let mut fx = busy_household();
        let cfg = PredictConfig::default();
        // Three 40-minute episodes' worth of encoding.
        fx.capacity = 3.0 * 2400.0;
        let plan = predict(&fx.input(T0), &cfg, &ladder_size_bytes);
        let secs: f64 = plan.jobs.iter().map(|j| j.capacity_secs).sum();
        assert!(secs <= fx.capacity);
        assert_eq!(plan.jobs.len(), 3);
        // A job too long for what is left is passed over, not the whole night.
        assert!(plan.jobs.iter().all(|j| j.capacity_secs <= 2400.0));
    }

    fn entry(file_id: FileId, bytes: u64, created_at: Ts) -> StoreEntry {
        StoreEntry {
            file_id,
            profile: PROFILE_WEB_H264.into(),
            bytes,
            created_at,
        }
    }

    #[test]
    fn a_watched_entry_is_evicted_and_a_predicted_one_kept() {
        let mut fx = Fixture::new(
            season(1, 6),
            vec![
                play("m1", 101, T0 - 2 * D, true),
                play("m1", 102, T0 - D, true),
            ],
        );
        fx.store = vec![
            entry(102, 700_000_000, T0 - 2 * D),
            entry(103, 700_000_000, T0 - 2 * D),
        ];
        let plan = predict(&fx.input(T0), &PredictConfig::default(), &ladder_size_bytes);
        assert_eq!(plan.evict.len(), 1);
        assert_eq!(
            (plan.evict[0].file_id, plan.evict[0].reason),
            (102, EvictReason::Cold)
        );
        assert_eq!(
            plan.keep.iter().map(|k| k.file_id).collect::<Vec<_>>(),
            vec![103]
        );
        assert!(plan.jobs.iter().all(|j| j.file_id != 103), "not re-encoded");
    }

    #[test]
    fn an_old_weak_entry_ages_out_and_a_removed_file_is_gone() {
        let mut fx = Fixture::new(season(1, 6), vec![play("m1", 101, T0 - 40 * D, true)]);
        fx.store = vec![entry(102, 700_000_000, T0 - 30 * D), entry(999, 5, T0 - D)];
        let plan = predict(&fx.input(T0), &PredictConfig::default(), &ladder_size_bytes);
        let reasons: BTreeMap<FileId, EvictReason> =
            plan.evict.iter().map(|e| (e.file_id, e.reason)).collect();
        assert_eq!(reasons[&102], EvictReason::AgedOut);
        assert_eq!(reasons[&999], EvictReason::Gone);
        assert!(
            plan.jobs.iter().all(|j| j.file_id != 102),
            "not re-queued the same night"
        );
    }

    #[test]
    fn a_full_store_displaces_its_least_valuable_entry_first() {
        // m1 is mid-binge on show 1; show 2 was touched three weeks ago.
        let mut files = season(1, 6);
        files.extend(season(2, 6));
        let mut history = vec![play("m1", 201, T0 - 20 * D, true)];
        history.extend((1..=3).map(|e| play("m1", 100 + e, T0 - D + e * 3000, true)));
        let mut fx = Fixture::new(files, history);
        let size = 1_407_600_000;
        fx.store = vec![entry(202, size, T0 - D)];
        fx.budget_bytes = size;
        let plan = predict(&fx.input(T0), &PredictConfig::default(), &ladder_size_bytes);
        assert_eq!(
            plan.jobs.iter().map(|j| j.file_id).collect::<Vec<_>>(),
            vec![104]
        );
        assert_eq!(plan.evict.len(), 1);
        assert_eq!(
            (plan.evict[0].file_id, plan.evict[0].reason),
            (202, EvictReason::Displaced)
        );
        // With room for both, nothing is displaced.
        fx.budget_bytes = size * 4;
        let roomy = predict(&fx.input(T0), &PredictConfig::default(), &ladder_size_bytes);
        assert!(roomy.evict.is_empty());
        assert!(roomy.keep.iter().any(|k| k.file_id == 202));
    }

    #[test]
    fn retention_bonus_stops_a_near_tie_from_swapping() {
        // Two shows at the same point; the store holds show 2's next episode.
        let mut files = season(1, 4);
        files.extend(season(2, 4));
        let history = vec![
            play("m1", 101, T0 - D, true),
            play("m1", 201, T0 - D - 600, true),
        ];
        let mut fx = Fixture::new(files, history);
        let size = 1_407_600_000;
        fx.store = vec![entry(202, size, T0 - D)];
        fx.budget_bytes = size;
        let plan = predict(&fx.input(T0), &PredictConfig::default(), &ladder_size_bytes);
        assert!(plan.jobs.is_empty() && plan.evict.is_empty(), "{plan:?}");
        let no_bonus = PredictConfig {
            retention_bonus: 1.0,
            ..PredictConfig::default()
        };
        let swap = predict(&fx.input(T0), &no_bonus, &ladder_size_bytes);
        assert_eq!(swap.jobs.len(), 1);
        assert_eq!(swap.evict.len(), 1);
    }

    #[test]
    fn keep_plus_jobs_fit_the_budget_whatever_the_store_holds() {
        let mut fx = busy_household();
        let cfg = PredictConfig::default();
        let first = predict(&fx.input(T0), &cfg, &ladder_size_bytes);
        fx.store = first
            .jobs
            .iter()
            .map(|j| entry(j.file_id, j.est_bytes, T0))
            .collect();
        for budget_gb in [0u64, 1, 3, 10, 1000] {
            fx.budget_bytes = budget_gb * 1_000_000_000;
            let plan = predict(&fx.input(T0 + D), &cfg, &ladder_size_bytes);
            let kept: u64 = plan.keep.iter().map(|k| k.bytes).sum();
            let new: u64 = plan.jobs.iter().map(|j| j.est_bytes).sum();
            assert!(kept + new <= fx.budget_bytes, "{budget_gb} GB");
            assert_eq!(plan.keep.len() + plan.evict.len(), fx.store.len());
        }
    }

    #[test]
    fn events_at_or_after_now_and_files_not_yet_added_are_ignored() {
        let mut files = season(1, 3);
        files.push(episode(104, 1, 1, 4, T0 + D));
        let fx = Fixture::new(
            files,
            vec![
                play("m1", 101, T0 - D, true),
                play("m1", 102, T0 + 5000, true),
            ],
        );
        let got = hits(&fx, T0, &only(Signal::NextEpisode));
        assert_eq!(got.first().map(|h| h.0), Some(102));
        assert!(got.iter().all(|h| h.0 != 104));
    }

    #[test]
    fn a_recorded_profile_is_used_under_its_key_and_honours_force_transcode() {
        // A real client: H.264 only, 5.1 AAC, asking for buffered delivery.
        let real = CapsProfile {
            aac_max_channels: 6,
            force_transcode: true,
            ..profile_caps(PROFILE_WEB_H264).unwrap()
        };
        let mut fx = Fixture::new(
            season(1, 3).into_iter().map(direct).collect(),
            vec![play("m1", 101, T0 - D, true)],
        );
        let key = fx.book.insert(&real);
        assert_eq!(key, real.key());
        assert!(fx.book.is_real(&key) && !fx.book.is_real(PROFILE_WEB_H264));
        assert_eq!(fx.book.get(&key), Some(real.clone()));
        assert!(
            fx.book.get(PROFILE_WEB_H264).is_some(),
            "stand-ins stay behind"
        );
        fx.profiles.insert("m1".into(), key.clone());
        // Direct-play files, but the client forces HLS: a copy-remux.
        let plan = predict(&fx.input(T0), &PredictConfig::default(), &ladder_size_bytes);
        assert_eq!(plan.jobs[0].profile, key);
        assert_eq!(plan.jobs[0].need, Need::Remux);
        // An entry stored for a profile nobody knows is let go.
        fx.store = vec![StoreEntry {
            file_id: 102,
            profile: "0123456789abcdef".into(),
            bytes: 5,
            created_at: T0 - D,
        }];
        let plan = predict(&fx.input(T0), &PredictConfig::default(), &ladder_size_bytes);
        assert_eq!(plan.evict[0].reason, EvictReason::Gone);
    }
}
