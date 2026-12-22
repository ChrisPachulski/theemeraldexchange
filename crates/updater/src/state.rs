//! The updater's journal: one small JSON file, replaced atomically.
//!
//! It records what is installed, what the anti-rollback floor is, which
//! versions were tried and sent back, and — while an update is in flight —
//! exactly how far it got, so a process killed at any instant can be finished
//! or undone by the next run.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};
use crate::failpoint::FailPoints;
use crate::fsutil;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Installed {
    pub version: String,
    /// SHA-256 of the live artifact (the binary, or the compose file).
    #[serde(default)]
    pub sha256: Option<String>,
}

/// Highest signed manifest ever accepted. A manifest below it is a replay.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Floor {
    pub version: String,
    pub released_at: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Skipped {
    pub version: String,
    pub reason: String,
    pub at: u64,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    /// Artifact verified; driver is preparing it. Nothing live has changed.
    Staging,
    /// The switch may or may not have happened.
    Switching,
    /// New version is live; waiting for health until `deadline_unix_ms`.
    Verifying,
    /// Health never came back; restoring the previous version.
    RollingBack,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Pending {
    pub version: String,
    pub released_at: u64,
    /// Digest of the live artifact before the switch (`None`: fresh install).
    pub from_sha256: Option<String>,
    /// Digest of the artifact being switched to.
    pub to_sha256: String,
    pub phase: Phase,
    #[serde(default)]
    pub deadline_unix_ms: Option<u64>,
    #[serde(default)]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct State {
    #[serde(default)]
    pub current: Option<Installed>,
    #[serde(default)]
    pub previous: Option<Installed>,
    #[serde(default)]
    pub floor: Option<Floor>,
    #[serde(default)]
    pub skipped: Vec<Skipped>,
    #[serde(default)]
    pub pending: Option<Pending>,
    #[serde(default)]
    pub last_check_at: Option<u64>,
    #[serde(default)]
    pub last_error: Option<String>,
}

impl State {
    pub fn is_skipped(&self, version: &str) -> bool {
        self.skipped.iter().any(|s| s.version == version)
    }
}

pub struct StateStore {
    path: PathBuf,
}

impl StateStore {
    pub fn new(state_dir: &Path) -> Self {
        Self {
            path: state_dir.join("state.json"),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// A missing journal is a fresh install. An unreadable one is an error:
    /// silently resetting it would also reset the anti-rollback floor.
    pub fn load(&self) -> Result<State> {
        match std::fs::read(&self.path) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map_err(|e| Error::State(format!("{} is not valid: {e}", self.path.display()))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(State::default()),
            Err(e) => Err(Error::io(format!("read {}", self.path.display()), e)),
        }
    }

    pub fn save(&self, state: &State, fp: &FailPoints, label: &str) -> Result<()> {
        let bytes = serde_json::to_vec_pretty(state).map_err(|e| Error::State(e.to_string()))?;
        fsutil::write_atomic(
            &self.path,
            &bytes,
            Some(0o600),
            fp,
            &format!("state[{label}]"),
        )
    }
}
