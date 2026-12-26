//! The text of a file's embedded subtitle tracks, for media-core's "find a
//! moment" index (`media_core::moments`).
//!
//! Why here: this service owns ffmpeg, the read-only library mount and
//! source-path confinement, and it knows when something is being transcoded.
//!
//! One request: one ffmpeg at `nice 19` that maps only the asked-for subtitle
//! streams and writes each as ASS, the one text format that keeps every
//! track's style names (they tell signs and songs from dialogue). No audio or
//! video is decoded, but a Matroska file interleaves subtitles with the film,
//! so the whole file is read, at most [`READ_RATE`] times playing speed. One
//! request at a time, and none while a session is transcoding or the box is
//! loaded; a session that starts meanwhile stops the reading. All three
//! answer 503 with a reason from [`media_core::moments::NOT_NOW`].

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use media_core::launch::{self, Tool};
use media_core::local_input::LOCAL_INPUT;
use tokio::sync::Semaphore;

use crate::concurrency::Limiter;
use crate::keyframes::output_within;

/// Streams one request may name.
pub const MAX_STREAMS: usize = 8;
/// Film seconds read per second: a two-hour film takes at least 72 s.
const READ_RATE: &str = "100";
const COPY_TIMEOUT: Duration = Duration::from_secs(15 * 60);
/// How often a running copy looks for a session.
const WATCH: Duration = Duration::from_secs(1);
/// More text than any film's subtitles; a larger one is not read.
const MAX_TEXT_BYTES: u64 = 5 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct Subtext {
    ffmpeg_bin: String,
    slot: Arc<Semaphore>,
    /// One-minute load average above which nothing is started.
    max_load: f64,
}

impl Subtext {
    pub fn new(ffmpeg_bin: &str, max_load: f64) -> Self {
        Subtext {
            ffmpeg_bin: ffmpeg_bin.to_string(),
            slot: Arc::new(Semaphore::new(1)),
            max_load,
        }
    }

    /// `MOMENTS_MAX_LOAD`, or three quarters of the machine's threads. The
    /// load average is the whole machine's, containers and Plex included.
    pub fn from_env(ffmpeg_bin: &str) -> Self {
        let max_load = std::env::var("MOMENTS_MAX_LOAD")
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or_else(|| machine_threads() as f64 * 0.75);
        Subtext::new(ffmpeg_bin, max_load)
    }

    /// The text of each stream (`None` where there is none), or why not now.
    pub async fn copy(
        &self,
        path: &str,
        streams: &[i64],
        sessions: &Limiter,
    ) -> Result<Vec<Option<String>>, &'static str> {
        let transcoding = || sessions.active().0 > 0;
        if transcoding() {
            return Err("transcoding");
        }
        if crate::subs::background::load().is_some_and(|l| l > self.max_load) {
            return Err("box_busy");
        }
        let _slot = self.slot.try_acquire().map_err(|_| "subtext_busy")?;
        let Ok(dir) = TempDir::new() else {
            tracing::warn!("subtext: no temp dir");
            return Ok(vec![None; streams.len()]);
        };
        let args = args(path, streams, dir.path());
        let Ok(mut cmd) = launch::niced(Tool::Ffmpeg, &self.ffmpeg_bin, &args) else {
            return Ok(vec![None; streams.len()]);
        };
        cmd.stdout(std::process::Stdio::null());
        cmd.stderr(std::process::Stdio::piped());
        let copying = output_within(&mut cmd, COPY_TIMEOUT);
        let session_started = async {
            while !transcoding() {
                tokio::time::sleep(WATCH).await;
            }
        };
        tokio::select! {
            out = copying => match out {
                Some(out) if out.status.success() => {}
                // What was written before a damaged end is still good text.
                Some(out) => tracing::debug!(
                    stderr = %String::from_utf8_lossy(&out.stderr).chars().take(200).collect::<String>(),
                    "subtext: ffmpeg failed"
                ),
                None => tracing::warn!("subtext: ffmpeg timed out or did not start"),
            },
            // Dropping the copy kills it.
            () = session_started => return Err("transcoding"),
        }
        let mut texts = Vec::with_capacity(streams.len());
        for n in 0..streams.len() {
            texts.push(read(&dir.path().join(format!("{n}.ass"))).await);
        }
        Ok(texts)
    }
}

pub(crate) fn args(path: &str, streams: &[i64], dir: &Path) -> Vec<String> {
    let mut args: Vec<String> = ["-nostdin", "-v", "error", "-y", "-readrate", READ_RATE]
        .into_iter()
        .chain(LOCAL_INPUT)
        .chain(["-i"])
        .map(String::from)
        .collect();
    args.push(launch::file_arg(path));
    for (n, stream) in streams.iter().enumerate() {
        args.extend(["-map", &format!("0:{stream}"), "-c:s", "ass", "-f", "ass"].map(String::from));
        args.push(dir.join(format!("{n}.ass")).to_string_lossy().into_owned());
    }
    args
}

