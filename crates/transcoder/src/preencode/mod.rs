//! Pre-encoded titles: encode what a member is likely to play next ahead of
//! time, and serve it at Play as plain files.
//!
//! Off unless `TRANSCODER_PREENCODE_DIR` is set; with it unset nothing here
//! runs and every request takes exactly the path it took before.
//!
//! * [`store`] — the on-disk store: atomic inserts, disk budget, eviction,
//!   leases, startup scan.
//! * [`worker`] — the overnight encoder: one title at a time, inside a
//!   local-time window, yielding to live playback and to load.
//! * [`types`] — the queue file the predictor writes, the play log it reads,
//!   and the stable client-profile format both carry.
//! * `session_hook` (a child of [`crate::session`]) — the lookup at session
//!   start that turns a matching entry into a session with no ffmpeg and no
//!   concurrency permit.
//! * [`serve`] — the playlist a pre-encoded session hands each kind of client.
//! * [`telemetry`] — play counters and the play log.
//! * [`predict`] — which titles to encode tonight, from [`history`];
//!   [`nightly`] turns that into the queue file.
//! * [`replay`] — how often that guess would have been right; [`synth`] makes
//!   the synthetic households its tests use; [`summary`] is the totals-only
//!   form of a grade, the one that may leave the house.
//!
//! ## How a play becomes a hit
//!
//! The grant resolves a plan and the session manager builds the ffmpeg argv
//! exactly as for a live session, for start 0. The store key is the source
//! file's (path, size, mtime) plus a hash of that argv. If a complete entry
//! exists under that key it IS the output that argv would have produced, so
//! the session is created over it: same session id shape, same URLs, same
//! owner checks, same heartbeat/idle reaping — only with no encoder behind it.
//! Anything that would change the encode (other caps, a bitrate cap, a new
//! encoder, a re-grabbed file) changes the key and misses.

pub mod history;
pub mod nightly;
pub mod plan_cli;
pub mod predict;
pub mod replay;
pub mod replay_cli;
pub mod serve;
pub mod store;
pub mod summary;
pub mod synth;
pub mod telemetry;
pub mod types;
pub mod worker;

#[cfg(test)]
mod tests;

use std::path::PathBuf;
use std::sync::Arc;

pub use store::{EntryKey, SourceIdentity, Store};
pub use telemetry::{PlayLog, PlayMetrics};
pub use worker::{Worker, WorkerConfig};

use crate::plan::TranscodePlan;

/// Default disk budget when `TRANSCODER_PREENCODE_MAX_GB` is unset.
pub const DEFAULT_MAX_GB: f64 = 50.0;

/// What the session manager holds when the feature is on.
pub struct Handle {
    pub store: Arc<Store>,
    pub play_log: PlayLog,
}

impl Handle {
    pub fn new(store: Arc<Store>) -> Arc<Self> {
        let play_log = PlayLog::new(store.root());
        Arc::new(Handle { store, play_log })
    }
}

/// Everything that goes into a live session's ffmpeg argv besides where it
/// writes — what the grant resolved for one file and one client.
#[derive(Debug, Clone, Copy)]
pub struct LiveSpec<'a> {
    pub plan: &'a TranscodePlan,
    pub input: &'a str,
    pub source_codec: Option<&'a str>,
    pub source_profile: Option<&'a str>,
    pub source_odd_size: bool,
    pub source_avg_kbps: Option<u32>,
    pub client_max_kbps: Option<u32>,
    pub media_kind: &'a str,
}

/// Feature configuration, read once at boot.
#[derive(Debug, Clone)]
pub struct Config {
    /// `TRANSCODER_PREENCODE_DIR`.
    pub dir: PathBuf,
    /// `TRANSCODER_PREENCODE_MAX_GB`, in bytes.
    pub max_bytes: u64,
    pub worker: WorkerConfig,
}

impl Config {
    /// `None` when `TRANSCODER_PREENCODE_DIR` is unset or blank: feature off.
    pub fn from_env() -> Option<Config> {
        let get = |name: &str| std::env::var(name).ok();
        Self::from_lookup(&get)
    }

    /// [`Config::from_env`] over an injectable lookup (tests never touch the
    /// process environment).
    pub fn from_lookup(get: &dyn Fn(&str) -> Option<String>) -> Option<Config> {
        let dir = get("TRANSCODER_PREENCODE_DIR").filter(|s| !s.trim().is_empty())?;
        let max_gb = get("TRANSCODER_PREENCODE_MAX_GB")
            .and_then(|s| s.trim().parse::<f64>().ok())
            .filter(|g| g.is_finite() && *g >= 0.0)
            .unwrap_or(DEFAULT_MAX_GB);
        Some(Config {
            dir: PathBuf::from(dir.trim()),
            max_bytes: (max_gb * 1024.0 * 1024.0 * 1024.0) as u64,
            worker: WorkerConfig::from_lookup(get),
        })
    }
}

#[cfg(test)]
mod config_tests {
    use super::*;

    fn lookup<'a>(vars: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |name| {
            vars.iter()
                .find(|(k, _)| *k == name)
                .map(|(_, v)| v.to_string())
        }
    }

    #[test]
    fn feature_is_off_without_a_directory() {
        assert!(Config::from_lookup(&lookup(&[])).is_none());
        assert!(Config::from_lookup(&lookup(&[("TRANSCODER_PREENCODE_DIR", "  ")])).is_none());
        // The other knobs alone never switch it on.
        assert!(
            Config::from_lookup(&lookup(&[
                ("TRANSCODER_PREENCODE_WINDOW", "01:00-06:00"),
                ("TRANSCODER_PREENCODE_MAX_GB", "100"),
            ]))
            .is_none()
        );
    }

    #[test]
    fn directory_alone_serves_but_never_encodes() {
        let c = Config::from_lookup(&lookup(&[(
            "TRANSCODER_PREENCODE_DIR",
            "/scratch/preencode",
        )]))
        .unwrap();
        assert_eq!(c.dir, PathBuf::from("/scratch/preencode"));
        assert_eq!(c.max_bytes, 50 * 1024 * 1024 * 1024);
        assert!(c.worker.window.is_none(), "worker window defaults to off");
    }

    #[test]
    fn knobs_are_parsed() {
        let c = Config::from_lookup(&lookup(&[
            ("TRANSCODER_PREENCODE_DIR", "/p"),
            ("TRANSCODER_PREENCODE_MAX_GB", "1.5"),
            ("TRANSCODER_PREENCODE_WINDOW", "01:00-06:00"),
            ("TRANSCODER_PREENCODE_MAX_LOAD", "3.5"),
            ("TRANSCODER_PREENCODE_MAX_TITLES", "2"),
        ]))
        .unwrap();
        assert_eq!(c.max_bytes, 1_610_612_736);
        assert!(c.worker.window.is_some());
        assert_eq!(c.worker.max_load, 3.5);
        assert_eq!(c.worker.max_titles_per_night, 2);
    }
}
