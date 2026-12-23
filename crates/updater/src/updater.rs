//! The update engine: check → verify → stage → switch → health → commit, or
//! go back. Every transition is journaled BEFORE the step it describes, and
//! every step is idempotent, so `recover` can finish or undo a run that was
//! killed anywhere.

use std::fs::{self, File};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::driver::Driver;
use crate::error::{Error, Result};
use crate::failpoint::FailPoints;
use crate::fsutil;
use crate::health::HealthCheck;
use crate::manifest::{self, MAX_MANIFEST_BYTES, Manifest, PublicKey, Version};
use crate::source::Source;
use crate::state::{Floor, Installed, Pending, Phase, Skipped, State, StateStore};

#[derive(Clone)]
pub struct Config {
    /// URL (or path) of `release-manifest.json`; the signature is `<url>.sig`.
    pub manifest_url: String,
    /// Must equal the manifest's `product`.
    pub product: String,
    /// Trusted Ed25519 keys; any one may have signed (allows rotation).
    pub public_keys: Vec<PublicKey>,
    /// Journal + download area. Must survive reboots.
    pub state_dir: PathBuf,
    /// Version of what is installed now, used once to seed a fresh journal.
    pub current_version: Option<String>,
    /// How long the new version has to become healthy before going back.
    pub health_deadline: Duration,
    /// Pause between health probes.
    pub health_interval: Duration,
}

impl Config {
    pub fn new(
        manifest_url: impl Into<String>,
        state_dir: impl Into<PathBuf>,
        public_keys: Vec<PublicKey>,
    ) -> Self {
        Self {
            manifest_url: manifest_url.into(),
            product: "emerald".into(),
            public_keys,
            state_dir: state_dir.into(),
            current_version: None,
            health_deadline: Duration::from_secs(180),
            health_interval: Duration::from_secs(3),
        }
    }
}

/// Result of looking at the manifest without changing the install.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Check {
    UpToDate {
        current: Option<String>,
    },
    /// A newer version exists but was tried here and sent back.
    Skipped {
        version: String,
        reason: String,
    },
    Available {
        version: String,
        manifest: Box<Manifest>,
    },
}

/// Result of an `apply`, a `rollback` or a recovery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    UpToDate {
        current: Option<String>,
    },
    SkippedVersion {
        version: String,
        reason: String,
    },
    Updated {
        from: Option<String>,
        to: String,
    },
    /// The new version was switched in, did not become healthy (or the switch
    /// failed), and the previous version is live again.
    WentBack {
        version: String,
        reason: String,
    },
    /// An interrupted run had not switched anything; it was dropped.
    Abandoned {
        version: String,
    },
}

/// What `status` reports.
#[derive(Debug, Clone)]
pub struct Status {
    pub state: State,
    pub live_sha256: Option<String>,
    pub driver: &'static str,
}

pub struct Updater {
    cfg: Config,
    driver: Box<dyn Driver>,
    source: Box<dyn Source>,
    health: Box<dyn HealthCheck>,
    store: StateStore,
    fp: FailPoints,
    _lock: File,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

impl Updater {
    /// Takes the state-dir lock for the lifetime of the value: two updaters
    /// can never interleave steps on one install.
    pub fn new(
        cfg: Config,
        driver: Box<dyn Driver>,
        source: Box<dyn Source>,
        health: Box<dyn HealthCheck>,
    ) -> Result<Self> {
        fs::create_dir_all(&cfg.state_dir)
            .map_err(|e| Error::io(format!("create {}", cfg.state_dir.display()), e))?;
        let lock_path = cfg.state_dir.join("lock");
        let lock = File::create(&lock_path)
            .map_err(|e| Error::io(format!("create {}", lock_path.display()), e))?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(fs::TryLockError::WouldBlock) => return Err(Error::Locked),
            Err(fs::TryLockError::Error(e)) => return Err(Error::io("lock state dir", e)),
        }
        let store = StateStore::new(&cfg.state_dir);
        Ok(Self {
            cfg,
            driver,
            source,
            health,
            store,
            fp: FailPoints::none(),
            _lock: lock,
        })
    }

    /// Test hook: share the same instance with the driver.
    pub fn with_failpoints(mut self, fp: FailPoints) -> Self {
        self.fp = fp;
        self
    }

    fn load(&self) -> Result<State> {
        let mut state = self.store.load()?;
        if state.current.is_none()
            && state.pending.is_none()
            && let Some(v) = &self.cfg.current_version
        {
            Version::parse(v).map_err(|e| Error::Config(format!("current_version: {e}")))?;
            state.current = Some(Installed {
                version: v.clone(),
                sha256: self.driver.live_sha256()?,
            });
        }
        Ok(state)
    }

