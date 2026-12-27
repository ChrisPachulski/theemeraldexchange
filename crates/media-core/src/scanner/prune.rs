//! A successful walk is not proof the catalog's storage is online. NAS mounts
//! can leave readable empty directories, and a second scan may see the same
//! outage. Never age out the protection just because time has passed.

use std::path::{Path, PathBuf};

pub(super) const CONFIRM: &str = ".emerald-prune-missing";

fn confirmed(root: &Path) -> bool {
    root.join(CONFIRM)
        .symlink_metadata()
        .is_ok_and(|m| m.is_file())
}

/// Called on the blocking walker. Empty roots have no evidence of a mount.
pub(super) fn populated(root: &Path, count: usize) -> bool {
    if count != 0 || confirmed(root) {
        return true;
    }
    tracing::info!(root = %root.display(), "no media found, retaining the catalog for this root");
    false
}

/// A configured submount that was missing or empty must not get pruned via
/// a healthy parent. Hold the enclosing root for this pass in that case.
pub(super) fn protect_submounts<'a>(
    healthy: &mut Vec<PathBuf>,
    configured: impl Iterator<Item = &'a Path>,
) {
    let unavailable: Vec<_> = configured
        .filter(|root| !healthy.iter().any(|p| p == root))
        .collect();
    healthy.retain(|p| !unavailable.iter().any(|child| child.starts_with(p)));
}

/// Probe catalog paths once. An I/O error disqualifies the whole root. Hold
/// a majority loss (at least three missing) for operator confirmation, even
/// if a few other films remain on a different share below this path.
pub(super) fn missing<T>(
    roots: &[PathBuf],
    rows: impl IntoIterator<Item = (T, String)>,
    exclude: impl Fn(&Path, &Path) -> bool,
) -> Vec<T> {
    let mut by_root: Vec<_> = roots
        .iter()
        .map(|_| (0usize, Vec::new(), Vec::new(), false))
        .collect();
    let mut removed = Vec::new();
    for (key, path) in rows {
        let path = Path::new(&path);
        let Some((idx, root)) = roots
            .iter()
            .enumerate()
            .filter(|(_, r)| path.starts_with(r))
            .max_by_key(|(_, r)| r.as_os_str().len())
        else {
            continue;
        };
        let (total, absent, excluded, failed) = &mut by_root[idx];
        *total += 1;
        match path.try_exists() {
            Err(error) => {
                tracing::warn!(%error, root = %root.display(), "cannot confirm file absence, skipping prune");
                *failed = true;
            }
            Ok(false) => absent.push(key),
            Ok(true) if exclude(path, root) => excluded.push(key),
            Ok(true) => {}
        }
    }
    for (root, (total, absent, excluded, failed)) in roots.iter().zip(by_root) {
        if failed {
            continue;
        }
        removed.extend(excluded);
        if absent.is_empty() {
            continue;
        }
        // The share can vanish between enumeration and reconciliation. An
        // unindexable or loose file must not count as a surviving title.
        if (absent.len() == total || (absent.len() >= 3 && absent.len() > total / 2))
            && !confirmed(root)
        {
            tracing::warn!(root = %root.display(), missing = absent.len(), total,
                "most media disappeared, retaining the catalog until storage returns or cleanup is confirmed");
            continue;
        }
        removed.extend(absent);
    }
    removed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outages_are_isolated_per_root_and_explicit_cleanup_is_local() {
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        let roots = [a.path().to_owned(), b.path().to_owned()];
        for r in &roots {
            std::fs::write(r.join("present"), "x").unwrap();
        }
        let catalog = [
            ("present", 0),
            ("one", 0),
            ("two", 0),
            ("three", 0),
            ("present", 1),
            ("gone", 1),
        ];
        let scan = || {
            missing(
                &roots,
                catalog.iter().enumerate().map(|(i, (name, root))| {
                    (i, roots[*root].join(name).to_str().unwrap().to_owned())
                }),
                |_, _| false,
            )
        };
        assert_eq!(scan(), [5]);
        std::fs::write(a.path().join(CONFIRM), "").unwrap();
        assert_eq!(scan(), [1, 2, 3, 5]);
        let mut eligible = roots.to_vec();
        let child = a.path().join("movies");
        protect_submounts(&mut eligible, [a.path(), &child, b.path()].into_iter());
        assert_eq!(eligible, [b.path()]);
    }

    #[test]
    fn an_empty_directory_gets_no_automatic_prune_permission() {
        let d = tempfile::tempdir().unwrap();
        assert!(!populated(d.path(), 0));
        assert!(populated(d.path(), 1));
        std::fs::write(d.path().join(CONFIRM), "").unwrap();
        assert!(populated(d.path(), 0));
    }
}
