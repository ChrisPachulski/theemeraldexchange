//! The part that runs by itself in a household: one small container beside
//! the server, `selfhost/docker-compose.updater.yml`.
//!
//! # Why a separate container that holds the Docker socket
//!
//! Something has to stop the server's container and start another, and that
//! something can do anything on the host. What was weighed:
//!
//! * **The server updates itself.** Its container would need the Docker
//!   socket, and the server parses requests, media files and subtitles from
//!   strangers: one bug there would be root on the host. And a container
//!   cannot watch over its own replacement.
//! * **A host job (systemd, cron).** No socket in any container, the smallest
//!   attack surface. But most NAS systems have no systemd, reset their crontab
//!   when they update, and keep nothing outside their own folders, so it could
//!   not be installed without a hand step. It would run as root all the same.
//! * **A program inside the server's container that swaps the binary.** Needs
//!   no socket, but leaves a container that is no longer its image: the next
//!   `docker compose up` silently undoes the update, over a migrated database.
//! * **A socket proxy.** `create container` with a chosen mount is already
//!   root, and that is the very call an update needs. It would filter nothing.
//! * **An off-the-shelf updater** (Watchtower and the like) follows a tag and
//!   trusts the registry; no signature, no health check, no way back.
//!
//! So: a container that holds the socket and is hard to talk to.
//!
//! * It has **no network at all** (`network_mode: none`). Nothing on the LAN,
//!   the internet or the server's own network can open a connection to it.
//! * What must come from the internet is fetched by a throwaway container it
//!   starts: a network, no socket, no mounts, no privileges, an unprivileged
//!   user ([`ContainerSource`]). TLS and HTTP are parsed there. Bytes come
//!   back on a pipe, bounded, and nothing reads them before the signature.
//! * It acts only on a release list signed by the key **baked into its own
//!   image**. No key: [`Resident::run`] parks and never looks for updates.
//! * From the server it takes one word, "is anyone watching?", which can
//!   postpone an update for a bounded time and do nothing else ([`crate::quiet`]).
//! * To the server it gives one file, which the server mounts read-only.
//! * Its image is this program, `docker` and `docker compose`: no shell.
//!
//! What this does not protect against: someone who can already write to the
//! install folder or has the release key. Either is the host already.

use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::json;

use crate::driver::compose::{ASK_LIMIT, ComposeDriver, env_get, unpinned_images};
use crate::driver::{CommandRunner, SystemRunner};
use crate::error::{Error, Result};
use crate::failpoint::FailPoints;
use crate::fsutil;
use crate::manifest::{self, MAX_MANIFEST_BYTES, Manifest, PublicKey};
use crate::quiet::{self, Hours};
use crate::source::Source;
use crate::state::{LastResult, State};
use crate::updater::{Config, Go, Outcome, Updater};

/// The updater's own compose file, in the install folder like the server's.
pub const UPDATER_FILE: &str = "docker-compose.updater.yml";
const SERVICE: &str = "updater";
const DEFAULT_URL: &str = "https://github.com/ChrisPachulski/theemeraldexchange/releases/latest/download/release-manifest.json";
/// Where the image keeps the key that was committed when it was built.
const KEY_FILE: &str = "/etc/emerald/release-signing.pub";
/// Compose as a program of its own: ending it ends it, with no `docker`
/// parent in between that would leave it running.
const COMPOSE: &str = "/usr/local/bin/docker-compose";
const FETCH_LIMIT: Duration = Duration::from_secs(120);

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn env(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|v| !v.trim().is_empty())
}

fn env_secs(key: &str, default: u64) -> Duration {
    Duration::from_secs(env(key).and_then(|v| v.parse().ok()).unwrap_or(default))
}

fn argv(words: &[&str]) -> Vec<String> {
    words.iter().map(|s| s.to_string()).collect()
}

/// The one setting, plus who else's images these are. Read from `.env` every
/// time it is needed, so a change counts without restarting anything.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Switch {
    On,
    Off,
    /// The household runs images of its own choosing; replacing them with
    /// ours is not an update.
    OwnImages,
}