    pub fn status(&self) -> Result<Status> {
        Ok(Status {
            state: self.load()?,
            live_sha256: self.driver.live_sha256()?,
            driver: self.driver.name(),
        })
    }

    /// Fetches and verifies the manifest and applies the anti-rollback
    /// policy. Changes nothing but the journal's floor / last-check fields.
    pub fn check(&mut self) -> Result<Check> {
        let mut state = self.load()?;
        let res = self.check_inner(&mut state);
        state.last_check_at = Some(now_ms() / 1000);
        if let Err(e) = &res {
            if e.is_crash() {
                return res;
            }
            state.last_error = Some(e.to_string());
        }
        self.store.save(&state, &self.fp, "check")?;
        res
    }

    fn check_inner(&self, state: &mut State) -> Result<Check> {
        let bytes = self
            .source
            .fetch(&self.cfg.manifest_url, MAX_MANIFEST_BYTES)?;
        let sig = self
            .source
            .fetch(&format!("{}.sig", self.cfg.manifest_url), 4096)?;
        let sig = String::from_utf8(sig).map_err(|_| Error::BadSignature)?;
        let m = manifest::verify_and_parse(&bytes, &sig, &self.cfg.public_keys, &self.cfg.product)?;
        let v = m.semver()?;

        // Rollback-attack protection. A correctly signed but OLD manifest is
        // exactly what an attacker who controls the download host can serve,
        // so the signature alone proves nothing about freshness: version and
        // timestamp must both be monotonic against the highest manifest this
        // install has ever accepted, and against what is installed.
        if let Some(floor) = &state.floor {
            let fv = Version::parse(&floor.version).map_err(|e| Error::State(e.to_string()))?;
            if v < fv {
                return Err(Error::Downgrade(format!(
                    "manifest is {v}, but {fv} was already seen"
                )));
            }
            if m.released_at < floor.released_at {
                return Err(Error::Downgrade(format!(
                    "manifest for {v} is dated {} — before the {} already seen (for {fv})",
                    m.released_at, floor.released_at
                )));
            }
        }
        let current = state.current.as_ref().map(|c| c.version.clone());
        if let Some(cur) = &current {
            let cv = Version::parse(cur).map_err(|e| Error::State(e.to_string()))?;
            if v < cv {
                return Err(Error::Downgrade(format!(
                    "manifest is {v}, installed is {cv}"
                )));
            }
            state.floor = Some(Floor {
                version: m.version.clone(),
                released_at: m.released_at,
            });
            if v == cv {
                return Ok(Check::UpToDate { current });
            }
        } else {
            state.floor = Some(Floor {
                version: m.version.clone(),
                released_at: m.released_at,
            });
        }
        if let Some(s) = state
            .skipped
            .iter()
            .find(|s| Version::parse(&s.version).ok().as_ref() == Some(&v))
        {
            return Ok(Check::Skipped {
                version: s.version.clone(),
                reason: s.reason.clone(),
            });
        }
        Ok(Check::Available {
            version: m.version.clone(),
            manifest: Box::new(m),
        })
    }

    /// Finishes or undoes a run that was interrupted. Safe to call any time;
    /// `apply` and `rollback` call it first.
    pub fn recover(&mut self) -> Result<Option<Outcome>> {
        let mut state = self.load()?;
        let Some(p) = state.pending.clone() else {
            return Ok(None);
        };
        let out = match p.phase {
            Phase::Staging => {
                self.driver.discard_staged()?;
                state.pending = None;
                self.store.save(&state, &self.fp, "recover-abandon")?;
                Outcome::Abandoned { version: p.version }
            }
            Phase::Switching => {
                if self.driver.live_sha256()?.as_deref() == Some(p.to_sha256.as_str()) {
                    // The rename happened; the (re)start may not have.
                    match self.driver.activate(p.from_sha256.as_deref(), &p.to_sha256) {
                        Ok(()) => self.verify(state)?,
                        Err(e) if e.is_crash() => return Err(e),
                        Err(e) => self.go_back(state, format!("switch failed: {e}"))?,
                    }
                } else {
                    self.driver.discard_staged()?;
                    state.pending = None;
                    self.store.save(&state, &self.fp, "recover-abandon")?;
                    Outcome::Abandoned { version: p.version }
                }
            }
            Phase::Verifying => self.await_health(state)?,
            Phase::RollingBack => {
                let reason = p
                    .reason
                    .clone()
                    .unwrap_or_else(|| "interrupted while going back".into());
                self.go_back(state, reason)?
            }
        };
        Ok(Some(out))
    }

