//! Container bundle install: a compose file whose every image is pinned by
//! digest, switched by atomic rename and applied with `docker compose`.
//!
//! An install is one of two bundles, told apart by its file name: one container
//! (`docker-compose.one.yml`) or five (`docker-compose.yml`). An update always
//! stays on the bundle that is installed.
//!
//! ```text
//! <dir>/<file>            live
//! <dir>/<file>.previous   the version to go back to
//! <dir>/.<file>.staged    verified new version; images pre-pulled
//! ```
//!
//! Images are pulled while STAGING, against the staged file, so a registry
//! that cannot serve the new version fails the update before anything live
//! changes. Going back re-applies the previous file; its images are still in
//! the local store, so that needs no network.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::driver::{CommandRunner, Driver, SystemRunner};
use crate::error::{Error, Result};
use crate::failpoint::FailPoints;
use crate::fsutil;
use crate::manifest::{Artifact, Manifest};

/// The five-container bundle: the name `docker compose` looks for by itself.
const SERVICES_FILE: &str = "docker-compose.yml";
/// The one-container bundle, the main download.
const ONE_FILE: &str = "docker-compose.one.yml";

pub struct ComposeDriver {
    dir: PathBuf,
    file_name: String,
    compose_cmd: Vec<String>,
    runner: Arc<dyn CommandRunner>,
    fp: FailPoints,
}

impl ComposeDriver {
    /// The driver for the bundle installed in `dir`. Guessing between two would
    /// start a second, empty server, so an ambiguous folder is an error.
    pub fn detect(dir: impl Into<PathBuf>) -> Result<Self> {
        let d = Self::new(dir);
        let has = |f: &str| d.dir.join(f).is_file();
        match (has(ONE_FILE), has(SERVICES_FILE)) {
            (true, false) => Ok(d.with_file(ONE_FILE)),
            (false, true) => Ok(d),
            (true, true) => Err(Error::Config(format!(
                "{} holds both {ONE_FILE} and {SERVICES_FILE}: set driver.file to the installed one",
                d.dir.display()
            ))),
            (false, false) => Err(Error::Config(format!(
                "{} holds neither {ONE_FILE} nor {SERVICES_FILE}",
                d.dir.display()
            ))),
        }
    }

    /// `dir` holds `docker-compose.yml` and its `.env`.
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self {
            dir: dir.into(),
            file_name: SERVICES_FILE.into(),
            compose_cmd: vec!["docker".into(), "compose".into()],
            runner: Arc::new(SystemRunner),
            fp: FailPoints::none(),
        }
    }

    pub fn with_runner(mut self, runner: Arc<dyn CommandRunner>) -> Self {
        self.runner = runner;
        self
    }

    /// The compose file of the installed bundle.
    pub fn with_file(mut self, name: impl Into<String>) -> Self {
        self.file_name = name.into();
        self
    }

    /// Override `docker compose` (e.g. `["podman", "compose"]`).
    pub fn with_compose_cmd(mut self, argv: Vec<String>) -> Self {
        self.compose_cmd = argv;
        self
    }

    pub fn with_failpoints(mut self, fp: FailPoints) -> Self {
        self.fp = fp;
        self
    }

    pub fn live_path(&self) -> PathBuf {
        self.dir.join(&self.file_name)
    }
    pub fn previous_path(&self) -> PathBuf {
        self.dir.join(format!("{}.previous", self.file_name))
    }
    pub fn staged_path(&self) -> PathBuf {
        self.dir.join(format!(".{}.staged", self.file_name))
    }

    fn compose(&self, args: &[&str]) -> Result<()> {
        let mut argv = self.compose_cmd.clone();
        argv.extend(args.iter().map(|s| s.to_string()));
        self.runner.run(&argv, &self.dir)
    }

    fn up(&self) -> Result<()> {
        let up = ["up", "-d", "--remove-orphans"];
        if self.file_name == SERVICES_FILE {
            return self.compose(&up);
        }
        self.compose(&[&["-f", self.file_name.as_str()][..], &up].concat())
    }
}