pub fn switch(dir: &Path) -> Switch {
    if let Some(v) = env_get(dir, "EMERALD_UPDATES")
        && matches!(
            v.to_ascii_lowercase().as_str(),
            "off" | "0" | "no" | "false"
        )
    {
        return Switch::Off;
    }
    let own = ["EMERALD_IMAGE", "EMERALD_REGISTRY", "EMERALD_TAG"];
    if own.iter().any(|k| env_get(dir, k).is_some()) {
        return Switch::OwnImages;
    }
    Switch::On
}

fn hours(dir: &Path) -> Hours {
    env_get(dir, "EMERALD_UPDATE_HOURS")
        .and_then(|v| Hours::parse(&v))
        .unwrap_or_default()
}

fn utc_offset(dir: &Path) -> i64 {
    env_get(dir, "EMERALD_UTC_OFFSET")
        .and_then(|v| quiet::parse_offset(&v))
        .unwrap_or(0)
}

/// Fetches through a container that has a network and nothing else.
pub struct ContainerSource {
    pub image: String,
    pub runner: Arc<dyn CommandRunner>,
}

impl Source for ContainerSource {
    fn open(&self, url: &str) -> Result<Box<dyn Read + Send + '_>> {
        let argv = argv(&[
            "docker",
            "run",
            "--rm",
            "--pull=never",
            "--network=bridge",
            "--read-only",
            "--cap-drop=ALL",
            "--security-opt=no-new-privileges:true",
            "--user=65534:65534",
            "--memory=64m",
            "--pids-limit=32",
            &self.image,
            "fetch",
            url,
        ]);
        match self.runner.run(&argv, Path::new("/"), FETCH_LIMIT) {
            Ok(bytes) => Ok(Box::new(Cursor::new(bytes))),
            Err(e) => {
                let e = e.to_string();
                // The tail is the fetcher's own words; the docker line is noise.
                let why = e.rsplit("emerald-updater: ").next().unwrap_or(&e);
                Err(Error::Fetch(why.to_string()))
            }
        }
    }
}

/// `emerald-updater fetch URL`: what runs inside that container.
pub fn fetch(url: &str, out: &mut impl std::io::Write) -> Result<()> {
    if !url.starts_with("https://") && !url.starts_with("http://") {
        return Err(Error::Fetch(format!("{url}: not a web address")));
    }
    let bytes = crate::UrlSource::default().fetch(url, MAX_MANIFEST_BYTES)?;
    out.write_all(&bytes)
        .and_then(|()| out.flush())
        .map_err(|e| Error::io("write", e))
}

/// What this container is, asked of Docker.
struct Me {
    id: String,
    /// The image it runs, by id, for the fetcher.
    image_id: String,
    /// The image as its compose file named it.
    image_ref: String,
    project: String,
}

pub struct Resident {
    dir: PathBuf,
    runner: Arc<dyn CommandRunner>,
    keys: Vec<PublicKey>,
    me: Me,
    problem: Option<String>,
}

fn docker(runner: &dyn CommandRunner, args: &[&str], limit: Duration) -> Result<String> {
    let mut a = argv(&["docker"]);
    a.extend(argv(args));
    let out = runner.run(&a, Path::new("/"), limit)?;
    Ok(String::from_utf8_lossy(&out).trim().to_string())
}

/// None when the image was built without the file. A file that is there but
/// unreadable or malformed is an error, never "no key".
fn keys() -> Result<Vec<PublicKey>> {
    match std::fs::read_to_string(KEY_FILE) {
        Ok(t) => parse_keys(&t),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(Error::io(format!("read {KEY_FILE}"), e)),
    }
}

/// One or more PEM blocks: a release that changes the key carries the old one
/// and the new one.
fn parse_keys(text: &str) -> Result<Vec<PublicKey>> {
    text.split_inclusive("-----END PUBLIC KEY-----")
        .filter(|block| !block.trim().is_empty())
        .map(PublicKey::parse)
        .collect()
}

fn install_dir() -> Result<PathBuf> {
    env("EMERALD_DIR")
        .map(PathBuf::from)
        .filter(|d| d.is_absolute())
        .ok_or_else(|| Error::Config("EMERALD_DIR must be the install folder".into()))
}

fn state_dir(dir: &Path) -> PathBuf {
    dir.join(".updater")
}

