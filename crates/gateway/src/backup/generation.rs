//! Stage on the backup filesystem so the one directory rename publishes
//! the entire generation. Old flat DB snapshots and IPTV backups are never
//! treated as gateway generations.

use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use sha2::{Digest, Sha256};

use super::Inventory;

pub(super) const MANIFEST: &str = "gateway-v1.json";
pub(super) const JSON: [&str; 4] = [
    "user-policies.json",
    "user-watchlist.json",
    "user-feedback.json",
    "rejections.json",
];

pub(super) struct Staging(pub PathBuf);

impl Staging {
    pub fn create(root: &Path) -> io::Result<Self> {
        let mut dir = fs::DirBuilder::new();
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut dir, 0o700);
        dir.recursive(true).create(root)?;
        let path = root.join(format!(".gateway-{}.tmp", uuid::Uuid::new_v4()));
        dir.recursive(false).create(&path)?;
        Ok(Self(path))
    }

    pub fn publish(self, dest: &Path) -> io::Result<()> {
        let files = contents(&self.0, true)?;
        for path in files {
            // VACUUM INTO chooses SQLite's own file mode. It cannot expose a
            // file outside our private directory, even before this chmod.
            let file = fs::OpenOptions::new().read(true).write(true).open(path)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                file.set_permissions(fs::Permissions::from_mode(0o600))?;
            }
            file.sync_all()?;
        }
        #[cfg(unix)]
        fs::File::open(&self.0)?.sync_all()?;
        if dest.try_exists()? {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "recovery set already exists",
            ));
        }
        fs::rename(&self.0, dest)?;
        #[cfg(unix)]
        fs::File::open(dest.parent().unwrap())?.sync_all()?;
        Ok(())
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        // No-op after publication. Only our new, private temp directory
        // can be removed, including on task cancellation.
        let _ = fs::remove_dir_all(&self.0);
    }
}

pub(super) fn name(now: DateTime<Utc>) -> String {
    format!("gateway-{}", media_core::backup::stamp(now))
}

/// Require an exact inventory. Never use paths supplied by a manifest to
/// delete files, and leave a directory with any unrelated contents alone.
fn contents(dir: &Path, verify: bool) -> io::Result<Vec<PathBuf>> {
    let invalid = || io::Error::other("unexpected gateway backup contents");
    let manifest: Inventory = serde_json::from_slice(&fs::read(dir.join(MANIFEST))?)?;
    let hashes = manifest.json_sha256.ok_or_else(invalid)?;
    let mut expected = BTreeSet::from(JSON);
    if !hashes
        .keys()
        .map(String::as_str)
        .eq(expected.iter().copied())
    {
        return Err(invalid());
    }
    expected.extend(["server.db", MANIFEST]);
    if manifest.media {
        expected.insert("media.db");
    }
    if manifest.exchange {
        expected.insert("exchange.db");
    }
    let mut paths = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_str().ok_or_else(invalid)?;
        if !entry.file_type()?.is_file() || !expected.remove(name) {
            return Err(invalid());
        }
        if verify
            && let Some(hash) = hashes.get(name)
            && format!("{:x}", Sha256::digest(fs::read(entry.path())?)) != *hash
        {
            return Err(io::Error::other(format!(
                "backup checksum mismatch for {name}"
            )));
        }
        paths.push(entry.path());
    }
    if !expected.is_empty() {
        return Err(invalid());
    }
    Ok(paths)
}

pub(super) fn prune(root: &Path, keep: usize, now: DateTime<Utc>) -> io::Result<()> {
    let mut sets = Vec::new();
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let filename = entry.file_name();
        let Some(stamp) = filename.to_str().and_then(|n| n.strip_prefix("gateway-")) else {
            continue;
        };
        let Ok(date) = chrono::NaiveDateTime::parse_from_str(stamp, "%Y-%m-%dT%H-%M-%S-%3fZ")
        else {
            continue;
        };
        // A clock rollback must not remove the generation just published.
        if !entry.file_type()?.is_dir()
            || date.and_utc() > now
            || filename != name(date.and_utc()).as_str()
        {
            continue;
        }
        if let Ok(files) = contents(&entry.path(), false) {
            sets.push((entry.path(), files));
        }
    }
    sets.sort();
    for (set, files) in &sets[..sets.len().saturating_sub(keep.max(1))] {
        for path in files {
            fs::remove_file(path)?;
        }
        fs::remove_dir(set)?;
    }
    Ok(())
}
