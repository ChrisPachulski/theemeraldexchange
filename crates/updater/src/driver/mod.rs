//! What "install a version" means is the driver's business; the engine only
//! sequences the steps and journals them.
//!
//! The contract every driver keeps, so the engine can be crash-safe:
//!
//! * `stage` never touches what is live.
//! * `activate` and `rollback` are **idempotent** and identify artifacts by
//!   SHA-256, never by "whatever happens to be in the previous slot": calling
//!   either again after a crash in the middle converges, and neither can
//!   overwrite the only copy of the version to go back to.
//! * The switch itself is one atomic rename, so the live path always holds a
//!   complete artifact — the old one or the new one.

use std::path::Path;
use std::process::Command;

use crate::error::{Error, Result};
use crate::manifest::{Artifact, Manifest};

pub mod binary;
pub mod compose;

pub trait Driver: Send {
    fn name(&self) -> &'static str;

    /// Picks this driver's artifact out of a verified manifest.
    fn select<'m>(&self, manifest: &'m Manifest) -> Result<&'m Artifact>;

    /// SHA-256 of the live artifact; `None` when nothing is installed.
    fn live_sha256(&self) -> Result<Option<String>>;

    /// Prepares the verified artifact at `artifact` (digest `sha256`) for the
    /// switch. May be slow (image pulls). Must not change what is live.
    fn stage(&self, artifact: &Path, sha256: &str) -> Result<()>;

    /// Switches live from the artifact with digest `from` to the staged one
    /// with digest `to`, keeps `from` for go-back, and (re)starts the service.
    fn activate(&self, from: Option<&str>, to: &str) -> Result<()>;

    /// Makes the artifact with digest `from` live again and (re)starts.
    fn rollback(&self, from: Option<&str>) -> Result<()>;

    /// Drops anything `stage` left behind.
    fn discard_staged(&self) -> Result<()>;
}

/// Runs external commands. The system one shells out; tests substitute a fake
/// that records the calls and scripts the exit codes.
pub trait CommandRunner: Send + Sync {
    /// Runs `argv` in `cwd`; `Ok(())` only on exit status 0.
    fn run(&self, argv: &[String], cwd: &Path) -> Result<()>;
}

pub struct SystemRunner;

impl CommandRunner for SystemRunner {
    fn run(&self, argv: &[String], cwd: &Path) -> Result<()> {
        let Some((prog, args)) = argv.split_first() else {
            return Err(Error::Driver("empty command".into()));
        };
        let status = Command::new(prog)
            .args(args)
            .current_dir(cwd)
            .status()
            .map_err(|e| Error::Driver(format!("cannot run {prog}: {e}")))?;
        if status.success() {
            Ok(())
        } else {
            Err(Error::Driver(format!(
                "`{}` exited with {status}",
                argv.join(" ")
            )))
        }
    }
}