fn compose_driver(dir: &Path, runner: Arc<dyn CommandRunner>) -> Result<ComposeDriver> {
    // .env records which bundle it is when both files lie around, as they do in
    // an unpacked release.
    let listed = env_get(dir, "COMPOSE_FILE").unwrap_or_default();
    let recorded = |name: &str| {
        listed
            .split(':')
            .find(|f| Path::new(f).file_name() == Some(name.as_ref()) && dir.join(f).is_file())
    };
    let d = match recorded("docker-compose.one.yml").or_else(|| recorded("docker-compose.yml")) {
        Some(f) => ComposeDriver::new(dir).with_file(f),
        None => ComposeDriver::detect(dir)?,
    };
    Ok(d.with_runner(runner).with_compose_cmd(argv(&[COMPOSE])))
}

/// `emerald-updater selftest`: can this image do its job on this machine?
/// Run by the installer before it starts the updater, and by a running
/// updater before it lets a new one take its place. `Ok(false)`: it could,
/// but carries no release key, so updates are off.
pub fn selftest() -> Result<bool> {
    let runner: Arc<dyn CommandRunner> = Arc::new(SystemRunner);
    let dir = install_dir()?;
    docker(
        &*runner,
        &["version", "-f", "{{.Server.APIVersion}}"],
        ASK_LIMIT,
    )?;
    runner.run(&argv(&[COMPOSE, "version", "--short"]), &dir, ASK_LIMIT)?;
    let driver = compose_driver(&dir, runner)?;
    if !driver.live_path().is_file() {
        return Err(Error::Config(format!(
            "{} is not there",
            driver.live_path().display()
        )));
    }
    crate::state::StateStore::new(&state_dir(&dir)).load()?;
    Ok(!keys()?.is_empty())
}

impl Resident {
    pub fn new() -> Result<Self> {
        let runner: Arc<dyn CommandRunner> = Arc::new(SystemRunner);
        // Docker names a container's host after its id.
        let host = env("HOSTNAME").ok_or_else(|| Error::Config("no HOSTNAME".into()))?;
        let out = docker(
            &*runner,
            &[
                "inspect",
                "-f",
                "{{.Id}} {{.Image}} {{.Config.Image}} {{index .Config.Labels \"com.docker.compose.project\"}}",
                &host,
            ],
            ASK_LIMIT,
        )?;
        let mut w = out.split_whitespace().map(str::to_string);
        let (Some(id), Some(image_id), Some(image_ref), Some(project)) =
            (w.next(), w.next(), w.next(), w.next())
        else {
            return Err(Error::Config(
                "this only runs as the `updater` service of docker-compose.updater.yml".into(),
            ));
        };
        Ok(Self {
            dir: install_dir()?,
            runner,
            keys: keys()?,
            me: Me {
                id,
                image_id,
                image_ref,
                project,
            },
            problem: None,
        })
    }

    fn updater(&self) -> Result<Updater> {
        let driver = compose_driver(&self.dir, self.runner.clone())?;
        let mut cfg = Config::new(
            env("EMERALD_UPDATE_URL").unwrap_or_else(|| DEFAULT_URL.into()),
            state_dir(&self.dir),
            self.keys.clone(),
        );
        cfg.health_deadline = env_secs("EMERALD_UPDATER_DEADLINE_SECS", 180);
        cfg.health_settle = env_secs("EMERALD_UPDATER_SETTLE_SECS", 15);
        cfg.health_interval = Duration::from_secs(1);
        // A build with no release number is older than any release.
        cfg.current_version = Some(
            driver
                .running_version()
                .map_or_else(|| "0.0.0".into(), |v| v.to_string()),
        );
        let (gate, dir) = (driver.clone(), self.dir.clone());
        let idle = env_secs("EMERALD_UPDATER_IDLE_SECS", 600);
        let gate = move |since: u64| {
            if switch(&dir) != Switch::On {
                return Go::Wait("automatic updates are switched off".into());
            }
            match gate.is_running() {
                Ok(true) => {}
                Ok(false) => return Go::Wait("the server is stopped".into()),
                Err(e) => return Go::Wait(format!("Docker did not answer: {e}")),
            }
            let now = now();
            quiet::decide(
                gate.activity(idle),
                quiet::local_hour(now, utc_offset(&dir)),
                hours(&dir),
                Duration::from_secs(now.saturating_sub(since)),
            )
        };
        Ok(Updater::new(
            cfg,
            Box::new(driver.clone()),
            Box::new(self.source()),
            Box::new(driver),
        )?
        .with_gate(Box::new(gate)))
    }