async fn read(path: &Path) -> Option<String> {
    let size = tokio::fs::metadata(path).await.ok()?.len();
    if size == 0 || size > MAX_TEXT_BYTES {
        return None;
    }
    let bytes = tokio::fs::read(path).await.ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

/// The machine's, not this container's share; without /proc (macOS) what the
/// system reports.
fn machine_threads() -> usize {
    std::fs::read_to_string("/proc/stat")
        .map(|s| {
            s.lines()
                .filter(|l| l.starts_with("cpu") && !l.starts_with("cpu "))
                .count()
        })
        .ok()
        .filter(|n| *n > 0)
        .unwrap_or_else(|| std::thread::available_parallelism().map_or(1, |n| n.get()))
}

/// A private directory in the temp dir, removed on drop.
struct TempDir(std::path::PathBuf);

impl TempDir {
    fn new() -> std::io::Result<Self> {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("subtext-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&dir)?;
        Ok(TempDir(dir))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::concurrency::Caps;
    use std::os::unix::fs::PermissionsExt;

    fn idle() -> Limiter {
        Limiter::new(Caps {
            max_total: 2,
            max_cpu: 1,
        })
    }

    /// An `ffmpeg` that writes its arguments' output files and, last, sleeps.
    fn stub(dir: &Path, body: &str) -> Subtext {
        let bin = dir.join("ffmpeg");
        std::fs::write(&bin, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        Subtext::new(&bin.to_string_lossy(), f64::INFINITY)
    }

    const WRITE: &str = r#"for a in "$@"; do case "$a" in */0.ass) echo first > "$a";; */1.ass) : > "$a";; esac; done"#;

    #[tokio::test]
    async fn each_stream_gives_its_text_or_none() {
        let tmp = tempfile::tempdir().unwrap();
        let s = stub(tmp.path(), WRITE);
        let texts = s.copy("/m/a.mkv", &[3, 4], &idle()).await.unwrap();
        assert_eq!(texts, [Some("first\n".to_string()), None]);
    }

    #[tokio::test]
    async fn what_a_failed_copy_wrote_is_kept() {
        let tmp = tempfile::tempdir().unwrap();
        let s = stub(tmp.path(), &format!("{WRITE}; exit 1"));
        let texts = s.copy("/m/a.mkv", &[3], &idle()).await.unwrap();
        assert_eq!(texts, [Some("first\n".to_string())]);
    }

    #[tokio::test]
    async fn a_session_a_loaded_box_and_another_copy_all_put_it_off() {
        let tmp = tempfile::tempdir().unwrap();
        let s = stub(tmp.path(), "exec sleep 30");
        let sessions = idle();
        let permit = sessions.try_acquire(false).unwrap();
        assert_eq!(s.copy("/a", &[1], &sessions).await, Err("transcoding"));
        drop(permit);

        // No load average is below zero, so this limit is over on any
        // machine that has one: Linux and macOS both do.
        let loaded = Subtext::new("ffmpeg", -1.0);
        assert_eq!(loaded.copy("/a", &[1], &sessions).await, Err("box_busy"));

        let (first, second) = tokio::join!(s.copy("/a", &[1], &sessions), async {
            tokio::time::sleep(Duration::from_millis(200)).await;
            let second = s.copy("/a", &[1], &sessions).await;
            // A film starts: the running copy gives way.
            let permit = sessions.try_acquire(false).unwrap();
            tokio::time::sleep(WATCH * 2).await;
            drop(permit);
            second
        });
        assert_eq!((first, second), (Err("transcoding"), Err("subtext_busy")));
        assert!(
            ["transcoding", "box_busy", "subtext_busy"]
                .iter()
                .all(|r| media_core::moments::NOT_NOW.contains(r))
        );
    }

    #[test]
    fn the_default_load_limit_counts_the_threads_this_machine_has() {
        // Never fewer than this process may use: off Linux it was a guess of
        // 4, a limit of 3 whatever the machine.
        let usable = std::thread::available_parallelism().map_or(1, |n| n.get());
        assert!(machine_threads() >= usable, "{}", machine_threads());
    }

    #[test]
    fn only_the_named_streams_are_mapped_and_nothing_is_decoded_for_them() {
        let args = args("/m/a.mkv", &[3, 5], Path::new("/t"));
        launch::check(Tool::Ffmpeg, &args).unwrap();
        assert_eq!(
            args.join(" "),
            format!(
                "-nostdin -v error -y -readrate 100 {} -i /m/a.mkv \
                 -map 0:3 -c:s ass -f ass /t/0.ass -map 0:5 -c:s ass -f ass /t/1.ass",
                LOCAL_INPUT.join(" ")
            )
        );
    }
}
