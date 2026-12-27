//! Running a heavy child process beside somebody's film.
//!
//! Reading picture subtitles means reading a whole file of up to 60 GB from the
//! disk a stream is playing from, on a box that also runs Plex. Low CPU and
//! disk priority are not enough: the library may sit behind a FUSE layer, whose
//! own process does the reading at normal priority. So the child is also held
//! to a read rate, and stopped outright while the box has better things to do,
//! by SIGSTOP and SIGCONT, which work whatever is underneath.

use std::process::Output;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use tokio::process::Command;

const TICK: Duration = Duration::from_millis(100);

/// The restraint shared by the children of one background job.
#[derive(Debug)]
pub struct Background {
    bytes_per_sec: u64,
    paused: AtomicBool,
}

impl Background {
    /// Children may read `bytes_per_sec` on average. Starts paused.
    pub fn new(bytes_per_sec: u64) -> Self {
        Background {
            bytes_per_sec: bytes_per_sec.max(1),
            paused: AtomicBool::new(true),
        }
    }

    /// Stop the running child, and any started later, until resumed.
    pub fn pause(&self, paused: bool) {
        self.paused.store(paused, Ordering::Release);
    }

    /// Copy at most this many bytes of a regular source while the read is allowed.
    /// Sleep between small reads to keep the same rate limit as a full scan.
    pub(super) async fn copy_prefix(
        &self,
        input: &std::path::Path,
        output: &std::path::Path,
        limit: usize,
    ) -> std::io::Result<()> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut source = tokio::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(input)
            .await?;
        if !source.metadata().await?.is_file() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "not a regular file",
            ));
        }
        let mut sink = tokio::fs::File::create_new(output).await?;
        let chunk = (self.bytes_per_sec / 20).clamp(1, 256 * 1024) as usize;
        let mut buf = vec![0; chunk];
        let mut left = limit;
        while left != 0 {
            while self.paused.load(Ordering::Acquire) {
                tokio::time::sleep(TICK).await;
            }
            let at = tokio::time::Instant::now();
            let n = source.read(&mut buf[..left.min(chunk)]).await?;
            if n == 0 {
                break;
            }
            sink.write_all(&buf[..n]).await?;
            left -= n;
            tokio::time::sleep_until(
                at + Duration::from_secs_f64(n as f64 / self.bytes_per_sec as f64),
            )
            .await;
        }
        sink.flush().await
    }

    /// Run `cmd` to its end, as `crate::keyframes::output_within` does.
    /// `limit` counts only the time it was not paused. Dropping the future
    /// kills the child, stopped or not.
    pub async fn output_within(&self, cmd: &mut Command, limit: Duration) -> Option<Output> {
        cmd.kill_on_drop(true);
        // SAFETY: one async-signal-safe system call between fork and exec.
        unsafe {
            cmd.pre_exec(|| {
                idle_disk_priority();
                Ok(())
            });
        }
        while self.paused.load(Ordering::Acquire) {
            tokio::time::sleep(TICK).await;
        }
        cmd.stdout(std::process::Stdio::piped());
        cmd.stderr(std::process::Stdio::piped());
        let child = crate::session::spawn_retrying_etxtbsy(cmd).await.ok()?;
        let pid = child.id()? as libc::pid_t;
        let mut done = std::pin::pin!(child.wait_with_output());
        let mut active = Duration::ZERO;
        let mut stopped = false;
        let mut last = tokio::time::Instant::now();
        loop {
            tokio::select! {
                out = &mut done => return out.ok(),
                () = tokio::time::sleep(TICK) => {}
            }
            let now = tokio::time::Instant::now();
            let paused = self.paused.load(Ordering::Acquire);
            if !paused {
                active += now - last;
            }
            last = now;
            if active >= limit {
                return None;
            }
            let allowed = active.as_secs_f64() * self.bytes_per_sec as f64;
            let stop = paused || bytes_read(pid).is_some_and(|read| read as f64 > allowed);
            if stop != stopped {
                // SAFETY: `pid` is our own child and not reaped yet: `done`,
                // which reaps it, has not resolved.
                unsafe {
                    libc::kill(pid, if stop { libc::SIGSTOP } else { libc::SIGCONT });
                }
                stopped = stop;
            }
        }
    }
}

/// Bytes the process has asked for, from any file system.
pub(crate) fn bytes_read(pid: libc::pid_t) -> Option<u64> {
    std::fs::read_to_string(format!("/proc/{pid}/io"))
        .ok()?
        .lines()
        .find_map(|l| l.strip_prefix("rchar: "))?
        .trim()
        .parse()
        .ok()
}

#[cfg(target_os = "linux")]
fn idle_disk_priority() {
    const WHO_PROCESS: libc::c_int = 1;
    const IDLE: libc::c_int = 3 << 13;
    // SAFETY: plain system call on this process; a refusal changes nothing.
    unsafe {
        libc::syscall(libc::SYS_ioprio_set, WHO_PROCESS, 0, IDLE);
    }
}