    fn source(&self) -> ContainerSource {
        ContainerSource {
            image: self.me.image_id.clone(),
            runner: self.runner.clone(),
        }
    }

    /// Never returns.
    pub fn run(mut self) -> ! {
        let poll = env_secs("EMERALD_UPDATER_POLL_SECS", 60);
        let every = env_secs("EMERALD_UPDATER_CHECK_SECS", 6 * 3600);
        if self.keys.is_empty() {
            say(
                "this build carries no release key: automatic updates are OFF, nothing is looked for or changed",
            );
            loop {
                let _ = self.write_status(None, "unavailable");
                std::thread::sleep(Duration::from_secs(3600));
            }
        }
        say("running: signed releases only");
        let mut next_check = Instant::now();
        loop {
            let due = Instant::now() >= next_check;
            match self.tick(due) {
                Ok(checked) => {
                    if checked {
                        next_check = Instant::now() + every;
                    }
                }
                Err(e) => {
                    say(&format!("{e}"));
                    self.problem = Some(for_the_admin(&e));
                    if due {
                        // Sooner than usual, but no hammering.
                        next_check = Instant::now() + every.min(Duration::from_secs(3600));
                    }
                }
            }
            let state = crate::state::StateStore::new(&state_dir(&self.dir)).load();
            let on = if switch(&self.dir) == Switch::On {
                "on"
            } else {
                "off"
            };
            if let Err(e) = self.write_status(state.ok().as_ref(), on) {
                say(&format!("{e}"));
            }
            std::thread::sleep(poll);
        }
    }

    /// One round. `Ok(true)` when the release list was looked at.
    fn tick(&mut self, due: bool) -> Result<bool> {
        let mut up = self.updater()?;
        // An interrupted update is finished or undone first, whatever the
        // settings say by now.
        if let Some(out) = up.recover()? {
            self.report(&out);
            return Ok(false);
        }
        if switch(&self.dir) != Switch::On {
            self.problem = None;
            return Ok(false);
        }
        if !due && up.ask_again()? != Some(Go::Now) {
            return Ok(false);
        }
        let out = up.apply()?;
        self.problem = None;
        self.report(&out);
        if matches!(out, Outcome::Updated { .. } | Outcome::UpToDate { .. })
            && let Some(m) = up.manifest().cloned()
        {
            self.renew_self(&up, &m)?;
        }
        Ok(true)
    }

    fn report(&self, o: &Outcome) {
        match o {
            Outcome::UpToDate { .. } => {}
            Outcome::Waiting { version, reason } => {
                say(&format!("{version} is ready and waits: {reason}"))
            }
            Outcome::SkippedVersion { version, reason } => {
                say(&format!("{version} is not tried again ({reason})"));
            }
            Outcome::Updated { from, to } => say(&format!(
                "updated {} -> {to}",
                from.as_deref().unwrap_or("(none)")
            )),
            Outcome::WentBack { version, reason } => say(&format!(
                "{version} was sent back: {reason}. The version before it is running again."
            )),
            Outcome::Abandoned { version } => say(&format!(
                "an interrupted update to {version} had changed nothing; it will be tried again"
            )),
        }
    }

    /// `updates/status.json`: the only thing the server ever gets from here.
    fn write_status(&self, state: Option<&State>, automatic: &str) -> Result<()> {
        let dir = self.dir.join("updates");
        std::fs::create_dir_all(&dir)
            .map_err(|e| Error::io(format!("create {}", dir.display()), e))?;
        fsutil::write_atomic(
            &dir.join("status.json"),
            &serde_json::to_vec_pretty(&status(state, automatic, self.problem.as_deref()))
                .map_err(|e| Error::State(e.to_string()))?,
            Some(0o644),
            &FailPoints::none(),
            "status",
        )
    }

    // ── the updater's own update ────────────────────────────────────────────

