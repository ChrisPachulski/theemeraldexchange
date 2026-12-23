//! Single-program install: one executable, swapped by atomic rename.
//!
//! ```text
//! <dir>/emerald            live — always a complete executable
//! <dir>/emerald.previous   the version to go back to
//! <dir>/.emerald.staged    the verified new version, waiting for the switch
//! ```
//!
//! All three live in one directory so the switch is a same-filesystem rename.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use crate::driver::{CommandRunner, Driver, SystemRunner};
use crate::error::{Error, Result};
use crate::failpoint::FailPoints;
use crate::fsutil;
use crate::manifest::{Artifact, Manifest};

const RESTART_LIMIT: Duration = Duration::from_secs(180);

pub struct BinaryDriver {
    install_path: PathBuf,
    target: String,
    restart_cmd: Option<Vec<String>>,
    runner: Arc<dyn CommandRunner>,
    fp: FailPoints,
}

impl BinaryDriver {
    /// `install_path` is the live executable; `target` the Rust target triple
    /// whose `binary` artifact to install.
    pub fn new(install_path: impl Into<PathBuf>, target: impl Into<String>) -> Self {
        Self {
            install_path: install_path.into(),
            target: target.into(),
            restart_cmd: None,
            runner: Arc::new(SystemRunner),
            fp: FailPoints::none(),
        }
    }

    /// Command that (re)starts the service after a switch, e.g.
    /// `["systemctl", "restart", "emerald"]`. Without one the caller restarts.
    pub fn with_restart_cmd(mut self, argv: Vec<String>) -> Self {
        self.restart_cmd = Some(argv);
        self
    }

    pub fn with_runner(mut self, runner: Arc<dyn CommandRunner>) -> Self {
        self.runner = runner;
        self
    }

    pub fn with_failpoints(mut self, fp: FailPoints) -> Self {
        self.fp = fp;
        self
    }

    fn sibling(&self, prefix: &str, suffix: &str) -> PathBuf {
        let name = self
            .install_path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "emerald".into());
        self.install_path
            .with_file_name(format!("{prefix}{name}{suffix}"))
    }
    pub fn previous_path(&self) -> PathBuf {
        self.sibling("", ".previous")
    }
    pub fn staged_path(&self) -> PathBuf {
        self.sibling(".", ".staged")
    }
    fn dir(&self) -> &Path {
        self.install_path.parent().unwrap_or(Path::new("."))
    }

    fn restart(&self) -> Result<()> {
        match &self.restart_cmd {
            Some(argv) => self.runner.run(argv, self.dir(), RESTART_LIMIT).map(|_| ()),
            None => Ok(()),
        }
    }
}

impl Driver for BinaryDriver {
    fn name(&self) -> &'static str {
        "binary"
    }

    fn select<'m>(&self, manifest: &'m Manifest) -> Result<&'m Artifact> {
        manifest
            .artifact("binary", Some(&self.target))
            .ok_or_else(|| {
                Error::BadManifest(format!(
                    "release {} has no binary for {}",
                    manifest.version, self.target
                ))
            })
    }

    fn live_sha256(&self) -> Result<Option<String>> {
        fsutil::file_sha256(&self.install_path)
    }

    fn stage(&self, artifact: &Path, sha256: &str) -> Result<()> {
        fsutil::copy_atomic(
            artifact,
            &self.staged_path(),
            Some(0o755),
            &self.fp,
            "binary:stage",
        )?;
        match fsutil::file_sha256(&self.staged_path())? {
            Some(got) if got == sha256 => Ok(()),
            other => Err(Error::Tampered(format!(
                "staged binary digest {other:?} != {sha256}"
            ))),
        }
    }

    fn activate(&self, from: Option<&str>, to: &str, _attempt: &str) -> Result<()> {
        let live = self.live_sha256()?;
        if live.as_deref() != Some(to) {
            // Not switched yet. Only proceed from the state the journal
            // describes — never clobber `previous` with something unexpected.
            if live.as_deref() != from {
                return Err(Error::Driver(format!(
                    "live binary digest {live:?} is neither the version being replaced nor the new one"
                )));
            }
            if fsutil::file_sha256(&self.staged_path())?.as_deref() != Some(to) {
                return Err(Error::Driver(
                    "staged binary is missing or does not match the manifest".into(),
                ));
            }
            if live.is_some() {
                fsutil::copy_atomic(
                    &self.install_path,
                    &self.previous_path(),
                    Some(0o755),
                    &self.fp,
                    "binary:backup",
                )?;
            }
            self.fp.hit("binary:before-switch")?;
            fsutil::rename_durable(&self.staged_path(), &self.install_path)?;
            self.fp.hit("binary:switched")?;
        }
        self.restart()?;
        self.fp.hit("binary:restarted")?;
        Ok(())
    }

    fn rollback(&self, from: Option<&str>, _attempt: &str) -> Result<()> {
        let Some(from) = from else {
            return Err(Error::Driver(
                "nothing was installed before this version; cannot go back".into(),
            ));
        };
        if self.live_sha256()?.as_deref() != Some(from) {
            if fsutil::file_sha256(&self.previous_path())?.as_deref() != Some(from) {
                return Err(Error::Driver(format!(
                    "{} is not the version to go back to (digest mismatch); leaving the install untouched",
                    self.previous_path().display()
                )));
            }
            // Copy (not move) so a second rollback after a crash still works.
            fsutil::copy_atomic(
                &self.previous_path(),
                &self.install_path,
                Some(0o755),
                &self.fp,
                "binary:restore",
            )?;
        }
        self.restart()?;
        self.fp.hit("binary:rollback-restarted")?;
        Ok(())
    }

    fn discard_staged(&self) -> Result<()> {
        fsutil::remove_if_exists(&self.staged_path())
    }
}
