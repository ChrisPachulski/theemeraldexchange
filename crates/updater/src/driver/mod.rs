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

use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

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
    /// A driver that knows where the data is backs it up first, under the
    /// name `attempt`.
    fn activate(&self, from: Option<&str>, to: &str, attempt: &str) -> Result<()>;

    /// Makes the artifact with digest `from` live again and (re)starts, on
    /// the data backed up for `attempt` when there is such a backup.
    fn rollback(&self, from: Option<&str>, attempt: &str) -> Result<()>;

    /// Makes sure whatever is live runs. Called when an attempt ended before
    /// the switch but may already have stopped the service.
    fn resume(&self) -> Result<()> {
        Ok(())
    }

    /// The attempt is over, either way: drop what neither the live nor the
    /// previous version needs. Best effort.
    fn settled(&self) {}

    /// Drops anything `stage` left behind.
    fn discard_staged(&self) -> Result<()>;
}

/// Output of a command is read up to this; more is an error.
const MAX_OUTPUT: u64 = 4 * 1024 * 1024;

/// Runs external commands. The system one shells out; tests substitute a fake
/// that records the calls and scripts the exit codes.
pub trait CommandRunner: Send + Sync {
    /// Runs `argv` in `cwd` and returns its stdout; `Ok` only on exit status
    /// 0. No command may outlive `limit`: a `docker` that never answers would
    /// otherwise leave an update, or worse a go-back, hanging forever.
    fn run(&self, argv: &[String], cwd: &Path, limit: Duration) -> Result<Vec<u8>>;
}

pub struct SystemRunner;

/// Reads `r` to the end on its own thread, keeping at most `max` bytes.
fn drain(r: Option<impl Read + Send + 'static>, max: u64) -> mpsc::Receiver<Vec<u8>> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut r) = r {
            let _ = r.by_ref().take(max + 1).read_to_end(&mut buf);
            let _ = std::io::copy(&mut r, &mut std::io::sink());
        }
        let _ = tx.send(buf);
    });
    rx
}

impl CommandRunner for SystemRunner {
    fn run(&self, argv: &[String], cwd: &Path, limit: Duration) -> Result<Vec<u8>> {
        let Some((prog, args)) = argv.split_first() else {
            return Err(Error::Driver("empty command".into()));
        };
        let mut child = Command::new(prog)
            .args(args)
            .current_dir(cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| Error::Driver(format!("cannot run {prog}: {e}")))?;
        let out = drain(child.stdout.take(), MAX_OUTPUT);
        let err = drain(child.stderr.take(), 64 * 1024);
        let until = Instant::now() + limit;
        let status = loop {
            match child.try_wait() {
                Ok(Some(s)) => break s,
                Ok(None) if Instant::now() < until => {
                    std::thread::sleep(Duration::from_millis(20));
                }
                Ok(None) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(Error::Driver(format!(
                        "`{}` did not finish within {}s",
                        argv.join(" "),
                        limit.as_secs_f32()
                    )));
                }
                Err(e) => return Err(Error::Driver(format!("wait for {prog}: {e}"))),
            }
        };
        // A grandchild that kept the pipe open must not hold us up either.
        let grace = Duration::from_secs(5);
        let out = out.recv_timeout(grace).unwrap_or_default();
        if !status.success() {
            let err = err.recv_timeout(grace).unwrap_or_default();
            let err = String::from_utf8_lossy(&err);
            let last: Vec<&str> = err.lines().filter(|l| !l.trim().is_empty()).collect();
            let last = last[last.len().saturating_sub(3)..].join(" / ");
            return Err(Error::Driver(format!(
                "`{}` exited with {status}: {last}",
                argv.join(" ")
            )));
        }
        if out.len() as u64 > MAX_OUTPUT {
            return Err(Error::Driver(format!(
                "`{}` printed more than {MAX_OUTPUT} bytes",
                argv.join(" ")
            )));
        }
        Ok(out)
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn run(script: &str, limit_ms: u64) -> Result<Vec<u8>> {
        SystemRunner.run(
            &["sh".into(), "-c".into(), script.into()],
            Path::new("/"),
            Duration::from_millis(limit_ms),
        )
    }

    #[test]
    fn a_command_that_never_ends_is_ended() {
        let t0 = Instant::now();
        let e = run("exec sleep 60", 200).unwrap_err();
        assert!(e.to_string().contains("did not finish within 0.2s"), "{e}");
        assert!(t0.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn output_comes_back_and_a_failure_says_why() {
        assert_eq!(run("echo hello", 5000).unwrap(), b"hello\n");
        let e = run("echo no space left >&2; exit 3", 5000).unwrap_err();
        assert!(e.to_string().contains("no space left"), "{e}");
        assert!(run("yes | head -c 5000000", 20_000).is_err(), "too much");
    }
}