    fn own_compose(&self, file: &Path, args: &[&str], limit: Duration) -> Result<Vec<u8>> {
        own_compose(
            &*self.runner,
            &self.dir,
            &self.me.project,
            file,
            args,
            limit,
        )
    }

    /// After the server is on the newest release: bring this container to the
    /// one that release names. A container cannot replace itself (the first
    /// step of the replacement is its end), so a second one from the new image
    /// does it ([`handoff`]). The new image must pass its self-test here
    /// first; if it does not, this one stays, and goes on updating.
    fn renew_self(&mut self, up: &Updater, m: &Manifest) -> Result<()> {
        let live = self.dir.join(UPDATER_FILE);
        let Some(a) = m.artifacts.iter().find(|a| a.name == UPDATER_FILE) else {
            return Ok(());
        };
        if fsutil::file_sha256(&live)?.as_deref() == Some(a.sha256.as_str()) {
            let text = std::fs::read_to_string(&live).unwrap_or_default();
            // The file is new and this container is not: a hand-over was cut
            // off. Anything else is the normal case, nothing to do.
            if text.contains(&self.me.image_ref) {
                return Ok(());
            }
            return self.start_handoff();
        }
        if up.status()?.state.updater_refused.as_deref() == Some(a.sha256.as_str()) {
            return Ok(());
        }
        let url = manifest::resolve_url(
            &env("EMERALD_UPDATE_URL").unwrap_or_else(|| DEFAULT_URL.into()),
            a,
        );
        let bytes = self.source().fetch(&url, a.size.min(MAX_MANIFEST_BYTES))?;
        if manifest::sha256_hex(&bytes) != a.sha256 {
            return Err(Error::Tampered(a.name.clone()));
        }
        let bad = unpinned_images(&String::from_utf8_lossy(&bytes));
        if !bad.is_empty() {
            return Err(Error::BadManifest(format!(
                "{} is not pinned by digest",
                bad.join(", ")
            )));
        }
        let staged = self.dir.join(format!(".{UPDATER_FILE}.staged"));
        let fp = FailPoints::none();
        // Every release's file names its version in a comment. When nothing
        // else changed, this container already is the new one.
        let now = std::fs::read_to_string(&live).unwrap_or_default();
        if without_comments(&now) == without_comments(&String::from_utf8_lossy(&bytes)) {
            return fsutil::write_atomic(&live, &bytes, Some(0o644), &fp, "updater-same");
        }
        fsutil::write_atomic(&staged, &bytes, Some(0o644), &fp, "updater-staged")?;
        fsutil::same_owner(&live, &staged);
        self.own_compose(
            &staged,
            &["pull", "--quiet", SERVICE],
            Duration::from_secs(3600),
        )?;
        if let Err(e) = self.own_compose(
            &staged,
            &["run", "--rm", "--no-deps", "-T", SERVICE, "selftest"],
            Duration::from_secs(120),
        ) {
            say(&format!(
                "the new updater does not work here; keeping this one: {e}"
            ));
            fsutil::remove_if_exists(&staged)?;
            return up.refuse_updater(&a.sha256);
        }
        if live.is_file() {
            let prev = self.dir.join(format!("{UPDATER_FILE}.previous"));
            fsutil::copy_atomic(&live, &prev, Some(0o644), &fp, "updater-previous")?;
        }
        fsutil::rename_durable(&staged, &live)?;
        self.start_handoff()
    }

    fn start_handoff(&self) -> Result<()> {
        let name = format!("{}-handoff", self.me.project);
        let _ = docker(&*self.runner, &["rm", "-f", &name], ASK_LIMIT);
        say("handing over to the new updater");
        self.own_compose(
            &self.dir.join(UPDATER_FILE),
            &[
                "run",
                "-d",
                "--no-deps",
                "--name",
                &name,
                SERVICE,
                "handoff",
            ],
            Duration::from_secs(120),
        )?;
        // It ends this container within seconds. If it cannot, the next
        // round finds the hand-over unfinished and starts it again.
        std::thread::sleep(Duration::from_secs(120));
        Ok(())
    }
}

fn without_comments(yaml: &str) -> Vec<&str> {
    yaml.lines()
        .map(|l| l.split(" #").next().unwrap_or("").trim_end())
        .filter(|l| !l.is_empty() && !l.trim_start().starts_with('#'))
        .collect()
}

