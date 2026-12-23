//! Memory admission for optional picture comparisons only.
use std::{fs, path::Path, time::Duration};

// On the household server two captures used ~61 MiB of anonymous memory
// each at the last cgroup OOM. Leave margin per decoder plus independent
// space for the viewer, DVR, and the next burst of HLS segments.
const MIB: u64 = 1024 * 1024;
const PER_DECODER: u64 = 96 * MIB;
const RESERVE: u64 = 128 * MIB;

fn room_at(dir: &Path, workers: u64) -> bool {
    let Ok(max) = fs::read_to_string(dir.join("memory.max")) else {
        return true; // No cgroup v2 controller (including macOS).
    };
    if max.trim() == "max" {
        return true;
    }
    let Ok(limit) = max.trim().parse::<u64>() else {
        return false;
    };
    let Some(current) = fs::read_to_string(dir.join("memory.current"))
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
    else {
        return false;
    };
    let stats = fs::read_to_string(dir.join("memory.stat")).unwrap_or_default();
    let bytes = |name: &str| {
        stats
            .lines()
            .filter_map(|l| l.split_once(' '))
            .find(|(k, _)| *k == name)
            .and_then(|(_, v)| v.parse::<u64>().ok())
            .unwrap_or(0)
    };
    // Only credit clean file cache. The kernel includes tmpfs in "file".
    let reclaimable = bytes("file")
        .saturating_sub(bytes("shmem"))
        .saturating_sub(bytes("file_dirty"))
        .saturating_sub(bytes("file_writeback"));
    let available = limit.saturating_sub(current.saturating_sub(reclaimable));
    available >= RESERVE + workers * PER_DECODER
}

/// The container's cgroup v2 directory.
#[cfg(not(test))]
const CGROUP: &str = "/sys/fs/cgroup";
/// Tests run as if there were no controller: the memory limit of whatever
/// machine runs them must not decide whether a capture is admitted
/// (`room_at` has its own fixtures below).
#[cfg(test)]
const CGROUP: &str = "/nonexistent/no-cgroup-in-tests";

pub(crate) fn room_for(workers: u64) -> bool {
    room_at(Path::new(CGROUP), workers)
}

pub(super) async fn under_pressure() {
    while room_for(0) {
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    tracing::warn!("stopping optional picture check under memory pressure");
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::write;

    #[test]
    fn pressure_sheds_comparisons_before_a_viewer_loses_memory() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        // 768 MiB container. Clean disk pages can be reclaimed; HLS on
        // tmpfs, dirty writes and the process working set cannot.
        write(root.join("memory.max"), "805306368\n").unwrap();
        write(root.join("memory.current"), "786432000\n").unwrap();
        write(
            root.join("memory.stat"),
            "file 367001600\nshmem 16777216\nfile_dirty 0\nfile_writeback 0\n",
        )
        .unwrap();
        assert!(
            room_at(root, 2),
            "clean file cache discouraged a safe check"
        );
        write(
            root.join("memory.stat"),
            "file 367001600\nshmem 104857600\nfile_dirty 41943040\nfile_writeback 0\n",
        )
        .unwrap();
        assert!(!room_at(root, 2), "admitted two decoders without a reserve");
        assert!(room_at(root, 1));
        write(root.join("memory.stat"), "file 0\nshmem 0\n").unwrap();
        assert!(!room_at(root, 0), "an in-flight capture should yield");
        write(root.join("memory.current"), "unreadable").unwrap();
        assert!(!room_at(root, 1));
        write(root.join("memory.max"), "max\n").unwrap();
        assert!(room_at(root, 2));
    }
}
