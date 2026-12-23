//! Where media bytes live. Keys are built ONLY from a `TenantId`, a
//! server-generated video id and an allow-listed file name, so a key always
//! starts with its tenant's prefix and can never be steered by a client.
//!
//! [`MediaStore`] is the seam for an S3-compatible bucket behind a CDN:
//! `put_file`/`put_bytes`/`open`/`delete_prefix`/`size_prefix` map onto
//! PutObject/GetObject(Range)/DeleteObjects/ListObjectsV2. [`LocalStore`] is
//! the disk implementation used today.

use crate::entitlements::BoxFut;
use crate::ids::{TenantId, is_safe_id};
use std::io;
use std::path::{Path, PathBuf};
use tokio::io::{AsyncRead, AsyncSeekExt};

/// A validated relative file inside a packaged video: `master.m3u8`,
/// `v<N>/index.m3u8`, `v<N>/init_<N>.mp4` or `v<N>/seg_<NNNNN>.m4s`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HlsPath(String);

impl HlsPath {
    pub fn parse(s: &str) -> Option<HlsPath> {
        if s == "master.m3u8" {
            return Some(HlsPath(s.to_string()));
        }
        let (dir, file) = s.split_once('/')?;
        let n = dir.strip_prefix('v')?;
        if n.len() != 1 || !n.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let ok = file == "index.m3u8"
            || file
                .strip_prefix("init_")
                .and_then(|r| r.strip_suffix(".mp4"))
                .is_some_and(|d| d.len() == 1 && d.bytes().all(|b| b.is_ascii_digit()))
            || file
                .strip_prefix("seg_")
                .and_then(|r| r.strip_suffix(".m4s"))
                .is_some_and(|d| d.len() == 5 && d.bytes().all(|b| b.is_ascii_digit()));
        ok.then(|| HlsPath(s.to_string()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn content_type(&self) -> &'static str {
        if self.0.ends_with(".m3u8") {
            "application/vnd.apple.mpegurl"
        } else if self.0.ends_with(".mp4") {
            "video/mp4"
        } else {
            "video/iso.segment"
        }
    }

    pub fn is_playlist(&self) -> bool {
        self.0.ends_with(".m3u8")
    }
}

/// A storage key. Always `t/<tenant>/...`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MediaKey(String);

impl MediaKey {
    fn video(tenant: &TenantId, video_id: &str, tail: &str) -> Option<MediaKey> {
        (is_safe_id(tenant.as_str()) && is_safe_id(video_id))
            .then(|| MediaKey(format!("t/{}/v/{}/{}", tenant.as_str(), video_id, tail)))
    }

    pub fn source(tenant: &TenantId, video_id: &str) -> Option<MediaKey> {
        Self::video(tenant, video_id, "source")
    }

    pub fn hls(tenant: &TenantId, video_id: &str, path: &HlsPath) -> Option<MediaKey> {
        Self::video(tenant, video_id, &format!("hls/{}", path.as_str()))
    }

    pub fn thumb(tenant: &TenantId, video_id: &str) -> Option<MediaKey> {
        Self::video(tenant, video_id, "thumb.jpg")
    }

    pub fn logo(tenant: &TenantId) -> Option<MediaKey> {
        is_safe_id(tenant.as_str()).then(|| MediaKey(format!("t/{}/logo", tenant.as_str())))
    }

    /// Everything stored for one video (for deletion and storage metering).
    pub fn video_prefix(tenant: &TenantId, video_id: &str) -> Option<MediaKey> {
        (is_safe_id(tenant.as_str()) && is_safe_id(video_id))
            .then(|| MediaKey(format!("t/{}/v/{}", tenant.as_str(), video_id)))
    }

    /// Only the packaged output of one video.
    pub fn hls_prefix(tenant: &TenantId, video_id: &str) -> Option<MediaKey> {
        Self::video(tenant, video_id, "hls")
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

pub struct StoredObject {
    /// Full size of the object.
    pub total_len: u64,
    /// Bytes this reader will yield (the range, or everything).
    pub len: u64,
    pub reader: Pin<Box<dyn AsyncRead + Send>>,
}

use std::pin::Pin;

pub trait MediaStore: Send + Sync + 'static {
    /// Move/upload a finished local file to `key`.
    fn put_file<'a>(&'a self, key: &'a MediaKey, local: &'a Path) -> BoxFut<'a, io::Result<u64>>;
    fn put_bytes<'a>(&'a self, key: &'a MediaKey, bytes: &'a [u8]) -> BoxFut<'a, io::Result<()>>;
    /// Open for reading; `range` is `(start, inclusive end)`. `None` if absent.
    fn open<'a>(
        &'a self,
        key: &'a MediaKey,
        range: Option<(u64, Option<u64>)>,
    ) -> BoxFut<'a, io::Result<Option<StoredObject>>>;
    fn delete_prefix<'a>(&'a self, prefix: &'a MediaKey) -> BoxFut<'a, io::Result<()>>;
    /// Total bytes under a prefix.
    fn size_prefix<'a>(&'a self, prefix: &'a MediaKey) -> BoxFut<'a, io::Result<u64>>;
    /// A path ffmpeg can read directly, when the store is a local disk. An
    /// object store returns `None` and the packager downloads the source first.
    fn local_path(&self, key: &MediaKey) -> Option<PathBuf>;
}