fn own_compose(
    runner: &dyn CommandRunner,
    dir: &Path,
    project: &str,
    file: &Path,
    args: &[&str],
    limit: Duration,
) -> Result<Vec<u8>> {
    let mut a = argv(&[COMPOSE, "-p", project, "-f", &file.to_string_lossy()]);
    a.extend(argv(args));
    runner.run(&a, dir, limit)
}

/// `emerald-updater handoff`: run once, from the new image, to put the new
/// updater in the old one's place. Restarted by Docker until it is done, so a
/// power cut in the second between "old one removed" and "new one started"
/// does not leave a household without an updater.
pub fn handoff() -> Result<()> {
    let me = Resident::new()?;
    docker(
        &*me.runner,
        &["update", "--restart=always", &me.me.id],
        ASK_LIMIT,
    )?;
    let live = me.dir.join(UPDATER_FILE);
    let settled = || -> Result<bool> {
        let id = me.own_compose(&live, &["ps", "-q", SERVICE], ASK_LIMIT)?;
        let id = String::from_utf8_lossy(&id).trim().to_string();
        let ask = || {
            docker(
                &*me.runner,
                &[
                    "inspect",
                    "-f",
                    "{{.State.Running}} {{.RestartCount}} {{.Config.Image}}",
                    &id,
                ],
                ASK_LIMIT,
            )
        };
        if id.is_empty() {
            return Ok(false);
        }
        std::thread::sleep(Duration::from_secs(3));
        Ok(ask()? == format!("true 0 {}", me.me.image_ref))
    };
    let mut done = false;
    for _ in 0..5 {
        done = me
            .own_compose(&live, &["up", "-d", SERVICE], Duration::from_secs(300))
            .and_then(|_| settled())
            .unwrap_or(false);
        if done {
            break;
        }
        std::thread::sleep(Duration::from_secs(3));
    }
    let previous = me.dir.join(format!("{UPDATER_FILE}.previous"));
    if !done && previous.is_file() {
        say("the new updater does not stay up; putting the previous one back");
        fsutil::copy_atomic(
            &previous,
            &live,
            Some(0o644),
            &FailPoints::none(),
            "updater-restore",
        )?;
        me.own_compose(&live, &["up", "-d", SERVICE], Duration::from_secs(300))?;
    }
    // The last act: this container removes itself.
    docker(&*me.runner, &["rm", "-f", &me.me.id], ASK_LIMIT).map(|_| ())
}

fn say(line: &str) {
    println!("emerald-updater: {line}");
}

/// Plain words for the app. The details are in the container's log.
fn for_the_admin(e: &Error) -> String {
    match e {
        Error::Fetch(_) => "The release list could not be downloaded.".into(),
        Error::BadSignature | Error::BadManifest(_) | Error::Tampered(_) => {
            "What the download site offers is not a genuine release; it was ignored.".into()
        }
        Error::Downgrade(_) => {
            "The download site offers an older release than it did before; it was ignored.".into()
        }
        Error::Expired(_) => {
            "The release list is out of date, so newer releases may exist that are not shown."
                .into()
        }
        Error::Paused(m) => {
            let mut c = m.chars();
            c.next()
                .map(|f| f.to_uppercase().chain(c).chain(['.']).collect())
                .unwrap_or_default()
        }
        _ => "The last update attempt failed and changed nothing. It will be tried again.".into(),
    }
}

