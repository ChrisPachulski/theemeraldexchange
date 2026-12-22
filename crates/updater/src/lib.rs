//! Signed self-update with automatic go-back.
//!
//! ```text
//! check ─► verify signature + anti-rollback ─► download + sha256
//!       ─► stage ─► switch (atomic rename) ─► health until deadline
//!                                               ├─ healthy  ─► commit
//!                                               └─ not      ─► go back, skip version
//! ```
//!
//! * **Signed**: `release-manifest.json` carries an Ed25519 detached
//!   signature, verified over the raw bytes before parsing.
//! * **No downgrade**: version and manifest timestamp must both be monotonic
//!   against the highest manifest ever accepted ([`state::Floor`]).
//! * **Goes back by itself**: a version that does not answer health within
//!   the deadline is replaced by the previous one and never tried again.
//! * **Crash-safe**: every step is journaled first and idempotent; a process
//!   killed between any two steps leaves a complete, bootable install and the
//!   next run ([`Updater::recover`]) finishes or undoes it.
//!
//! Two [`driver::Driver`]s ship: [`driver::binary::BinaryDriver`] (one
//! executable, previous kept alongside) and
//! [`driver::compose::ComposeDriver`] (digest-pinned compose file,
//! `docker compose pull && up -d`, previous file kept).
//!
//! ```no_run
//! use emerald_updater::{Config, HttpHealth, PublicKey, UrlSource, Updater};
//! use emerald_updater::driver::compose::ComposeDriver;
//!
//! let key = PublicKey::parse("<base64 or PEM public key>")?;
//! let mut cfg = Config::new("https://example.invalid/release-manifest.json", "/var/lib/emerald/updater", vec![key]);
//! cfg.current_version = Some("1.0.0".into());
//! let mut updater = Updater::new(
//!     cfg,
//!     Box::new(ComposeDriver::new("/opt/emerald")),
//!     Box::new(UrlSource::default()),
//!     Box::new(HttpHealth::new("http://127.0.0.1:3001/api/health", None)),
//! )?;
//! println!("{:?}", updater.apply()?);
//! # Ok::<(), emerald_updater::Error>(())
//! ```

pub mod driver;
pub mod error;
pub mod failpoint;
pub mod fsutil;
pub mod health;
pub mod manifest;
pub mod source;
pub mod state;
pub mod updater;

pub use error::{Error, Result};
pub use failpoint::FailPoints;
pub use health::{CommandHealth, HealthCheck, HttpHealth};
pub use manifest::{Artifact, Manifest, PublicKey, Version};
pub use source::{Source, UrlSource};
pub use state::{Phase, State};
pub use updater::{Check, Config, Outcome, Status, Updater};
