use std::fmt;

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug)]
pub enum Error {
    /// I/O against the install, the staging area or the state journal.
    Io(String, std::io::Error),
    /// The manifest, signature or artifact could not be fetched.
    Fetch(String),
    /// The detached signature does not verify under any trusted key.
    BadSignature,
    /// The manifest verified but is malformed or not for this product.
    BadManifest(String),
    /// An artifact's size or SHA-256 does not match the signed manifest.
    Tampered(String),
    /// Rollback-attack protection: the signed manifest is older than what
    /// this install has already seen or runs.
    Downgrade(String),
    /// The signed manifest is past its `expires_at` (freeze protection).
    Expired(String),
    /// The install is not in a state an update may touch.
    Paused(String),
    /// The driver refused or failed (missing artifact, command failed, …).
    Driver(String),
    /// Another updater process holds the lock.
    Locked,
    /// The state journal is unreadable; refusing to guess (it carries the
    /// anti-rollback floor).
    State(String),
    Config(String),
    /// Test-only simulated `kill -9` (see `failpoint`). Never handled.
    Crash(String),
}

impl Error {
    pub fn io(ctx: impl Into<String>, e: std::io::Error) -> Self {
        Error::Io(ctx.into(), e)
    }
    pub fn is_crash(&self) -> bool {
        matches!(self, Error::Crash(_))
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Io(ctx, e) => write!(f, "{ctx}: {e}"),
            Error::Fetch(m) => write!(f, "fetch failed: {m}"),
            Error::BadSignature => write!(
                f,
                "release manifest signature does not verify under any trusted key"
            ),
            Error::BadManifest(m) => write!(f, "bad release manifest: {m}"),
            Error::Tampered(m) => write!(f, "artifact does not match the signed manifest: {m}"),
            Error::Downgrade(m) => write!(f, "refusing downgrade: {m}"),
            Error::Expired(m) => write!(f, "release list expired: {m}"),
            Error::Paused(m) => write!(f, "{m}"),
            Error::Driver(m) => write!(f, "driver: {m}"),
            Error::Locked => write!(f, "another updater run holds the lock"),
            Error::State(m) => write!(f, "state journal: {m}"),
            Error::Config(m) => write!(f, "config: {m}"),
            Error::Crash(p) => write!(f, "injected crash at {p}"),
        }
    }
}

impl std::error::Error for Error {}
