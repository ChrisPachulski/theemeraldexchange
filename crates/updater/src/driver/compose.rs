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
//!
//! # The data
//!
//! Migrations only go forward. An older server meeting a newer database starts
//! and says nothing: `media_core::db::migrate` skips every version up to the
//! highest applied one, known to it or not. That happens to work while
//! migrations only add, and breaks at the first query on something a later one
//! renamed or dropped. So the switch is: stop the service, copy the databases,
//! switch, start. Going back is: stop, put that copy back, start.
//!
//! * The copy is taken with the service stopped, which makes it exact and
//!   makes the loss exact: going back loses what was written while the new
//!   version was on trial (at most the health deadline plus the settle time,
//!   about three and a half minutes) and nothing before that.
//! * It is every plain file at the top of the service's data folder (the
//!   databases, the JSON stores, the secrets), kept in `pre-update/` beside
//!   them. Caches and recordings are folders and stay out.
//! * The copying runs in the service's own container definition (its user, its
//!   read-only root, its one volume), never in the updater: a server that had
//!   been taken over could plant a symlink in its data folder, and following
//!   that with the updater's rights would be the way to the host.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use crate::driver::{CommandRunner, Driver, SystemRunner};
use crate::error::{Error, Result};
use crate::failpoint::FailPoints;
use crate::fsutil;
use crate::health::HealthCheck;
use crate::manifest::{Artifact, Manifest, Version};

/// The five-container bundle: the name `docker compose` looks for by itself.
const SERVICES_FILE: &str = "docker-compose.yml";
/// The one-container bundle, the main download.
const ONE_FILE: &str = "docker-compose.one.yml";

/// A slow line and a large image: 1.5 GB at 2 Mbit/s.
const PULL_LIMIT: Duration = Duration::from_secs(2 * 3600);
/// Includes waiting for the services others depend on.
const UP_LIMIT: Duration = Duration::from_secs(5 * 60);
const STOP_LIMIT: Duration = Duration::from_secs(2 * 60);
/// Copying the databases, on a slow disk.
const COPY_LIMIT: Duration = Duration::from_secs(15 * 60);
pub(crate) const ASK_LIMIT: Duration = Duration::from_secs(30);

/// `$0` a word for the logs, `$1` the data folder, `$2` the attempt.
const BACKUP: &str = r#"set -eu
cd "$1"
if [ "$(cat pre-update/FOR 2>/dev/null)" = "$2" ]; then exit 0; fi
rm -rf pre-update.new
mkdir -m 700 pre-update.new
for f in *; do
  if [ -f "$f" ] && [ ! -L "$f" ]; then cp -p -- "$f" pre-update.new/ || { rm -rf pre-update.new; exit 1; }; fi
done
printf %s "$2" > pre-update.new/FOR
sync
rm -rf pre-update
mv pre-update.new pre-update
"#;

/// Nothing is restored unless the backup is this very attempt's: without one,
/// the new version never ran and the data is as it was.
const RESTORE: &str = r#"set -eu
cd "$1"
if [ "$(cat pre-update/FOR 2>/dev/null)" != "$2" ]; then echo "no backup for this attempt"; exit 0; fi
for f in *; do
  if [ -f "$f" ] || [ -L "$f" ]; then rm -f -- "$f"; fi