#[cfg(not(target_os = "linux"))]
fn idle_disk_priority() {}

/// The machine's one-minute load average (the host's, also in a container),
/// from `getloadavg(3)`: glibc reads the first number of /proc/loadavg, and
/// macOS has one too. `None` when the platform cannot say.
pub fn load() -> Option<f64> {
    let mut avg = [0f64; 1];
    // SAFETY: getloadavg writes at most the one double asked for.
    let n = unsafe { libc::getloadavg(avg.as_mut_ptr(), 1) };
    (n >= 1).then_some(avg[0])
}

/// CPU threads of the machine, whatever share of them this container has: the
/// load average counts against all of them.
pub fn machine_threads() -> usize {
    std::fs::read_to_string("/proc/cpuinfo")
        .map(|s| s.lines().filter(|l| l.starts_with("processor")).count())
        .ok()
        .filter(|n| *n > 0)
        .unwrap_or_else(|| std::thread::available_parallelism().map_or(1, |n| n.get()))
}

#[cfg(test)]
mod prefix_tests {
    use super::*;

    #[tokio::test]
    async fn opening_copy_stops_at_its_byte_limit_and_refuses_a_symlink() {
        let tmp = tempfile::tempdir().unwrap();
        let source = tmp.path().join("title.mkv");
        let prefix = tmp.path().join("prefix.mkv");
        let data: Vec<u8> = (0..600_000).map(|n| (n % 251) as u8).collect();
        tokio::fs::write(&source, &data).await.unwrap();
        let background = Background::new(20_000_000);
        background.pause(false);
        background
            .copy_prefix(&source, &prefix, 350_000)
            .await
            .unwrap();
        assert_eq!(tokio::fs::read(&prefix).await.unwrap(), data[..350_000]);

        let link = tmp.path().join("link.mkv");
        std::os::unix::fs::symlink(&source, &link).unwrap();
        let unrelated = tmp.path().join("unrelated.mkv");
        assert!(background.copy_prefix(&link, &unrelated, 8).await.is_err());
        assert!(!unrelated.exists());
    }
}

#[cfg(target_os = "linux")]
#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    fn sh(script: &str) -> Command {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", script]);
        cmd
    }

    #[tokio::test]
    async fn a_child_keeps_to_its_read_rate() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("film");
        std::fs::write(&file, vec![7u8; 30_000_000]).unwrap();
        // 900 MB, by a program that needs a while for it anyway.
        let mut cmd = Command::new("sha256sum");
        cmd.args(std::iter::repeat_n(&file, 30));
        let b = Background::new(300_000_000);
        b.pause(false);
        let started = Instant::now();
        let out = b.output_within(&mut cmd, Duration::from_secs(60)).await;
        assert!(out.unwrap().status.success());
        let took = started.elapsed();
        assert!(took > Duration::from_millis(2_000), "{took:?}");
    }

    #[tokio::test]
    async fn a_paused_job_starts_nothing_and_its_clock_stands_still() {
        let b = std::sync::Arc::new(Background::new(1 << 30));
        let job = b.clone();
        let run = tokio::spawn(async move {
            job.output_within(&mut sh("sleep 0.3"), Duration::from_secs(1))
                .await
        });
        // Longer than the job's own limit, before and during it.
        tokio::time::sleep(Duration::from_millis(1_200)).await;
        assert!(!run.is_finished());
        b.pause(false);
        assert!(run.await.unwrap().unwrap().status.success());
    }

    #[tokio::test]
    async fn dropping_the_job_kills_a_stopped_child() {
        let tmp = tempfile::tempdir().unwrap();
        let pidfile = tmp.path().join("pid");
        let b = std::sync::Arc::new(Background::new(1 << 30));
        b.pause(false);
        let (job, script) = (
            b.clone(),
            format!("echo $$ > {}; exec sleep 60", pidfile.display()),
        );
        let run = tokio::spawn(async move {
            job.output_within(&mut sh(&script), Duration::from_secs(60))
                .await
        });
        tokio::time::sleep(Duration::from_millis(300)).await;
        b.pause(true);
        tokio::time::sleep(Duration::from_millis(300)).await;
        let pid = std::fs::read_to_string(&pidfile)
            .unwrap()
            .trim()
            .to_string();
        let state = || {
            std::fs::read_to_string(format!("/proc/{pid}/stat"))
                .ok()
                .and_then(|s| s.rsplit(") ").next()?.chars().next())
        };
        assert_eq!(state(), Some('T'), "stopped while paused");
        run.abort();
        let _ = run.await;
        for _ in 0..50 {
            if matches!(state(), None | Some('Z')) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("still there: {:?}", state());
    }
}
