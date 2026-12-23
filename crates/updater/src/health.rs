//! "Did the new version come back?" — asked repeatedly until a deadline.
//!
//! A probe is told which version is expected to be serving. Answering "the
//! process is up" is not enough: a stack that is healthy but still running the
//! PREVIOUS build must not pass (that exact confusion once reported a deploy
//! as done while the old code kept serving).

use std::time::Duration;

use crate::manifest::Version;
use crate::source::{Source, UrlSource};

pub trait HealthCheck: Send + Sync {
    /// One probe. `expected` is the version that was just switched to.
    fn healthy(&self, expected: &Version) -> bool;
}

impl<F> HealthCheck for F
where
    F: Fn(&Version) -> bool + Send + Sync,
{
    fn healthy(&self, expected: &Version) -> bool {
        self(expected)
    }
}

/// HTTP probe: `health_url` must answer 2xx and, when `version_url` is set,
/// its body must mention the expected version.
pub struct HttpHealth {
    pub health_url: String,
    pub version_url: Option<String>,
    source: UrlSource,
}

impl HttpHealth {
    pub fn new(health_url: impl Into<String>, version_url: Option<String>) -> Self {
        Self {
            health_url: health_url.into(),
            version_url,
            source: UrlSource::new(Duration::from_secs(5)),
        }
    }
}

impl HealthCheck for HttpHealth {
    fn healthy(&self, expected: &Version) -> bool {
        if self.source.fetch(&self.health_url, 1024 * 1024).is_err() {
            return false;
        }
        match &self.version_url {
            None => true,
            Some(u) => match self.source.fetch(u, 1024 * 1024) {
                Ok(body) => String::from_utf8_lossy(&body).contains(&expected.to_string()),
                Err(_) => false,
            },
        }
    }
}

/// Probe by running a command: exit 0 is healthy. The expected version is
/// passed in `EMERALD_EXPECTED_VERSION`.
pub struct CommandHealth {
    pub argv: Vec<String>,
}

impl HealthCheck for CommandHealth {
    fn healthy(&self, expected: &Version) -> bool {
        let Some((prog, args)) = self.argv.split_first() else {
            return false;
        };
        std::process::Command::new(prog)
            .args(args)
            .env("EMERALD_EXPECTED_VERSION", expected.to_string())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }
}