pub struct LocalStore {
    root: PathBuf,
}

impl LocalStore {
    pub fn new(root: PathBuf) -> io::Result<LocalStore> {
        std::fs::create_dir_all(&root)?;
        Ok(LocalStore {
            root: root.canonicalize()?,
        })
    }

    /// Keys contain only validated components, but check again here: no key
    /// may resolve outside the root.
    fn path(&self, key: &MediaKey) -> io::Result<PathBuf> {
        let rel = Path::new(key.as_str());
        let clean = rel
            .components()
            .all(|c| matches!(c, std::path::Component::Normal(_)));
        if !clean || !key.as_str().starts_with("t/") {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "bad media key"));
        }
        Ok(self.root.join(rel))
    }
}

fn dir_size(path: &Path) -> u64 {
    let Ok(rd) = std::fs::read_dir(path) else {
        return std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    };
    rd.filter_map(Result::ok)
        .map(|e| {
            let p = e.path();
            if p.is_dir() {
                dir_size(&p)
            } else {
                e.metadata().map(|m| m.len()).unwrap_or(0)
            }
        })
        .sum()
}

impl MediaStore for LocalStore {
    fn put_file<'a>(&'a self, key: &'a MediaKey, local: &'a Path) -> BoxFut<'a, io::Result<u64>> {
        Box::pin(async move {
            let dest = self.path(key)?;
            if let Some(parent) = dest.parent() {
                tokio::fs::create_dir_all(parent).await?;
            }
            if tokio::fs::rename(local, &dest).await.is_err() {
                tokio::fs::copy(local, &dest).await?;
                let _ = tokio::fs::remove_file(local).await;
            }
            Ok(tokio::fs::metadata(&dest).await?.len())
        })
    }

    fn put_bytes<'a>(&'a self, key: &'a MediaKey, bytes: &'a [u8]) -> BoxFut<'a, io::Result<()>> {
        Box::pin(async move {
            let dest = self.path(key)?;
            if let Some(parent) = dest.parent() {
                tokio::fs::create_dir_all(parent).await?;
            }
            tokio::fs::write(&dest, bytes).await
        })
    }

    fn open<'a>(
        &'a self,
        key: &'a MediaKey,
        range: Option<(u64, Option<u64>)>,
    ) -> BoxFut<'a, io::Result<Option<StoredObject>>> {
        Box::pin(async move {
            let path = self.path(key)?;
            let mut file = match tokio::fs::File::open(&path).await {
                Ok(f) => f,
                Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
                Err(e) => return Err(e),
            };
            let meta = file.metadata().await?;
            if !meta.is_file() {
                return Ok(None);
            }
            let total = meta.len();
            let (start, len) = match range {
                Some((s, e)) if s < total => {
                    let end = e.unwrap_or(total - 1).min(total - 1);
                    (s, end.saturating_sub(s) + 1)
                }
                Some(_) => (0, 0),
                None => (0, total),
            };
            if start > 0 {
                file.seek(io::SeekFrom::Start(start)).await?;
            }
            Ok(Some(StoredObject {
                total_len: total,
                len,
                reader: Box::pin(tokio::io::AsyncReadExt::take(file, len)),
            }))
        })
    }

    fn delete_prefix<'a>(&'a self, prefix: &'a MediaKey) -> BoxFut<'a, io::Result<()>> {
        Box::pin(async move {
            let path = self.path(prefix)?;
            match tokio::fs::remove_dir_all(&path).await {
                Ok(()) => Ok(()),
                Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
                Err(_) => match tokio::fs::remove_file(&path).await {
                    Ok(()) => Ok(()),
                    Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
                    Err(e) => Err(e),
                },
            }
        })
    }

    fn size_prefix<'a>(&'a self, prefix: &'a MediaKey) -> BoxFut<'a, io::Result<u64>> {
        Box::pin(async move {
            let path = self.path(prefix)?;
            tokio::task::spawn_blocking(move || dir_size(&path))
                .await
                .map_err(io::Error::other)
        })
    }

    fn local_path(&self, key: &MediaKey) -> Option<PathBuf> {
        self.path(key).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hls_path_allow_list() {
        for ok in [
            "master.m3u8",
            "v0/index.m3u8",
            "v3/init_3.mp4",
            "v1/seg_00042.m4s",
        ] {
            assert!(HlsPath::parse(ok).is_some(), "{ok}");
        }
        for bad in [
            "",
            "..",
            "../master.m3u8",
            "v0/../../source",
            "v0/..%2f..%2fsource",
            "/etc/passwd",
            "v0//index.m3u8",
            "v0/index.m3u8\0",
            "v0/seg_1.m4s",
            "v0/seg_000001.m4s",
            "v10/index.m3u8",
            "source",
            "thumb.jpg",
            "v0\\index.m3u8",
            "V0/index.m3u8",
            "v0/index.m3u8/",
            "master.m3u8?x",
        ] {
            assert!(HlsPath::parse(bad).is_none(), "{bad:?}");
        }
    }
}