    /// Checks, and if a newer acceptable version exists installs it — or
    /// goes back to the previous one when it does not come up healthy.
    pub fn apply(&mut self) -> Result<Outcome> {
        if let Some(out) = self.recover()? {
            // An interrupted run was just resolved; report that. The next
            // scheduled run looks for updates again.
            return Ok(out);
        }
        let (version, m) = match self.check()? {
            Check::UpToDate { current } => return Ok(Outcome::UpToDate { current }),
            Check::Skipped { version, reason } => {
                return Ok(Outcome::SkippedVersion { version, reason });
            }
            Check::Available { version, manifest } => (version, manifest),
        };
        let artifact = self.driver.select(&m)?.clone();
        let url = manifest::resolve_url(&self.cfg.manifest_url, &artifact);

        // ── download + verify (nothing live is touched) ──
        let staging = self.cfg.state_dir.join("staging");
        fs::create_dir_all(&staging)
            .map_err(|e| Error::io(format!("create {}", staging.display()), e))?;
        let partial = staging.join(format!("{}.partial", artifact.name));
        let verified = staging.join(&artifact.name);
        self.fp.hit("download:begin")?;
        let (size, sha) = match self.source.download(&url, &partial, artifact.size) {
            Ok(r) => r,
            Err(e) => {
                let _ = fsutil::remove_if_exists(&partial);
                return self.fail(e);
            }
        };
        if size != artifact.size || sha != artifact.sha256 {
            let _ = fsutil::remove_if_exists(&partial);
            return self.fail(Error::Tampered(format!(
                "{}: got {size} bytes sha256 {sha}, manifest says {} bytes sha256 {}",
                artifact.name, artifact.size, artifact.sha256
            )));
        }
        fsutil::rename_durable(&partial, &verified)?;
        self.fp.hit("download:verified")?;

        // ── stage ──
        let mut state = self.load()?;
        let from = self.driver.live_sha256()?;
        state.pending = Some(Pending {
            version: version.clone(),
            released_at: m.released_at,
            from_sha256: from.clone(),
            to_sha256: artifact.sha256.clone(),
            phase: Phase::Staging,
            deadline_unix_ms: None,
            reason: None,
        });
        self.store.save(&state, &self.fp, "staging")?;
        match self.driver.stage(&verified, &artifact.sha256) {
            Ok(()) => {}
            Err(e) if e.is_crash() => return Err(e),
            Err(e) => {
                // Nothing was switched: drop the attempt, keep running the
                // current version, try again on the next check.
                let _ = self.driver.discard_staged();
                state.pending = None;
                state.last_error = Some(format!("staging {version} failed: {e}"));
                self.store.save(&state, &self.fp, "stage-failed")?;
                return Err(e);
            }
        }
        self.fp.hit("staged")?;

        // ── switch ──
        state.pending.as_mut().expect("pending").phase = Phase::Switching;
        self.store.save(&state, &self.fp, "switching")?;
        match self.driver.activate(from.as_deref(), &artifact.sha256) {
            Ok(()) => {}
            Err(e) if e.is_crash() => return Err(e),
            Err(e) => return self.go_back(state, format!("switch failed: {e}")),
        }
        self.fp.hit("activated")?;
        self.verify(state)
    }

    fn fail<T>(&mut self, e: Error) -> Result<T> {
        if !e.is_crash()
            && let Ok(mut state) = self.load()
        {
            state.last_error = Some(e.to_string());
            let _ = self.store.save(&state, &FailPoints::none(), "error");
        }
        Err(e)
    }

    fn verify(&mut self, mut state: State) -> Result<Outcome> {
        let p = state.pending.as_mut().expect("pending");
        p.phase = Phase::Verifying;
        p.deadline_unix_ms = Some(now_ms() + self.cfg.health_deadline.as_millis() as u64);
        self.store.save(&state, &self.fp, "verifying")?;
        self.await_health(state)
    }