/// Every `image:` in a compose file must be `name@sha256:<64 hex>`. A tag —
/// `latest` above all — can move under a running install and cannot be gone
/// back to. Returns the offending references.
pub fn unpinned_images(compose_text: &str) -> Vec<String> {
    let mut bad = Vec::new();
    for line in compose_text.lines() {
        let t = line.trim();
        let Some(rest) = t.strip_prefix("image:") else {
            continue;
        };
        let value = rest
            .split(" #")
            .next()
            .unwrap_or("")
            .trim()
            .trim_matches(|c| c == '"' || c == '\'');
        let pinned = value
            .rsplit_once("@sha256:")
            .is_some_and(|(_, d)| d.len() == 64 && d.bytes().all(|b| b.is_ascii_hexdigit()));
        if !pinned {
            bad.push(value.to_string());
        }
    }
    bad
}

impl Driver for ComposeDriver {
    fn name(&self) -> &'static str {
        "compose"
    }

    fn select<'m>(&self, manifest: &'m Manifest) -> Result<&'m Artifact> {
        manifest
            .artifacts
            .iter()
            .find(|a| a.kind == "compose" && a.name == self.file_name)
            .ok_or_else(|| {
                Error::BadManifest(format!(
                    "release {} has no {}",
                    manifest.version, self.file_name
                ))
            })
    }

    fn live_sha256(&self) -> Result<Option<String>> {
        fsutil::file_sha256(&self.live_path())
    }

    fn stage(&self, artifact: &Path, sha256: &str) -> Result<()> {
        let text = std::fs::read_to_string(artifact)
            .map_err(|e| Error::io(format!("read {}", artifact.display()), e))?;
        let bad = unpinned_images(&text);
        if !bad.is_empty() {
            return Err(Error::BadManifest(format!(
                "compose file references images not pinned by digest: {}",
                bad.join(", ")
            )));
        }
        fsutil::copy_atomic(
            artifact,
            &self.staged_path(),
            Some(0o644),
            &self.fp,
            "compose:stage",
        )?;
        if fsutil::file_sha256(&self.staged_path())?.as_deref() != Some(sha256) {
            return Err(Error::Tampered(
                "staged compose file does not match the manifest".into(),
            ));
        }
        // Pre-pull against the STAGED file: nothing live changes if this fails.
        let staged = self.staged_path();
        self.compose(&["-f", &staged.to_string_lossy(), "pull"])?;
        self.fp.hit("compose:pulled")?;
        Ok(())
    }

    fn activate(&self, from: Option<&str>, to: &str) -> Result<()> {
        let live = self.live_sha256()?;
        if live.as_deref() != Some(to) {
            if live.as_deref() != from {
                return Err(Error::Driver(format!(
                    "live compose file digest {live:?} is neither the version being replaced nor the new one"
                )));
            }
            if fsutil::file_sha256(&self.staged_path())?.as_deref() != Some(to) {
                return Err(Error::Driver(
                    "staged compose file is missing or does not match the manifest".into(),
                ));
            }
            if live.is_some() {
                fsutil::copy_atomic(
                    &self.live_path(),
                    &self.previous_path(),
                    Some(0o644),
                    &self.fp,
                    "compose:backup",
                )?;
            }
            self.fp.hit("compose:before-switch")?;
            fsutil::rename_durable(&self.staged_path(), &self.live_path())?;
            self.fp.hit("compose:switched")?;
        }
        self.up()?;
        self.fp.hit("compose:up")?;
        Ok(())
    }

    fn rollback(&self, from: Option<&str>) -> Result<()> {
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
            fsutil::copy_atomic(
                &self.previous_path(),
                &self.live_path(),
                Some(0o644),
                &self.fp,
                "compose:restore",
            )?;
        }
        self.up()?;
        self.fp.hit("compose:rollback-up")?;
        Ok(())
    }

    fn discard_staged(&self) -> Result<()> {
        fsutil::remove_if_exists(&self.staged_path())
    }
}