fn status(state: Option<&State>, automatic: &str, problem: Option<&str>) -> serde_json::Value {
    let on = automatic == "on";
    json!({
        "schema": 1,
        "automatic": automatic,
        "checked_at": state.and_then(|s| s.confirmed_at),
        "last": state.and_then(|s| s.last.as_ref()).map(|l| json!({
            "version": l.version,
            "result": match l.result {
                LastResult::Applied => "applied",
                LastResult::SentBack => "sent_back",
            },
            "at": l.at,
            "reason": l.reason,
        })),
        "waiting": state.filter(|_| on).and_then(|s| s.waiting.as_ref()),
        "problem": problem.filter(|_| on),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{Last, Waiting};

    #[test]
    fn one_setting_turns_it_off_and_own_images_are_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let set = |t: &str| std::fs::write(dir.path().join(".env"), t).unwrap();
        assert_eq!(switch(dir.path()), Switch::On);
        for off in ["off", "OFF", "0", "\"no\"", "false # for now"] {
            set(&format!("MEDIA_PATH=/m\nEMERALD_UPDATES={off}\n"));
            assert_eq!(switch(dir.path()), Switch::Off, "{off}");
        }
        set("EMERALD_UPDATES=off\nEMERALD_UPDATES=on\n");
        assert_eq!(switch(dir.path()), Switch::On, "the last line counts");
        set("EMERALD_IMAGE=mine:1\n");
        assert_eq!(switch(dir.path()), Switch::OwnImages);
        set("# EMERALD_IMAGE=mine:1\nEMERALD_IMAGE=\n");
        assert_eq!(switch(dir.path()), Switch::On);
    }

    #[test]
    fn with_both_bundles_in_the_folder_env_says_which_is_installed() {
        let dir = tempfile::tempdir().unwrap();
        let set = |f: &str, t: &str| std::fs::write(dir.path().join(f), t).unwrap();
        let file = || {
            compose_driver(dir.path(), Arc::new(SystemRunner)).map(|d| d.file_name().to_string())
        };
        set("docker-compose.one.yml", "");
        set("docker-compose.yml", "");
        for (listed, want) in [
            ("docker-compose.one.yml", "docker-compose.one.yml"),
            ("docker-compose.yml", "docker-compose.yml"),
            ("docker-compose.yml:gpu.yml", "docker-compose.yml"),
        ] {
            set(".env", &format!("COMPOSE_FILE={listed}\n"));
            assert_eq!(file().unwrap(), want, "{listed}");
        }
        for unsaid in ["", "COMPOSE_FILE=gpu.yml\n"] {
            set(".env", unsaid);
            assert!(file().is_err(), "guessed with {unsaid:?}");
        }
    }

    #[test]
    fn the_status_says_what_happened_and_no_more() {
        let state = State {
            confirmed_at: Some(7),
            last: Some(Last {
                version: "1.2.0".into(),
                result: LastResult::SentBack,
                at: 6,
                reason: Some("did not become healthy within 180s".into()),
            }),
            waiting: Some(Waiting {
                version: "1.3.0".into(),
                since: 5,
                reason: "someone is watching".into(),
            }),
            ..State::default()
        };
        let s = status(Some(&state), "on", None);
        assert_eq!(s["last"]["result"], "sent_back");
        assert_eq!(s["waiting"]["reason"], "someone is watching");
        let s = status(Some(&state), "off", Some("x"));
        assert!(s["waiting"].is_null() && s["problem"].is_null());
        assert_eq!(
            status(None, "unavailable", None)["automatic"],
            "unavailable"
        );
    }

    #[test]
    fn a_file_that_differs_in_comments_only_is_the_same_updater() {
        let a = "# x\nservices:\n  updater:\n    image: r@sha256:1  # updater v1.0.0\n";
        let b = "services:\n\n  updater:\n    image: r@sha256:1  # updater v1.1.0\n";
        assert_eq!(without_comments(a), without_comments(b));
        assert_ne!(
            without_comments(a),
            without_comments(&b.replace(":1 ", ":2 "))
        );
    }

    #[test]
    fn the_fetcher_only_fetches_from_the_web() {
        let mut out = Vec::new();
        assert!(fetch("file:///etc/passwd", &mut out).is_err());
        assert!(fetch("/etc/passwd", &mut out).is_err());
        assert!(out.is_empty());
    }

    #[test]
    fn two_keys_are_trusted_while_the_key_is_being_changed() {
        let one = include_str!("../tests/fixtures/openssl/release-signing.pub");
        assert_eq!(parse_keys(one).unwrap().len(), 1);
        assert_eq!(parse_keys(&format!("{one}{one}")).unwrap().len(), 2);
        assert!(parse_keys("").unwrap().is_empty());
        assert!(parse_keys("not a key").is_err());
    }

    #[test]
    fn a_paused_reason_reads_as_a_sentence() {
        assert_eq!(for_the_admin(&Error::Paused("the x".into())), "The x.");
    }
}