    fn await_health(&mut self, mut state: State) -> Result<Outcome> {
        let p = state.pending.clone().expect("pending");
        let version = Version::parse(&p.version).map_err(|e| Error::State(e.to_string()))?;
        // The journaled deadline is wall-clock so it survives a restart; the
        // wait in THIS process is bounded by a monotonic clock, so a
        // wall-clock step can never stretch it past the configured deadline.
        let left = Duration::from_millis(p.deadline_unix_ms.unwrap_or(0).saturating_sub(now_ms()));
        let until = Instant::now() + left.min(self.cfg.health_deadline);
        self.fp.hit("health:begin")?;
        loop {
            if self.health.healthy(&version) {
                let from = state.current.as_ref().map(|c| c.version.clone());
                state.previous = state.current.take().map(|mut c| {
                    c.sha256 = p.from_sha256.clone();
                    c
                });
                state.current = Some(Installed {
                    version: p.version.clone(),
                    sha256: Some(p.to_sha256.clone()),
                });
                state.pending = None;
                state.last_error = None;
                self.store.save(&state, &self.fp, "commit")?;
                self.clean_staging();
                return Ok(Outcome::Updated {
                    from,
                    to: p.version,
                });
            }
            if Instant::now() >= until {
                return self.go_back(
                    state,
                    format!(
                        "did not become healthy within {}s",
                        self.cfg.health_deadline.as_secs_f32()
                    ),
                );
            }
            std::thread::sleep(self.cfg.health_interval);
        }
    }

    /// Restores the previous version and marks the pending one as skipped.
    fn go_back(&mut self, mut state: State, reason: String) -> Result<Outcome> {
        let mut p = state.pending.clone().expect("pending");
        p.phase = Phase::RollingBack;
        p.reason = Some(reason.clone());
        state.pending = Some(p.clone());
        self.store.save(&state, &self.fp, "rolling-back")?;
        match self.driver.rollback(p.from_sha256.as_deref()) {
            Ok(()) => {}
            Err(e) if e.is_crash() => return Err(e),
            Err(e) => {
                // Stay in RollingBack: the next run retries the restore.
                state.last_error = Some(format!(
                    "GO-BACK FAILED for {}: {e} (was: {reason})",
                    p.version
                ));
                self.store.save(&state, &self.fp, "rollback-failed")?;
                return Err(e);
            }
        }
        self.fp.hit("rolled-back")?;
        if !state.is_skipped(&p.version) {
            state.skipped.push(Skipped {
                version: p.version.clone(),
                reason: reason.clone(),
                at: now_ms() / 1000,
            });
        }
        // A manual rollback abandons the COMMITTED current version.
        if state
            .current
            .as_ref()
            .is_some_and(|c| c.version == p.version)
        {
            state.current = state.previous.take();
        }
        state.pending = None;
        state.last_error = Some(format!("{} sent back: {reason}", p.version));
        self.store.save(&state, &self.fp, "went-back")?;
        let _ = self.driver.discard_staged();
        self.clean_staging();
        Ok(Outcome::WentBack {
            version: p.version,
            reason,
        })
    }

    /// Operator-requested go-back: restores the previous version and marks
    /// the current one as skipped so the schedule does not reinstall it.
    pub fn rollback(&mut self) -> Result<Outcome> {
        if let Some(out) = self.recover()? {
            return Ok(out);
        }
        let mut state = self.load()?;
        let (Some(cur), Some(prev)) = (state.current.clone(), state.previous.clone()) else {
            return Err(Error::Driver(
                "no previous version recorded; nothing to go back to".into(),
            ));
        };
        let Some(prev_sha) = prev.sha256.clone() else {
            return Err(Error::Driver(
                "previous version has no recorded digest; refusing to guess".into(),
            ));
        };
        let to_sha = match cur.sha256.clone() {
            Some(s) => s,
            None => self.driver.live_sha256()?.unwrap_or_default(),
        };
        state.pending = Some(Pending {
            version: cur.version.clone(),
            released_at: state.floor.as_ref().map(|f| f.released_at).unwrap_or(0),
            from_sha256: Some(prev_sha),
            to_sha256: to_sha,
            phase: Phase::RollingBack,
            deadline_unix_ms: None,
            reason: Some("rolled back by operator".into()),
        });
        self.go_back(state, "rolled back by operator".into())
    }

    fn clean_staging(&self) {
        let _ = fs::remove_dir_all(self.cfg.state_dir.join("staging"));
    }

    /// Runs `apply` every `interval` until `stop` is set, reporting each
    /// result to `on_result`. Errors never end the loop: a bad manifest today
    /// must not stop tomorrow's check.
    pub fn run_scheduled(
        &mut self,
        interval: Duration,
        stop: &AtomicBool,
        mut on_result: impl FnMut(&Result<Outcome>),
    ) {
        while !stop.load(Ordering::SeqCst) {
            let res = self.apply();
            let crashed = res.as_ref().err().is_some_and(Error::is_crash);
            on_result(&res);
            if crashed {
                return;
            }
            let mut waited = Duration::ZERO;
            let slice = Duration::from_millis(200).min(interval);
            while waited < interval && !stop.load(Ordering::SeqCst) {
                std::thread::sleep(slice);
                waited += slice;
            }
        }
    }
}
