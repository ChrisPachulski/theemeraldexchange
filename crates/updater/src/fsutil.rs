//! Durable file primitives. Everything the updater changes on disk goes
//! through "write a temp file, fsync it, rename over the target, fsync the
//! directory", so a reader (or a reboot) only ever sees the old or the new
//! file — never a torn one.

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use ring::digest::{Context, SHA256};

use crate::error::{Error, Result};
use crate::failpoint::FailPoints;
use crate::manifest::hex;

pub fn fsync_dir(dir: &Path) -> Result<()> {
    // Directories cannot be opened for fsync on every platform; where they
    // can (Linux, macOS) this makes the rename itself durable.
    if let Ok(d) = File::open(dir) {
        let _ = d.sync_all();
    }
    Ok(())
}

fn tmp_sibling(path: &Path, tag: &str) -> PathBuf {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    path.with_file_name(format!(".{name}.{tag}.tmp"))
}

/// Atomically replaces `path` with `bytes`.
pub fn write_atomic(
    path: &Path,
    bytes: &[u8],
    mode: Option<u32>,
    fp: &FailPoints,
    label: &str,
) -> Result<()> {
    let tmp = tmp_sibling(path, "w");
    {
        let mut f = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&tmp)
            .map_err(|e| Error::io(format!("create {}", tmp.display()), e))?;
        f.write_all(bytes)
            .map_err(|e| Error::io(format!("write {}", tmp.display()), e))?;
        set_mode(&f, mode)?;
        if path.exists() {
            same_owner(path, &tmp);
        }
        f.sync_all()
            .map_err(|e| Error::io(format!("fsync {}", tmp.display()), e))?;
    }
    fp.hit(&format!("{label}:tmp-written"))?;
    fs::rename(&tmp, path)
        .map_err(|e| Error::io(format!("rename {} -> {}", tmp.display(), path.display()), e))?;
    if let Some(dir) = path.parent() {
        fsync_dir(dir)?;
    }
    fp.hit(&format!("{label}:renamed"))?;
    Ok(())
}

/// Atomically replaces `dst` with a durable copy of `src` (`src` is kept).
pub fn copy_atomic(
    src: &Path,
    dst: &Path,
    mode: Option<u32>,
    fp: &FailPoints,
    label: &str,
) -> Result<()> {
    let tmp = tmp_sibling(dst, "c");
    {
        let mut input =
            File::open(src).map_err(|e| Error::io(format!("open {}", src.display()), e))?;
        let mut out = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&tmp)
            .map_err(|e| Error::io(format!("create {}", tmp.display()), e))?;
        std::io::copy(&mut input, &mut out)
            .map_err(|e| Error::io(format!("copy to {}", tmp.display()), e))?;
        set_mode(&out, mode)?;
        if dst.exists() {
            same_owner(dst, &tmp);
        }
        out.sync_all()
            .map_err(|e| Error::io(format!("fsync {}", tmp.display()), e))?;
    }
    fp.hit(&format!("{label}:tmp-written"))?;
    fs::rename(&tmp, dst)
        .map_err(|e| Error::io(format!("rename {} -> {}", tmp.display(), dst.display()), e))?;
    if let Some(dir) = dst.parent() {
        fsync_dir(dir)?;
    }
    fp.hit(&format!("{label}:renamed"))?;
    Ok(())
}

/// Atomic move within one filesystem.
pub fn rename_durable(src: &Path, dst: &Path) -> Result<()> {
    fs::rename(src, dst)
        .map_err(|e| Error::io(format!("rename {} -> {}", src.display(), dst.display()), e))?;
    if let Some(dir) = dst.parent() {
        fsync_dir(dir)?;
    }
    Ok(())
}

/// Gives `path` the owner of `like`. Best effort: without the right to, the
/// file simply belongs to whoever runs this.
pub fn same_owner(like: &Path, path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, chown};
        if let (Ok(want), Ok(have)) = (fs::metadata(like), fs::metadata(path))
            && (want.uid(), want.gid()) != (have.uid(), have.gid())
        {
            let _ = chown(path, Some(want.uid()), Some(want.gid()));
        }
    }
    #[cfg(not(unix))]
    let _ = (like, path);
}

#[cfg(unix)]
fn set_mode(f: &File, mode: Option<u32>) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    if let Some(m) = mode {
        f.set_permissions(fs::Permissions::from_mode(m))
            .map_err(|e| Error::io("chmod", e))?;
    }
    Ok(())
}
#[cfg(not(unix))]
fn set_mode(_f: &File, _mode: Option<u32>) -> Result<()> {
    Ok(())
}

/// SHA-256 of a file, `None` when it does not exist.
pub fn file_sha256(path: &Path) -> Result<Option<String>> {
    let mut f = match File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(Error::io(format!("open {}", path.display()), e)),
    };
    let mut ctx = Context::new(&SHA256);
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = f
            .read(&mut buf)
            .map_err(|e| Error::io(format!("read {}", path.display()), e))?;
        if n == 0 {
            break;
        }
        ctx.update(&buf[..n]);
    }
    Ok(Some(hex(ctx.finish().as_ref())))
}

pub fn remove_if_exists(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(Error::io(format!("remove {}", path.display()), e)),
    }
}
