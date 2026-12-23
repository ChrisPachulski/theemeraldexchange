//! Where manifests and artifacts come from: `https://`, `http://`, `file://`
//! or a plain path. Integrity never depends on the transport — the manifest is
//! signature-checked and every artifact is hash-checked against it.

use std::fs::File;
use std::io::{Read, Write};
use std::path::Path;
use std::time::Duration;

use emerald_fetch::{InternalFetcher, PublicFetcher, Response, Url, check_public_url};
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

/// The default source: HTTP(S) through the shared fetcher, local files directly.
pub struct UrlSource {
    rt: tokio::runtime::Runtime,
    timeout: Duration,
}

impl UrlSource {
    /// `timeout` bounds the answer and every wait for more of the body.
    pub fn new(timeout: Duration) -> Self {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("an I/O runtime for the updater's requests");
        Self { rt, timeout }
    }

    /// The release list is on the internet; a health check or a household's own
    /// mirror is not, and may then answer for itself only.
    fn get(&self, url: &str) -> std::result::Result<Response, String> {
        let public = Url::parse(url).is_ok_and(|u| check_public_url(&u).is_ok());
        let request = if public {
            PublicFetcher::builder()
                .connect_timeout(self.timeout)
                .build()
                .map(|f| f.get(url))
        } else {
            InternalFetcher::builder()
                .connect_timeout(self.timeout)
                .origin(url)
                .build()
                .map(|f| f.get(url))
        }
        .map_err(|e| e.to_string())?;
        let answer = self
            .rt
            .block_on(async { tokio::time::timeout(self.timeout, request.send()).await })
            .map_err(|_| "no answer in time".to_string())?
            .map_err(|e| e.to_string())?;
        if !answer.status().is_success() {
            return Err(format!("HTTP {}", answer.status()));
        }
        Ok(answer)
    }
}

impl Default for UrlSource {
    fn default() -> Self {
        Self::new(Duration::from_secs(30))
    }
}

/// A response body as a blocking reader.
struct Body<'a> {
    source: &'a UrlSource,
    answer: Response,
    chunk: Vec<u8>,
    at: usize,
}

impl Read for Body<'_> {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        while self.at == self.chunk.len() {
            let (limit, answer) = (self.source.timeout, &mut self.answer);
            let next = self
                .source
                .rt
                .block_on(async { tokio::time::timeout(limit, answer.chunk()).await })
                .map_err(|_| std::io::Error::from(std::io::ErrorKind::TimedOut))?
                .map_err(std::io::Error::other)?;
            let Some(next) = next else { return Ok(0) };
            self.chunk = next.to_vec();
            self.at = 0;
        }
        let n = out.len().min(self.chunk.len() - self.at);
        out[..n].copy_from_slice(&self.chunk[self.at..self.at + n]);
        self.at += n;
        Ok(n)
    }
}

impl Source for UrlSource {
    fn open(&self, url: &str) -> Result<Box<dyn Read + Send + '_>> {
        if url.starts_with("http://") || url.starts_with("https://") {
            let answer = self
                .get(url)
                .map_err(|e| Error::Fetch(format!("{url}: {e}")))?;
            return Ok(Box::new(Body {
                source: self,
                answer,
                chunk: Vec::new(),
                at: 0,
            }));
        }
        let path = url.strip_prefix("file://").unwrap_or(url);
        let f = File::open(path).map_err(|e| Error::Fetch(format!("{url}: {e}")))?;
        Ok(Box::new(f))
    }
}
