//! Where manifests and artifacts come from: `https://`, `http://`, `file://`
//! or a plain path. Integrity never depends on the transport — the manifest is
//! signature-checked and every artifact is hash-checked against it.

use std::fs::File;
use std::io::{Read, Write};
use std::path::Path;
use std::time::Duration;

use ring::digest::{Context, SHA256};

use crate::error::{Error, Result};
use crate::manifest::hex;

pub trait Source: Send + Sync {
    /// Opens `url` for reading.
    fn open(&self, url: &str) -> Result<Box<dyn Read + Send + '_>>;

    /// Reads at most `max` bytes; more is an error, never a truncation.
    fn fetch(&self, url: &str, max: u64) -> Result<Vec<u8>> {
        let mut r = self.open(url)?.take(max + 1);
        let mut buf = Vec::new();
        r.read_to_end(&mut buf)
            .map_err(|e| Error::Fetch(format!("{url}: {e}")))?;
        if buf.len() as u64 > max {
            return Err(Error::Fetch(format!(
                "{url}: larger than the {max}-byte limit"
            )));
        }
        Ok(buf)
    }

    /// Streams `url` into `dest` (created/truncated, fsynced), reading at most
    /// `max` bytes. Returns `(size, sha256-hex)` of what was written.
    fn download(&self, url: &str, dest: &Path, max: u64) -> Result<(u64, String)> {
        let mut r = self.open(url)?.take(max + 1);
        let mut f =
            File::create(dest).map_err(|e| Error::io(format!("create {}", dest.display()), e))?;
        let mut ctx = Context::new(&SHA256);
        let mut total = 0u64;
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            let n = r
                .read(&mut buf)
                .map_err(|e| Error::Fetch(format!("{url}: {e}")))?;
            if n == 0 {
                break;
            }
            total += n as u64;
            if total > max {
                return Err(Error::Tampered(format!(
                    "{url}: larger than the {max} bytes the manifest declares"
                )));
            }
            ctx.update(&buf[..n]);
            f.write_all(&buf[..n])
                .map_err(|e| Error::io(format!("write {}", dest.display()), e))?;
        }
        f.sync_all()
            .map_err(|e| Error::io(format!("fsync {}", dest.display()), e))?;
        Ok((total, hex(ctx.finish().as_ref())))
    }
}

/// The default source: HTTP(S) through `ureq`, local files directly.
pub struct UrlSource {
    agent: ureq::Agent,
}

impl UrlSource {
    pub fn new(timeout: Duration) -> Self {
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .timeout_connect(Some(timeout))
            .timeout_recv_response(Some(timeout))
            .build()
            .into();
        Self { agent }
    }
}

impl Default for UrlSource {
    fn default() -> Self {
        Self::new(Duration::from_secs(30))
    }
}

impl Source for UrlSource {
    fn open(&self, url: &str) -> Result<Box<dyn Read + Send + '_>> {
        if url.starts_with("http://") || url.starts_with("https://") {
            let resp = self
                .agent
                .get(url)
                .call()
                .map_err(|e| Error::Fetch(format!("{url}: {e}")))?;
            return Ok(Box::new(resp.into_body().into_reader()));
        }
        let path = url.strip_prefix("file://").unwrap_or(url);
        let f = File::open(path).map_err(|e| Error::Fetch(format!("{url}: {e}")))?;
        Ok(Box::new(f))
    }
}
