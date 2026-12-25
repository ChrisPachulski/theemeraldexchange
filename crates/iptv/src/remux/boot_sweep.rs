//! Boot sweep of the remux temp dir. A session's directory is removed by its
//! own supervisor, so a process that dies without running it (SIGKILL, OOM,
//! power loss) leaves the directory behind, and outside a container also the
//! ffmpeg that keeps writing into it and keeps its provider connection. The
//! next boot removes both, before anything can tune.
//!
//! Only directories named like a session are touched, and only processes
//! whose working directory is one of them (each session's ffmpeg runs in its
//! own), so a temp dir pointed at a shared place loses nothing else.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use super::Remux;

/// Passes over the temp dir before giving up on what is left.
const ATTEMPTS: u32 = 10;
const RETRY_EVERY: Duration = Duration::from_millis(200);
/// How long a SIGKILLed orphan gets to leave its directory before removal.
const EXIT_WAIT: Duration = Duration::from_secs(1);

/// What one boot sweep did.
#[derive(Debug, Default, PartialEq)]
pub struct Swept {
    /// Session directories removed.
    pub removed: usize,
    /// Orphaned processes killed.
    pub killed: usize,
    /// Session directories still there after every attempt.
    pub left: Vec<PathBuf>,
}

/// The directory name of a session: `remux_<channel>_<viewer>_<unix ms>`, and
/// for a tuner session the same with `-<n>` after the time.
pub(super) fn session_dir_name(session_id: &str) -> String {
    session_id.replace([':', '/'], "_")
}

/// The directory name of an encoder waiting for a session: `spare_<n>`.
pub(super) fn spare_dir_name(n: u64) -> String {
    format!("spare_{n}")
}

fn is_session_dir_name(name: &str) -> bool {
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    if let Some(n) = name.strip_prefix("spare_") {
        return digits(n);
    }
    name.strip_prefix("remux_")
        .and_then(|rest| rest.rsplit_once('_'))
        .is_some_and(|(_, at)| {
            let (ms, n) = at.split_once('-').unwrap_or((at, "0"));
            digits(ms) && digits(n)
        })
}

/// Real directories (never a symlink) under `root` named like a session.
fn session_dirs(root: &Path) -> Vec<PathBuf> {
    let Ok(rd) = std::fs::read_dir(root) else {
        return Vec::new();
    };
    rd.flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .filter(|e| e.file_name().to_str().is_some_and(is_session_dir_name))
        .map(|e| e.path())
        .collect()
}

/// Processes other than this one whose working directory is one of `dirs`.
#[cfg(target_os = "linux")]
fn processes_in(dirs: &[PathBuf]) -> Vec<i32> {
    let me = std::process::id() as i32;
    let Ok(rd) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    rd.flatten()
        .filter_map(|e| e.file_name().to_str()?.parse::<i32>().ok())
        .filter(|pid| *pid != me)
        .filter(|pid| {
            // Unreadable for a process that is gone, a zombie or another user's.
            std::fs::read_link(format!("/proc/{pid}/cwd")).is_ok_and(|cwd| dirs.contains(&cwd))
        })
        .collect()
}

#[cfg(not(target_os = "linux"))]
fn processes_in(_: &[PathBuf]) -> Vec<i32> {
    Vec::new()
}

/// SIGKILL: its output is about to be deleted, there is nothing to finish.
fn kill(pid: i32) {
    #[cfg(unix)]
    // SAFETY: kill(2) takes no pointers. The pid was just read from /proc as
    // a process running inside a dead session's directory.
    unsafe {
        libc::kill(pid, libc::SIGKILL);
    }
    #[cfg(not(unix))]
    let _ = pid;
}

/// One blocking sweep of `root`; a missing root (first boot) is nothing to do.
pub fn sweep(root: &Path) -> Swept {
    let mut out = Swept::default();
    // /proc reports resolved paths.
    let Ok(root) = root.canonicalize() else {
        return out;
    };
    let mut killed: HashSet<i32> = HashSet::new();
    let mut errors: Vec<(PathBuf, std::io::Error)> = Vec::new();
    for attempt in 0..ATTEMPTS {
        let dirs = session_dirs(&root);
        if dirs.is_empty() {
            return out;
        }
        if attempt > 0 {
            std::thread::sleep(RETRY_EVERY);
        }
        // Writers first: a directory cannot be emptied under an ffmpeg that
        // is still adding segments to it.
        let pids = processes_in(&dirs);
        for pid in &pids {
            kill(*pid);
            killed.insert(*pid);
        }
        let exit_by = std::time::Instant::now() + EXIT_WAIT;
        while !pids.is_empty()
            && !processes_in(&dirs).is_empty()
            && std::time::Instant::now() < exit_by
        {
            std::thread::sleep(Duration::from_millis(20));
        }
        out.killed = killed.len();
        errors.clear();
        for dir in dirs {
            match std::fs::remove_dir_all(&dir) {
                Ok(()) => out.removed += 1,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => errors.push((dir, e)),
            }
        }
    }
    for (dir, error) in errors {
        if dir.exists() {
            tracing::warn!(path = %dir.display(), %error, "remux boot sweep: could not remove a dead session's dir");
            out.left.push(dir);
        }
    }
    out
}

impl Remux {
    /// Remove what a previous process left in the temp dir. Call once at
    /// boot, before the first session can start: every session dir found then
    /// belongs to a dead process.
    pub async fn sweep_stale(&self) -> Swept {
        let root = self.0.tmp_dir.clone();
        let swept = tokio::task::spawn_blocking(move || sweep(&root))
            .await
            .unwrap_or_default();
        if swept != Swept::default() {
            tracing::info!(
                removed = swept.removed,
                orphans_killed = swept.killed,
                left = swept.left.len(),
                "remux boot sweep: cleared a previous process's session dirs"
            );
        }
        swept
    }
}

#[cfg(test)]
mod tests;
