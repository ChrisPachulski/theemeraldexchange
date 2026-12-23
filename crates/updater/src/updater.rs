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
use crate::state::{
    Floor, Installed, Last, LastResult, Pending, Phase, Skipped, State, StateStore, Waiting,
};

/// A restart during the health wait grants a fresh deadline this often. A
/// machine that boots slower than the deadline must not cost a good version
/// its chance; a version that takes the machine down must not get endless ones.
const MAX_RESUMES: u32 = 3;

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
    /// How long the new version must stay healthy before it is kept.
    pub health_settle: Duration,
}

/// Whether an update that is ready may interrupt the service now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Go {
    Now,
    /// Not yet, and what for (shown to the admin).
    Wait(String),
}

/// Asked before the download and again right before the switch.
pub trait Gate: Send {
    /// `since`: unix seconds of when this install first fell behind.
    fn may_switch(&self, since: u64) -> Go;
}

impl<F: Fn(u64) -> Go + Send> Gate for F {
    fn may_switch(&self, since: u64) -> Go {
        self(since)
    }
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
            health_settle: Duration::ZERO,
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
    /// A newer version is ready but this is not the moment.
    Waiting {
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
    gate: Option<Box<dyn Gate>>,
    manifest: Option<Manifest>,
    fp: FailPoints,
    _lock: File,
}

fn now_secs() -> u64 {
    now_ms() / 1000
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
            gate: None,
            manifest: None,
            fp: FailPoints::none(),
            _lock: lock,
        })
    }

    /// Without a gate an update is applied as soon as it is found.
    pub fn with_gate(mut self, gate: Box<dyn Gate>) -> Self {
        self.gate = Some(gate);
        self
    }

    /// The manifest the last successful check accepted.
    pub fn manifest(&self) -> Option<&Manifest> {
        self.manifest.as_ref()
    }

    /// Records in the journal that this updater bundle failed its self-test.
    pub fn refuse_updater(&self, sha256: &str) -> Result<()> {
        let mut state = self.load()?;
        state.updater_refused = Some(sha256.to_string());
        self.store.save(&state, &self.fp, "updater-refused")
    }

    /// Asks the gate; on "not yet" the reason is journaled for the admin.
    fn hold(&self, state: &mut State, version: &str) -> Result<Option<Outcome>> {
        let Some(gate) = &self.gate else {
            return Ok(None);
        };
        let since = state.waiting.as_ref().map_or_else(now_secs, |w| w.since);
        let Go::Wait(reason) = gate.may_switch(since) else {
            return Ok(None);
        };
        state.waiting = Some(Waiting {
            version: version.to_string(),
            since,
            reason: reason.clone(),
        });
        self.store.save(state, &self.fp, "waiting")?;
        Ok(Some(Outcome::Waiting {
            version: version.to_string(),
            reason,
        }))
    }

    /// With a known newer version: may it go in now? `None` when nothing is
    /// waiting. Costs no network, so it can be asked every minute.
    pub fn ask_again(&self) -> Result<Option<Go>> {
        let mut state = self.load()?;
        let Some(w) = state.waiting.clone() else {
            return Ok(None);
        };
        Ok(Some(match self.hold(&mut state, &w.version)? {
            Some(Outcome::Waiting { reason, .. }) => Go::Wait(reason),
            _ => Go::Now,
        }))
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
        state.last_check_at = Some(now_secs());
        match &res {
            Err(e) if e.is_crash() => return res,
            Err(e) => state.last_error = Some(e.to_string()),
            Ok(found) => {
                state.confirmed_at = state.last_check_at;
                state.waiting = match found {
                    Check::Available { version, .. } => {
                        let w = state.waiting.take();
                        Some(Waiting {
                            version: version.clone(),
                            since: w.as_ref().map_or_else(now_secs, |w| w.since),
                            reason: w.map(|w| w.reason).unwrap_or_default(),
                        })
                    }
                    Check::UpToDate { .. } | Check::Skipped { .. } => None,
                };
            }
        }
        self.store.save(&state, &self.fp, "check")?;
        res
    }

    fn check_inner(&mut self, state: &mut State) -> Result<Check> {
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
        // Freeze protection: the signature and the floor only prove that this
        // is not older than what was seen, not that nothing newer exists.
        if now_secs() >= m.expires_at {
            return Err(Error::Expired(format!(
                "the list naming {v} was valid until {} (unix time); a newer release could be \
                 hidden behind it, so nothing is concluded from it",
                m.expires_at
            )));
        }
        self.manifest = Some(m.clone());
        // Someone installed this very release by hand (the installer, run
        // again): the disk is right and the journal is behind.
        if let Ok(a) = self.driver.select(&m)
            && self.driver.live_sha256()?.as_deref() == Some(a.sha256.as_str())
            && state
                .current
                .as_ref()
                .is_some_and(|c| c.version != m.version)
        {
            state.previous = None;
            state.current = Some(Installed {
                version: m.version.clone(),
                sha256: Some(a.sha256.clone()),
            });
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
                // What is installed should be, byte for byte. A file edited
                // since then is noticed by `apply` before it is replaced.
                if let (Ok(a), Some(c)) = (self.driver.select(&m), state.current.as_mut()) {
                    c.sha256 = Some(a.sha256.clone());
                }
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
                    match self
                        .driver
                        .activate(p.from_sha256.as_deref(), &p.to_sha256, &p.attempt)
                    {
                        Ok(()) => self.verify(state)?,
                        Err(e) if e.is_crash() => return Err(e),
                        Err(e) => self.go_back(state, format!("switch failed: {e}"))?,
                    }
                } else {
                    // Not switched, but the service may have been stopped for
                    // it. The journal is only cleared once it runs again.
                    self.driver.resume()?;
                    self.driver.discard_staged()?;
                    state.pending = None;
                    self.store.save(&state, &self.fp, "recover-abandon")?;
                    Outcome::Abandoned { version: p.version }
                }
            }
            Phase::Verifying => {
                let resumed = p.resumed + 1;
                if resumed <= MAX_RESUMES {
                    let p = state.pending.as_mut().expect("pending");
                    p.resumed = resumed;
                    p.deadline_unix_ms = Some(self.deadline());
                    self.store.save(&state, &self.fp, "verifying-again")?;
                }
                // A failure to start shows up as "not healthy".
                match self.driver.resume() {
                    Err(e) if e.is_crash() => return Err(e),
                    _ => self.await_health(state)?,
                }
            }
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
        let mut state = self.load()?;
        if let (Some(ours), Some(live)) = (
            state.current.as_ref().and_then(|c| c.sha256.clone()),
            self.driver.live_sha256()?,
        ) && ours != live
        {
            return self.fail(Error::Paused(format!(
                "the installed {} was changed by hand, and an update would undo that; updates \
                 are paused until it is moved aside and the installer is run again",
                artifact.name
            )));
        }
        if let Some(wait) = self.hold(&mut state, &version)? {
            return Ok(wait);
        }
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
            attempt: format!("{}-{}", &artifact.sha256[..16], now_ms()),
            resumed: 0,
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

        // The download may have taken an hour; someone may be watching by now.
        let pending = state.pending.take();
        if let Some(wait) = self.hold(&mut state, &version)? {
            let _ = self.driver.discard_staged();
            return Ok(wait);
        }
        state.pending = pending;

        // ── switch ──
        let p = state.pending.as_mut().expect("pending");
        p.phase = Phase::Switching;
        let attempt = p.attempt.clone();
        self.store.save(&state, &self.fp, "switching")?;
        match self
            .driver
            .activate(from.as_deref(), &artifact.sha256, &attempt)
        {
            Ok(()) => {}
            Err(e) if e.is_crash() => return Err(e),
            // The new version never ran (no room for the backup, say): that
            // is not its fault, so it is not skipped but tried again later.
            Err(e) if self.driver.live_sha256()? == from => {
                state.last_error = Some(format!("switch to {version} not made: {e}"));
                match self.driver.resume() {
                    Ok(()) => state.pending = None,
                    // Kept pending: the next run starts the service again.
                    Err(r) if r.is_crash() => return Err(r),
                    Err(_) => {}
                }
                self.store.save(&state, &self.fp, "switch-not-made")?;
                let _ = self.driver.discard_staged();
                return Err(e);
            }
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

    fn deadline(&self) -> u64 {
        now_ms() + self.cfg.health_deadline.as_millis() as u64
    }

    fn verify(&mut self, mut state: State) -> Result<Outcome> {
        let deadline = self.deadline();
        let p = state.pending.as_mut().expect("pending");
        p.phase = Phase::Verifying;
        p.deadline_unix_ms = Some(deadline);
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
        let left = left.min(self.cfg.health_deadline);
        self.fp.hit("health:begin")?;
        if !self.healthy_within(&version, left, self.cfg.health_settle) {
            return self.go_back(
                state,
                format!(
                    "did not become healthy within {}s",
                    self.cfg.health_deadline.as_secs_f32()
                ),
            );
        }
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
        state.waiting = None;
        state.last_attempt = Some(p.attempt.clone());
        state.last_error = None;
        state.last = Some(Last {
            version: p.version.clone(),
            result: LastResult::Applied,
            at: now_secs(),
            reason: None,
        });
        self.store.save(&state, &self.fp, "commit")?;
        self.clean_staging();
        self.driver.settled();
        Ok(Outcome::Updated {
            from,
            to: p.version,
        })
    }

    /// Whether `version` became healthy within `limit` and then stayed so for
    /// `settle`. Returns within the two together, plus one probe.
    fn healthy_within(&self, version: &Version, limit: Duration, settle: Duration) -> bool {
        let until = Instant::now() + limit;
        let mut since: Option<Instant> = None;
        loop {
            if self.health.healthy(version) {
                if since.get_or_insert_with(Instant::now).elapsed() >= settle {
                    return true;
                }
            } else {
                since = None;
            }
            let now = Instant::now();
            if now >= until + settle || (since.is_none() && now >= until) {
                return false;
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
        match self.driver.rollback(p.from_sha256.as_deref(), &p.attempt) {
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
                at: now_secs(),
            });
        }
        state.last = Some(Last {
            version: p.version.clone(),
            result: LastResult::SentBack,
            at: now_secs(),
            reason: Some(reason.clone()),
        });
        state.waiting = None;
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
        self.driver.settled();
        // The restored version starts like any other; "sent back" is only the
        // whole truth once it answers. This wait is bounded too.
        let back = state
            .current
            .as_ref()
            .and_then(|c| Version::parse(&c.version).ok());
        if let Some(back) = back
            && !self.healthy_within(&back, self.cfg.health_deadline, Duration::ZERO)
        {
            state.last_error = Some(format!(
                "{} sent back: {reason}. {back} was restored but has not answered yet",
                p.version
            ));
            self.store.save(&state, &self.fp, "went-back-quietly")?;
        }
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
        // The backup the last update took carries that attempt's name.
        let attempt = state.last_attempt.clone().unwrap_or_default();
        state.pending = Some(Pending {
            attempt,
            resumed: 0,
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