done
for f in pre-update/*; do
  if [ "$f" != pre-update/FOR ]; then cp -p -- "$f" ./; fi
done
sync
"#;

struct Service {
    name: &'static str,
    /// Its data folder, when it has data to go back with.
    data: Option<&'static str>,
    /// Prints `idle` or `busy ...`; the number of seconds is appended.
    busy: Option<&'static [&'static str]>,
}

const ONE: &[Service] = &[Service {
    name: "emerald",
    data: Some("/data"),
    busy: Some(&["emerald", "--busy"]),
}];

const SERVICES: &[Service] = &[
    Service {
        name: "media-core",
        data: Some("/data"),
        busy: None,
    },
    Service {
        name: "transcoder",
        data: None,
        busy: None,
    },
    Service {
        name: "iptv",
        data: Some("/data"),
        busy: Some(&["iptv", "busy"]),
    },
    Service {
        name: "recommender",
        data: Some("/data"),
        busy: None,
    },
    Service {
        name: "backend",
        data: Some("/app/data"),
        busy: Some(&["eex-gateway", "busy"]),
    },
];

/// Only a bundle that shows its server the updater's status also has a server
/// that knows the `busy` question. An older one would take the word for a
/// start and run a second server inside the container.
const ANSWERS_BUSY: &str = "/updates:ro";

/// What the server says about being in use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Activity {
    Idle,
    Playback,
    Recording,
    /// No usable answer.
    Unknown,
}

#[derive(Clone)]
pub struct ComposeDriver {
    dir: PathBuf,
    file_name: String,
    compose_cmd: Vec<String>,
    docker_cmd: Vec<String>,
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
            docker_cmd: vec!["docker".into()],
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

    /// Override `docker` for everything that is not compose.
    pub fn with_docker_cmd(mut self, argv: Vec<String>) -> Self {
        self.docker_cmd = argv;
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

    /// Drop what the updater keeps for itself beside the compose file.
    fn unused_path(&self) -> PathBuf {
        self.dir.join(format!(".{}.unused-images", self.file_name))
    }

    pub fn file_name(&self) -> &str {
        &self.file_name
    }
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn services(&self) -> &'static [Service] {
        if self.file_name == ONE_FILE {
            ONE
        } else {
            SERVICES
        }
    }

    fn names(&self) -> impl Iterator<Item = &'static str> {
        self.services().iter().map(|s| s.name)
    }

    /// Runs `docker compose` on `file` in the place of the bundle's own file.
    /// COMPOSE_FILE in .env may add files of the household's own.
    fn compose_on(&self, file: &Path, args: &[&str], limit: Duration) -> Result<Vec<u8>> {
        let mut argv = self.compose_cmd.clone();
        let listed = env_get(&self.dir, "COMPOSE_FILE").unwrap_or_default();
        let mut files: Vec<PathBuf> = listed
            .split(':')
            .filter(|f| !f.is_empty())
            .map(|f| {
                if Path::new(f).file_name() == Some(self.file_name.as_ref()) {
                    file.to_path_buf()
                } else {
                    self.dir.join(f)
                }
            })
            .collect();
        if !files.iter().any(|f| f == file) {
            files = vec![file.to_path_buf()];
        }
        for f in files {
            argv.extend(["-f".into(), f.to_string_lossy().into_owned()]);
        }
        argv.extend(args.iter().map(|s| s.to_string()));
        self.runner.run(&argv, &self.dir, limit)
    }

    fn compose(&self, args: &[&str], limit: Duration) -> Result<Vec<u8>> {
        self.compose_on(&self.live_path(), args, limit)
    }

    fn docker(&self, args: &[&str], limit: Duration) -> Result<Vec<u8>> {
        let mut argv = self.docker_cmd.clone();
        argv.extend(args.iter().map(|s| s.to_string()));
        self.runner.run(&argv, &self.dir, limit)
    }

    fn up(&self) -> Result<()> {
        let mut args = vec!["up", "-d"];
        args.extend(self.names());
        self.compose(&args, UP_LIMIT).map(|_| ())
    }

    fn stop(&self) -> Result<()> {
        let mut args = vec!["stop"];
        args.extend(self.names());
        self.compose(&args, STOP_LIMIT).map(|_| ())
    }

    /// Runs `script` once per data folder, as the service itself would.
    fn in_data(&self, script: &str, what: &str, attempt: &str) -> Result<()> {
        for s in self.services() {
            let Some(data) = s.data else { continue };
            self.compose(
                &[
                    "run",
                    "--rm",
                    "--no-deps",
                    "-T",
                    s.name,
                    "sh",
                    "-c",
                    script,
                    what,
                    data,
                    attempt,
                ],
                COPY_LIMIT,
            )?;
        }
        Ok(())
    }

    /// `(running, health, image)` of one service's container.
    fn inspect(&self, service: &str) -> Result<Option<(bool, String, String)>> {
        let ids = self.compose(&["ps", "-aq", service], ASK_LIMIT)?;
        let ids = String::from_utf8_lossy(&ids);
        let Some(id) = ids.lines().map(str::trim).find(|l| !l.is_empty()) else {
            return Ok(None);
        };
        let out = self.docker(
            &[
                "inspect",
                "-f",
                "{{.State.Running}} {{if .State.Health}}{{.State.Health.Status}}{{else}}none{{end}} {{.Config.Image}}",
                id,
            ],
            ASK_LIMIT,
        )?;
        let out = String::from_utf8_lossy(&out);
        let mut w = out.split_whitespace().map(str::to_string);
        Ok(match (w.next(), w.next(), w.next()) {
            (Some(r), Some(h), Some(i)) => Some((r == "true", h, i)),
            _ => None,
        })
    }

    /// Whether every service has a running container. A server the household
    /// stopped is left alone.
    pub fn is_running(&self) -> Result<bool> {
        for name in self.names() {
            if !self.inspect(name)?.is_some_and(|(running, ..)| running) {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// The version the running server's image was built as: seeds the journal
    /// of an install the updater has not seen before.
    pub fn running_version(&self) -> Option<Version> {
        let svc = self.services().last()?.name;
        let ids = self.compose(&["ps", "-aq", svc], ASK_LIMIT).ok()?;
        let id = String::from_utf8_lossy(&ids).trim().to_string();
        let env = self
            .docker(
                &[
                    "inspect",
                    "-f",
                    "{{range .Config.Env}}{{println .}}{{end}}",
                    &id,
                ],
                ASK_LIMIT,
            )
            .ok()?;
        String::from_utf8_lossy(&env)
            .lines()
            .find_map(|l| l.strip_prefix("EEX_RELEASE="))
            .and_then(|v| Version::parse(v).ok())
    }

    /// Asks the server whether it is in use. This is the one thing the updater
    /// takes from the server, and it is worth one word: anything but an exact
    /// expected answer is [`Activity::Unknown`], and the caller bounds how
    /// long any answer can postpone an update.
    pub fn activity(&self, idle: Duration) -> Activity {
        let answers = std::fs::read_to_string(self.live_path())
            .is_ok_and(|t| t.lines().any(|l| l.trim_end().ends_with(ANSWERS_BUSY)));
        if !answers {
            return Activity::Unknown;
        }
        let secs = idle.as_secs().to_string();
        for s in self.services() {
            let Some(cmd) = s.busy else { continue };
            let mut args = vec!["exec", "-T", s.name];
            args.extend(cmd);
            args.push(&secs);
            match self.compose(&args, ASK_LIMIT).as_deref() {
                Ok(b"idle\n") => {}
                Ok(b"busy playback\n") => return Activity::Playback,
                Ok(b"busy recording\n") => return Activity::Recording,
                _ => return Activity::Unknown,
            }
        }
        Activity::Idle
    }

    /// Remembers which images `file` uses, for [`Driver::settled`].
    fn may_be_unused(&self, file: &Path) {
        let Ok(text) = std::fs::read_to_string(file) else {
            return;
        };
        let mut all = std::fs::read_to_string(self.unused_path()).unwrap_or_default();
        for i in images(&text) {
            all.push_str(&i);
            all.push('\n');
        }
        let _ = std::fs::write(self.unused_path(), all);
    }
}

/// The last value of `key` in `<dir>/.env`, as compose reads simple ones.
pub fn env_get(dir: &Path, key: &str) -> Option<String> {
    let text = std::fs::read_to_string(dir.join(".env")).ok()?;
    text.lines()
        .rev()
        .find_map(|l| l.trim().strip_prefix(key)?.strip_prefix('='))
        .map(|v| {
            let v = v.split(" #").next().unwrap_or("").trim();
            v.trim_matches(|c| c == '"' || c == '\'').to_string()
        })
        .filter(|v| !v.is_empty())
}

/// The images a compose file names.
fn images(compose_text: &str) -> impl Iterator<Item = String> + '_ {
    compose_text.lines().filter_map(|line| {
        let value = line.trim().strip_prefix("image:")?;
        let value = value.split(" #").next().unwrap_or("").trim();
        Some(value.trim_matches(|c| c == '"' || c == '\'').to_string())
    })
}

/// Healthy: every service of the live file runs, its own health check passes,
/// and it runs an image that file names. The last part is what tells the new
/// version from the old one still running.
impl HealthCheck for ComposeDriver {
    fn healthy(&self, _expected: &Version) -> bool {
        let Ok(text) = std::fs::read_to_string(self.live_path()) else {
            return false;
        };
        let pinned = unpinned_images(&text).is_empty();
        let wanted: BTreeSet<String> = images(&text).collect();
        self.names().all(|name| {
            matches!(self.inspect(name), Ok(Some((true, health, image)))
                if (health == "healthy" || health == "none") && (!pinned || wanted.contains(&image)))
        })
    }
}

/// Every `image:` in a compose file must be `name@sha256:<64 hex>`. A tag —
/// `latest` above all — can move under a running install and cannot be gone
/// back to. Returns the offending references.
pub fn unpinned_images(compose_text: &str) -> Vec<String> {
    images(compose_text)
        .filter(|value| {
            !value
                .rsplit_once("@sha256:")
                .is_some_and(|(_, d)| d.len() == 64 && d.bytes().all(|b| b.is_ascii_hexdigit()))
        })
        .collect()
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
        // The household's file stays the household's (we run as root).
        fsutil::same_owner(&self.live_path(), &self.staged_path());
        if fsutil::file_sha256(&self.staged_path())?.as_deref() != Some(sha256) {
            return Err(Error::Tampered(
                "staged compose file does not match the manifest".into(),
            ));
        }
        // Pre-pull against the STAGED file: nothing live changes if this fails.
        let mut args = vec!["pull"];
        args.extend(self.names());
        self.compose_on(&self.staged_path(), &args, PULL_LIMIT)?;
        self.fp.hit("compose:pulled")?;
        Ok(())
    }

    fn activate(&self, from: Option<&str>, to: &str, attempt: &str) -> Result<()> {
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
                self.stop()?;
                self.fp.hit("compose:stopped")?;
                self.in_data(BACKUP, "backup", attempt)?;
                self.fp.hit("compose:data-saved")?;
                self.may_be_unused(&self.previous_path());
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

    fn rollback(&self, from: Option<&str>, attempt: &str) -> Result<()> {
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
            self.may_be_unused(&self.live_path());
            fsutil::copy_atomic(
                &self.previous_path(),
                &self.live_path(),
                Some(0o644),
                &self.fp,
                "compose:restore",
            )?;
        }
        // Whatever still runs is the version being sent back. It gets little
        // time to say goodbye: what it wrote is about to be replaced.
        let mut args = vec!["stop", "-t", "5"];
        args.extend(self.names());
        self.compose(&args, STOP_LIMIT)?;
        self.fp.hit("compose:rollback-stopped")?;
        self.in_data(RESTORE, "restore", attempt)?;
        self.fp.hit("compose:data-restored")?;
        self.up()?;
        self.fp.hit("compose:rollback-up")?;
        Ok(())
    }

    fn discard_staged(&self) -> Result<()> {
        fsutil::remove_if_exists(&self.staged_path())
    }

    fn resume(&self) -> Result<()> {
        self.up()
    }

    /// Brings the bundle's other services (the Tailscale sidecar) to the live
    /// file, and removes the images of versions there is no way back to: a
    /// household's disk must not fill up with one server image per release.
    fn settled(&self) {
        let own: BTreeSet<&str> = self.names().collect();
        if let Ok(all) = self.compose(&["config", "--services"], ASK_LIMIT) {
            let all = String::from_utf8_lossy(&all).into_owned();
            let others: Vec<&str> = all
                .lines()
                .map(str::trim)
                .filter(|s| !s.is_empty() && !own.contains(s))
                .collect();
            if !others.is_empty() {
                let mut args = vec!["up", "-d", "--no-deps"];
                args.extend(others);
                let _ = self.compose(&args, PULL_LIMIT);
            }
        }
        let old = std::fs::read_to_string(self.unused_path()).unwrap_or_default();
        let kept: BTreeSet<String> = [self.live_path(), self.previous_path()]
            .iter()
            .filter_map(|p| std::fs::read_to_string(p).ok())
            .flat_map(|t| images(&t).collect::<Vec<_>>())
            .collect();
        for image in old.lines().collect::<BTreeSet<_>>() {
            if image.contains("@sha256:") && !kept.contains(image) {
                let _ = self.docker(&["image", "rm", image], STOP_LIMIT);
            }
        }
        let _ = fsutil::remove_if_exists(&self.unused_path());
    }
}
