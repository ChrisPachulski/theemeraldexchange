//! Duplicate-episode gate: flags two episode slots of one show whose files
//! hold the same recording.
//!
//! Why here: Sonarr sees only a release name at grab and import time, and a
//! mislabelled post (a copy of S12E02 named S05E02) passes every name check.
//! The first point where the content itself can be compared is after import,
//! when the scanner has indexed the file. So this pass gives every episode file
//! a small perceptual audio fingerprint and compares it with the other episode
//! files of the same show. A match is FLAGGED (a log line, a row in
//! `episode_duplicate_flags`, the admin read endpoint); nothing is ever moved,
//! deleted or unlinked, because only a person can tell which of the two slots
//! holds the wrong file.
//!
//! What it cannot see: a wrong file whose content is unique in the library (a
//! different programme filed under a slot, like a celebrity special imported as
//! S01E01). That needs the episode's text (subtitles or a transcript against
//! the episode overview), not a fingerprint. It also misses a copy whose audio
//! is shifted against the original by more than [`MAX_SHIFT_FRAMES`] (a long
//! extra pre-roll), and files under [`MIN_DURATION_MS`].
//!
//! The fingerprint: two windows of the first audio stream, decoded by ffmpeg
//! to mono 5512 Hz PCM. The first is 12 s at min(4 min, 30 %) of the duration,
//! past cold opens and theme songs and always in the first half. The second is
//! centred on 75 % of the duration with no absolute cap, so it lands in a
//! different part of the programme from the first even in a 22-minute
//! cartoon made of two 11-minute segments: two episodes that share their
//! first segment (Dragon Tales pairs one segment with different partners)
//! agree in the first window only and are not one recording. The second
//! window is a wider span (12 s plus up to 30 s either side) searched for the
//! best alignment, because a copy with a different running time (an extra
//! credit sequence or sponsor card at the end) moves the 75 % point by three
//! quarters of the difference. Each window becomes
//! one 32-bit word per 93 ms hop: the sign of the change, frame to frame, of
//! the energy difference between neighbouring bands of 33 log-spaced bands
//! from 300 Hz to 2 kHz (Haitsma and Kalker's robust hash). A different encode,
//! bitrate or gain of the same recording keeps most bits; unrelated audio
//! differs in about half. Two files match when BOTH windows align with a bit
//! error rate at most [`MAX_BER`] at offsets that agree within
//! [`MAX_OFFSET_DRIFT_MS`], so one shared segment (a theme, a recap, a whole
//! first segment) is not enough.
//!
//! Cost on the NAS: about 3.5 KB stored per file, and at most 84 s of stream
//! read per file once (input seeking reads only the windows). The pass runs
//! one file at a time with a pause between files, yields to a running scan, and only ever
//! fingerprints files that have none for the current [`FINGERPRINT_RULE`] or whose
//! size or mtime changed, so after the first pass it only touches new imports.

use std::collections::HashSet;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde::Serialize;
use std::ffi::OsString;
use std::process::Command;

use crate::db::Db;
use crate::launch;

/// Version of the fingerprint recipe. Bumping it re-fingerprints every file
/// once and drops flags found under the old recipe. Rule 1 put both windows
/// in the first 8 minutes, which flagged two-segment episodes that share
/// their first segment; rule 2 moves the second window to 75 %.
pub const FINGERPRINT_RULE: i64 = 2;
/// PCM rate the windows are decoded to.
pub const SAMPLE_RATE: u32 = 5512;
/// Analysis frame (371 ms) and hop (93 ms), in samples.
pub(crate) const FRAME: usize = 2048;
pub(crate) const HOP: usize = 512;
/// Length of the first window, and the least overlap the second accepts.
pub const WINDOW_SECS: u32 = 12;
/// Band layout of the hash: 33 bands give 32 neighbour differences per frame.
const BANDS: usize = 33;
const BAND_LO_HZ: f64 = 300.0;
const BAND_HI_HZ: f64 = 2000.0;
/// First window start as (cap, fraction of duration): the start is the smaller.
const FIRST_START: (u64, f64) = (240_000, 0.3);
/// Centre of the second window, as a fraction of the duration (no cap).
const SECOND_CENTRE: f64 = 0.75;
/// Search room either side of the second window's 12 s, as (cap, fraction of
/// duration): the smaller. 30 s keeps copies whose running times differ by up
/// to 80 s comparable there.
const SECOND_SLACK: (u64, f64) = (30_000, 0.05);
/// Files shorter than this are not fingerprinted (no room for two windows
/// clear of the opening).
pub const MIN_DURATION_MS: u64 = 60_000;
/// Largest content shift searched in the first window, in hops (about 5.6 s).
pub const MAX_SHIFT_FRAMES: i32 = 60;
/// Fewest aligned words the first window accepts (about 6 s).
pub const MIN_OVERLAP_FRAMES: usize = 64;
/// Fewest aligned words the second window accepts: a full 12 s window
/// (`WINDOW_SECS` of hops), so its wider search never rests on a sliver.
pub const SPAN_MIN_OVERLAP_FRAMES: usize = 128;
/// Highest bit error rate still read as the same recording, per window.
/// Measured for rule 2 on 1,808 real files of twelve series (2026-11-29,
/// about 240,000 same-show pairs): copies of one recording from different
/// releases scored at most 0.28 in either window, both Bake Off canary copies
/// 0.00; every unrelated pair had its worse window at 0.40 or above. The second
/// window's wider search alone reached 0.32 once on unrelated audio (two
/// series finales), which the first window then rejected, so the threshold
/// stays where rule 1 put it.
pub const MAX_BER: f32 = 0.32;
/// Most the two windows' content offsets may disagree and still be one copy.
/// The windows sit about half the runtime apart, and two releases of one
/// episode differ there by a re-timed act break or bumper: measured up to
/// 17.3 s on real pairs (2026-11-29). 30 s matches the second window's search
/// room; unrelated audio never gets this far, because both windows must
/// already align under [`MAX_BER`].
pub const MAX_OFFSET_DRIFT_MS: i64 = 30_000;
/// RMS (full scale 1.0) under which a window counts as silence: a silent
/// window hashes to all zeros and would match every other silent window.
pub(crate) const SILENCE_RMS: f64 = 0.003;
/// Wall-clock cap for one ffmpeg window decode.
const DECODE_TIMEOUT: Duration = Duration::from_secs(90);

/// Wait after boot before the first pass, so the boot scan claims the share
/// first.
pub const BOOT_DELAY: Duration = Duration::from_secs(180);
/// Pause between two files.
pub const PACE: Duration = Duration::from_millis(500);
/// How often a paused pass re-checks whether the scan has finished.
pub const SCAN_POLL: Duration = Duration::from_secs(5);
/// Wait between two passes; a new import is fingerprinted within one idle
/// period of the scan that indexed it.
pub const IDLE: Duration = Duration::from_secs(15 * 60);
/// Files between two progress lines of a pass; a first pass over a large
/// library runs for hours and is otherwise silent between its start and end.
pub const PROGRESS_EVERY: u64 = 500;

/// Knobs for [`run_pass`]; tests shrink the waits to zero.
#[derive(Debug, Clone, Copy)]
pub struct Pacing {
    pub pace: Duration,
    pub scan_poll: Duration,
}

impl Default for Pacing {
    fn default() -> Self {
        Pacing {
            pace: PACE,
            scan_poll: SCAN_POLL,
        }
    }
}

/// Where one window sits in a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WindowSpec {
    pub start_ms: u64,
    pub len_ms: u64,
}

/// The two windows of one file. A `None` window was silent or too short to
/// hash, and such a file is never compared.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fingerprint {
    pub starts_ms: [u64; 2],
    pub windows: [Option<Vec<u32>>; 2],
}

/// A comparison that read as the same recording.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Match {
    pub ber: [f32; 2],
    /// Where b's content sits relative to a's (b time minus a time), from the
    /// first window.
    pub offset_ms: i64,
}

/// The two windows of a file of `duration_ms`, or `None` when it is too short.
pub fn window_plan(duration_ms: u64) -> Option<[WindowSpec; 2]> {
    if duration_ms < MIN_DURATION_MS {
        return None;
    }
    let part = |fraction: f64| (duration_ms as f64 * fraction) as u64;
    let window_ms = u64::from(WINDOW_SECS) * 1000;
    let slack = SECOND_SLACK.0.min(part(SECOND_SLACK.1));
    let second_len = window_ms + 2 * slack;
    Some([
        WindowSpec {
            start_ms: FIRST_START.0.min(part(FIRST_START.1)),
            len_ms: window_ms,
        },
        WindowSpec {
            start_ms: part(SECOND_CENTRE).saturating_sub(second_len / 2),
            len_ms: second_len,
        },
    ])
}

/// In-place iterative radix-2 FFT over `FRAME` points.
struct Fft {
    cos: Vec<f64>,
    sin: Vec<f64>,
    rev: Vec<usize>,
}

impl Fft {
    fn new(n: usize) -> Self {
        let bits = n.trailing_zeros();
        let rev = (0..n)
            .map(|i| i.reverse_bits() >> (usize::BITS - bits))
            .collect();
        let (cos, sin) = (0..n / 2)
            .map(|k| {
                let angle = -2.0 * std::f64::consts::PI * k as f64 / n as f64;
                (angle.cos(), angle.sin())
            })
            .unzip();
        Fft { cos, sin, rev }
    }

    fn run(&self, re: &mut [f64], im: &mut [f64]) {
        let n = re.len();
        for i in 0..n {
            let j = self.rev[i];
            if i < j {
                re.swap(i, j);
                im.swap(i, j);
            }
        }
        let mut len = 2;
        while len <= n {
            let step = n / len;
            for start in (0..n).step_by(len) {
                for k in 0..len / 2 {
                    let (wr, wi) = (self.cos[k * step], self.sin[k * step]);
                    let (a, b) = (start + k, start + k + len / 2);
                    let tr = re[b] * wr - im[b] * wi;
                    let ti = re[b] * wi + im[b] * wr;
                    re[b] = re[a] - tr;
                    im[b] = im[a] - ti;
                    re[a] += tr;
                    im[a] += ti;
                }
            }
            len <<= 1;
        }
    }
}

/// FFT bin edges of the hash bands.
fn band_edges() -> [usize; BANDS + 1] {
    let mut edges = [0usize; BANDS + 1];
    for (k, edge) in edges.iter_mut().enumerate() {
        let hz = BAND_LO_HZ * (BAND_HI_HZ / BAND_LO_HZ).powf(k as f64 / BANDS as f64);
        *edge = (hz * FRAME as f64 / SAMPLE_RATE as f64).round() as usize;
    }
    edges
}

/// The hash itself, one analysis frame at a time: feed consecutive frames of
/// [`FRAME`] samples that each start [`HOP`] after the last, and every frame
/// but the first yields one 32-bit word. Shared with `marker_detect`, which
/// streams whole regions through it.
pub(crate) struct WordHasher {
    fft: Fft,
    hann: Vec<f64>,
    edges: [usize; BANDS + 1],
    re: Vec<f64>,
    im: Vec<f64>,
    previous: Option<[f64; BANDS]>,
}

impl WordHasher {
    pub(crate) fn new() -> Self {
        WordHasher {
            fft: Fft::new(FRAME),
            hann: (0..FRAME)
                .map(|i| 0.5 - 0.5 * (2.0 * std::f64::consts::PI * i as f64 / FRAME as f64).cos())
                .collect(),
            edges: band_edges(),
            re: vec![0.0; FRAME],
            im: vec![0.0; FRAME],
            previous: None,
        }
    }

    /// Hash the next frame (`FRAME` samples from `samples`, in order).
    pub(crate) fn push_frame(&mut self, samples: impl Iterator<Item = i16>) -> Option<u32> {
        self.im.fill(0.0);
        self.re.fill(0.0);
        for ((slot, sample), window) in self.re.iter_mut().zip(samples).zip(&self.hann) {
            *slot = sample as f64 * window;
        }
        self.fft.run(&mut self.re, &mut self.im);
        let mut bands = [0.0f64; BANDS];
        for (m, band) in bands.iter_mut().enumerate() {
            *band = (self.edges[m]..self.edges[m + 1].max(self.edges[m] + 1))
                .map(|bin| self.re[bin] * self.re[bin] + self.im[bin] * self.im[bin])
                .sum();
        }
        let word = self.previous.map(|prev| {
            let mut word = 0u32;
            for m in 0..BANDS - 1 {
                let delta = (bands[m] - bands[m + 1]) - (prev[m] - prev[m + 1]);
                if delta > 0.0 {
                    word |= 1 << m;
                }
            }
            word
        });
        self.previous = Some(bands);
        word
    }
}

/// Hash one window of mono PCM at [`SAMPLE_RATE`]. `None` for a silent window
/// or one too short for [`MIN_OVERLAP_FRAMES`] words.
pub fn hash_window(pcm: &[i16]) -> Option<Vec<u32>> {
    if pcm.len() < FRAME {
        return None;
    }
    let energy: f64 = pcm.iter().map(|&s| (s as f64 / 32768.0).powi(2)).sum();
    if (energy / pcm.len() as f64).sqrt() < SILENCE_RMS {
        return None;
    }
    let mut hasher = WordHasher::new();
    let mut words = Vec::with_capacity((pcm.len() - FRAME) / HOP + 1);
    for start in (0..=pcm.len() - FRAME).step_by(HOP) {
        if let Some(word) = hasher.push_frame(pcm[start..start + FRAME].iter().copied()) {
            words.push(word);
        }
    }
    (words.len() >= MIN_OVERLAP_FRAMES).then_some(words)
}

/// Best alignment of two hashed first windows: `(bit error rate, shift)`
/// where `a[i]` lines up with `b[i + shift]`, over shifts up to
/// [`MAX_SHIFT_FRAMES`] that keep at least [`MIN_OVERLAP_FRAMES`] words.
pub fn best_alignment(a: &[u32], b: &[u32]) -> Option<(f32, i32)> {
    align(a, b, MAX_SHIFT_FRAMES, MIN_OVERLAP_FRAMES)
}

/// Best alignment of two second-window spans: every shift that keeps at least
/// [`SPAN_MIN_OVERLAP_FRAMES`] words.
pub fn best_span_alignment(a: &[u32], b: &[u32]) -> Option<(f32, i32)> {
    let reach = a.len().max(b.len()) as i32;
    align(a, b, reach, SPAN_MIN_OVERLAP_FRAMES)
}

fn align(a: &[u32], b: &[u32], max_shift: i32, min_overlap: usize) -> Option<(f32, i32)> {
    let mut best: Option<(f32, i32)> = None;
    for shift in -max_shift..=max_shift {
        let (ai, bi) = if shift >= 0 {
            (0, shift as usize)
        } else {
            (shift.unsigned_abs() as usize, 0)
        };
        if ai >= a.len() || bi >= b.len() {
            continue;
        }
        let len = (a.len() - ai).min(b.len() - bi);
        if len < min_overlap {
            continue;
        }
        let errors: u32 = a[ai..ai + len]
            .iter()
            .zip(&b[bi..bi + len])
            .map(|(x, y)| (x ^ y).count_ones())
            .sum();
        let ber = errors as f32 / (len * 32) as f32;
        if best.is_none_or(|(b, _)| ber < b) {
            best = Some((ber, shift));
        }
    }
    best
}

/// Milliseconds per hop, as a ratio, for offset arithmetic.
fn shift_ms(shift: i32) -> i64 {
    shift as i64 * HOP as i64 * 1000 / SAMPLE_RATE as i64
}

/// Compare two files. `Some` only when both windows of both files hashed,
/// both align under [`MAX_BER`], and the two content offsets agree. The
/// cheap first window is checked first; the span search runs only after it
/// matched.
pub fn compare(a: &Fingerprint, b: &Fingerprint) -> Option<Match> {
    let mut ber = [0.0f32; 2];
    let mut offsets = [0i64; 2];
    for w in 0..2 {
        let (wa, wb) = (a.windows[w].as_ref()?, b.windows[w].as_ref()?);
        let (window_ber, shift) = if w == 0 {
            best_alignment(wa, wb)?
        } else {
            best_span_alignment(wa, wb)?
        };
        if window_ber > MAX_BER {
            return None;
        }
        ber[w] = window_ber;
        offsets[w] = b.starts_ms[w] as i64 - a.starts_ms[w] as i64 + shift_ms(shift);
    }
    ((offsets[0] - offsets[1]).abs() <= MAX_OFFSET_DRIFT_MS).then_some(Match {
        ber,
        offset_ms: offsets[0],
    })
}

/// Little-endian blob of a hashed window, and back.
pub(crate) fn to_blob(words: &[u32]) -> Vec<u8> {
    words.iter().flat_map(|w| w.to_le_bytes()).collect()
}

pub(crate) fn from_blob(blob: &[u8]) -> Vec<u32> {
    blob.chunks_exact(4)
        .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect()
}

/// Held for the length of one ffmpeg decode by every background pass that
/// decodes library audio (this gate and `marker_pass`), so the passes
/// together never run more than one decode at a time.
pub(crate) static DECODE_SLOT: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// ffmpeg's arguments to decode `window` of `path`'s first audio stream.
pub(crate) fn decode_args(path: &Path, window: WindowSpec) -> Vec<OsString> {
    let secs = |ms: u64| format!("{:.3}", ms as f64 / 1000.0);
    let mut args: Vec<OsString> = ["-nostdin", "-v", "error", "-ss"].map(Into::into).into();
    args.push(secs(window.start_ms).into());
    args.extend(crate::local_input::LOCAL_INPUT.map(OsString::from));
    args.push("-i".into());
    args.push(launch::file_operand(path));
    args.extend(["-t".into(), secs(window.len_ms).into()]);
    args.extend(["-map", "0:a:0", "-vn", "-sn", "-dn", "-ac", "1", "-ar"].map(OsString::from));
    args.push(SAMPLE_RATE.to_string().into());
    args.extend(["-f", "s16le", "pipe:1"].map(OsString::from));
    args
}

/// Decode one window of the first audio stream to mono PCM with `ffmpeg_bin`.
pub async fn decode_window(
    ffmpeg_bin: &str,
    path: &Path,
    window: WindowSpec,
) -> Result<Vec<i16>, String> {
    let mut cmd = launch::std_command(launch::Tool::Ffmpeg, ffmpeg_bin, &decode_args(path, window))
        .map_err(|e| format!("ffmpeg spawn failed: {e}"))?;
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let out = tokio::task::spawn_blocking(move || run_reaped(cmd, DECODE_TIMEOUT))
        .await
        .map_err(|e| format!("ffmpeg task failed: {e}"))??;
    if out.peak_kb > PEAK_RSS_LOG_KB {
        tracing::warn!(
            path = %path.display(),
            start_ms = window.start_ms,
            peak_rss_mb = out.peak_kb / 1024,
            "duplicate gate: ffmpeg window decode peaked high"
        );
    }
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(format!(
            "ffmpeg exited {}: {}",
            out.status,
            err.trim().chars().take(300).collect::<String>()
        ));
    }
    Ok(out
        .stdout
        .chunks_exact(2)
        .map(|c| i16::from_le_bytes([c[0], c[1]]))
        .collect())
}

/// A decode child's peak resident memory, in kB, past which it is logged.
/// A window peaks at 29-55 MB (live and measured, 2026-11-29); the one in
/// flight at the 2026-11-29 OOM kill held 210 MB, and nothing said why.
pub(crate) const PEAK_RSS_LOG_KB: libc::c_long = 150 * 1024;

/// What a child run by [`run_reaped`] left.
pub(crate) struct Reaped<T = Vec<u8>> {
    pub(crate) status: std::process::ExitStatus,
    /// What the stdout sink made of the child's output (the bytes themselves
    /// for [`run_reaped`]).
    pub(crate) stdout: T,
    pub(crate) stderr: Vec<u8>,
    /// Its peak resident memory in kB (`ru_maxrss`).
    pub(crate) peak_kb: libc::c_long,
    /// User plus system CPU time it used, in milliseconds.
    pub(crate) cpu_ms: u64,
}

/// Run `cmd` to its end, its stdout and stderr read whole, and reap it with
/// `wait4` for its peak resident memory, which tokio's own reaping drops.
/// SIGKILLed past `limit`. Blocking: the caller runs it on a blocking thread.
/// Only this function reaps the child, so the kill can never reach a pid
/// reused by another process.
fn run_reaped(cmd: Command, limit: Duration) -> Result<Reaped, String> {
    run_reaped_with(
        cmd,
        limit,
        None,
        None,
        Vec::new(),
        |buf: &mut Vec<u8>, chunk| buf.extend_from_slice(chunk),
    )
}

/// [`run_reaped`] with the child's stdout streamed through `feed` into `sink`
/// as it arrives (so a long decode is never held whole), and the child's
/// scheduling priority lowered by `nice` when given, its disk priority with
/// it. While `pause` is set the child is stopped; that time is not counted
/// against `limit`.
pub(crate) fn run_reaped_with<T, F>(
    mut cmd: Command,
    limit: Duration,
    nice: Option<libc::c_int>,
    pause: Option<&AtomicBool>,
    sink: T,
    feed: F,
) -> Result<Reaped<T>, String>
where
    T: Send + 'static,
    F: FnMut(&mut T, &[u8]) + Send + 'static,
{
    use std::os::unix::process::ExitStatusExt;
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("ffmpeg spawn failed: {e}"))?;
    let pid = child.id() as libc::pid_t;
    if let Some(nice) = nice {
        // SAFETY: pid is this process's own child, not yet reaped. A refusal
        // only leaves the child at the parent's priority.
        unsafe { libc::setpriority(libc::PRIO_PROCESS, pid as libc::id_t, nice) };
        // The idle disk class (3 << 13) for that process (1): served only when
        // nobody else reads.
        #[cfg(target_os = "linux")]
        // SAFETY: as above; the call takes three integers.
        unsafe {
            libc::syscall(libc::SYS_ioprio_set, 1, pid, 3 << 13)
        };
    }
    let stdout = drain_into(child.stdout.take(), sink, feed);
    let stderr = drain(child.stderr.take());
    let started = std::time::Instant::now();
    let mut killed = false;
    let mut stopped: Option<std::time::Instant> = None;
    let mut idle = Duration::ZERO;
    let (raw, usage) = loop {
        let mut raw: libc::c_int = 0;
        // SAFETY: an all-zero rusage is a valid value of the plain C struct.
        let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
        // SAFETY: pid is this process's own child, not yet reaped; the
        // pointers are to live locals.
        let got = unsafe { libc::wait4(pid, &mut raw, libc::WNOHANG, &mut usage) };
        if got == pid {
            break (raw, usage);
        }
        if got < 0 {
            let e = std::io::Error::last_os_error();
            if e.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(format!("ffmpeg wait failed: {e}"));
        }
        match (pause.is_some_and(|p| p.load(Ordering::Relaxed)), stopped) {
            (true, None) => {
                // SAFETY: as for the kill below.
                unsafe { libc::kill(pid, libc::SIGSTOP) };
                stopped = Some(std::time::Instant::now());
            }
            (false, Some(since)) => {
                // SAFETY: as for the kill below.
                unsafe { libc::kill(pid, libc::SIGCONT) };
                idle += since.elapsed();
                stopped = None;
            }
            _ => {}
        }
        if !killed && stopped.is_none() && started.elapsed().saturating_sub(idle) > limit {
            // SAFETY: wait4 just reported the child still unreaped, so pid
            // is still this child's.
            unsafe { libc::kill(pid, libc::SIGKILL) };
            killed = true;
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    let stdout = stdout
        .join()
        .map_err(|_| "ffmpeg output reader panicked".to_string())?;
    let stderr = stderr.join().unwrap_or_default();
    if killed {
        return Err(format!("ffmpeg timed out after {}s", limit.as_secs()));
    }
    // ru_maxrss is in kB on Linux and in bytes on macOS.
    let peak_kb = if cfg!(target_os = "macos") {
        usage.ru_maxrss / 1024
    } else {
        usage.ru_maxrss
    };
    let millis = |t: libc::timeval| t.tv_sec as u64 * 1000 + t.tv_usec as u64 / 1000;
    Ok(Reaped {
        status: std::process::ExitStatus::from_raw(raw),
        stdout,
        stderr,
        peak_kb,
        cpu_ms: millis(usage.ru_utime) + millis(usage.ru_stime),
    })
}

/// Read a child's pipe to its end on its own thread, each chunk handed to
/// `feed` with `sink`; the thread returns the sink.
fn drain_into<R, T, F>(pipe: Option<R>, mut sink: T, mut feed: F) -> std::thread::JoinHandle<T>
where
    R: std::io::Read + Send + 'static,
    T: Send + 'static,
    F: FnMut(&mut T, &[u8]) + Send + 'static,
{
    std::thread::spawn(move || {
        if let Some(mut pipe) = pipe {
            let mut chunk = vec![0u8; 64 * 1024];
            loop {
                match pipe.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(n) => feed(&mut sink, &chunk[..n]),
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                    Err(_) => break,
                }
            }
        }
        sink
    })
}

/// Read a child's pipe to its end on its own thread.
fn drain<R: std::io::Read + Send + 'static>(pipe: Option<R>) -> std::thread::JoinHandle<Vec<u8>> {
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut pipe) = pipe {
            let _ = pipe.read_to_end(&mut buf);
        }
        buf
    })
}

/// Fingerprint one file of `duration_ms`. `Err` when it is too short or a decode
/// failed.
pub async fn fingerprint_file(
    ffmpeg_bin: &str,
    path: &Path,
    duration_ms: u64,
) -> Result<Fingerprint, String> {
    let plan = window_plan(duration_ms).ok_or_else(|| "too short or no duration".to_string())?;
    let _slot = DECODE_SLOT.lock().await;
    let mut windows = [None, None];
    for (w, spec) in plan.iter().enumerate() {
        windows[w] = hash_window(&decode_window(ffmpeg_bin, path, *spec).await?);
    }
    Ok(Fingerprint {
        starts_ms: [plan[0].start_ms, plan[1].start_ms],
        windows,
    })
}

/// What one pass did. `candidates` = files selected; each ends up in exactly one
/// of `fingerprinted` / `failed` / `skipped`. `flagged` counts pairs newly flagged.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize)]
pub struct PassReport {
    pub candidates: u64,
    pub fingerprinted: u64,
    pub failed: u64,
    pub skipped: u64,
    pub compared: u64,
    pub flagged: u64,
}

impl PassReport {
    /// Files the pass is finished with, whatever the outcome.
    pub fn processed(&self) -> u64 {
        self.fingerprinted + self.failed + self.skipped
    }
}

/// Whether a progress line is due once `processed` files are done.
pub(crate) fn progress_due(processed: u64) -> bool {
    processed > 0 && processed.is_multiple_of(PROGRESS_EVERY)
}

/// Files per minute over `elapsed` (one decimal), and the whole minutes left
/// at that rate for the rest of `total`; `None` before anything is measured.
pub(crate) fn pass_rate(processed: u64, total: u64, elapsed: Duration) -> Option<(f64, u64)> {
    let minutes = elapsed.as_secs_f64() / 60.0;
    if processed == 0 || minutes <= 0.0 {
        return None;
    }
    let per_min = processed as f64 / minutes;
    let left = total.saturating_sub(processed);
    Some((
        (per_min * 10.0).round() / 10.0,
        (left as f64 / per_min).ceil() as u64,
    ))
}

/// Episode files with no current fingerprint, as `(show_id, file_id, path, size, mtime, duration_secs)`,
/// grouped by show.
type Candidate = (i64, i64, String, i64, String, Option<i64>);

async fn candidates(db: &Db) -> Result<Vec<Candidate>, sqlx::Error> {
    sqlx::query_as::<_, Candidate>(
        "SELECT DISTINCT e.show_id, mf.id, mf.path, mf.size_bytes, mf.mtime, mf.duration_secs \
         FROM episodes e JOIN media_files mf ON mf.id = e.file_id \
         LEFT JOIN media_fingerprints fp ON fp.file_id = mf.id \
         WHERE fp.file_id IS NULL OR fp.rule <> ? \
            OR fp.size_bytes <> mf.size_bytes OR fp.mtime <> mf.mtime \
         ORDER BY e.show_id, mf.id",
    )
    .bind(FINGERPRINT_RULE)
    .fetch_all(&db.pool)
    .await
}

/// Store a file's fingerprint (or its failure) and drop the flags it was part
/// of, in one transaction, so a re-fingerprinted file is re-judged from scratch.
async fn store(
    db: &Db,
    file_id: i64,
    size_bytes: i64,
    mtime: &str,
    result: &Result<Fingerprint, String>,
) -> Result<(), sqlx::Error> {
    let (starts, blobs, error) = match result {
        Ok(fp) => (
            [Some(fp.starts_ms[0] as i64), Some(fp.starts_ms[1] as i64)],
            [
                fp.windows[0].as_deref().map(to_blob),
                fp.windows[1].as_deref().map(to_blob),
            ],
            None,
        ),
        Err(e) => ([None, None], [None, None], Some(e.as_str())),
    };
    let mut tx = db.pool.begin().await?;
    sqlx::query("DELETE FROM episode_duplicate_flags WHERE file_id = ? OR other_file_id = ?")
        .bind(file_id)
        .bind(file_id)
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "INSERT INTO media_fingerprints \
         (file_id, rule, size_bytes, mtime, start_a_ms, fp_a, start_b_ms, fp_b, error, computed_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?) \
         ON CONFLICT(file_id) DO UPDATE SET rule = excluded.rule, \
         size_bytes = excluded.size_bytes, mtime = excluded.mtime, \
         start_a_ms = excluded.start_a_ms, fp_a = excluded.fp_a, \
         start_b_ms = excluded.start_b_ms, fp_b = excluded.fp_b, \
         error = excluded.error, computed_at = excluded.computed_at",
    )
    .bind(file_id)
    .bind(FINGERPRINT_RULE)
    .bind(size_bytes)
    .bind(mtime)
    .bind(starts[0])
    .bind(&blobs[0])
    .bind(starts[1])
    .bind(&blobs[1])
    .bind(error)
    .bind(chrono::Utc::now().to_rfc3339())
    .execute(&mut *tx)
    .await?;
    tx.commit().await
}

/// Current, comparable fingerprints of one show's episode files.
async fn show_fingerprints(db: &Db, show_id: i64) -> Result<Vec<(i64, Fingerprint)>, sqlx::Error> {
    let rows = sqlx::query_as::<_, (i64, i64, Vec<u8>, i64, Vec<u8>)>(
        "SELECT DISTINCT fp.file_id, fp.start_a_ms, fp.fp_a, fp.start_b_ms, fp.fp_b \
         FROM media_fingerprints fp \
         JOIN episodes e ON e.file_id = fp.file_id \
         JOIN media_files mf ON mf.id = fp.file_id \
         WHERE e.show_id = ? AND fp.rule = ? \
           AND fp.size_bytes = mf.size_bytes AND fp.mtime = mf.mtime \
           AND fp.fp_a IS NOT NULL AND fp.fp_b IS NOT NULL \
         ORDER BY fp.file_id",
    )
    .bind(show_id)
    .bind(FINGERPRINT_RULE)
    .fetch_all(&db.pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(id, sa, fa, sb, fb)| {
            (
                id,
                Fingerprint {
                    starts_ms: [sa as u64, sb as u64],
                    windows: [Some(from_blob(&fa)), Some(from_blob(&fb))],
                },
            )
        })
        .collect())
}

/// "S05E02" style labels of a file's slots in one show, for the log line.
async fn slot_label(db: &Db, show_id: i64, file_id: i64) -> String {
    let slots: Vec<(i64, i64)> = sqlx::query_as(
        "SELECT season, episode FROM episodes WHERE show_id = ? AND file_id = ? ORDER BY season, episode",
    )
    .bind(show_id)
    .bind(file_id)
    .fetch_all(&db.pool)
    .await
    .unwrap_or_default();
    slots
        .iter()
        .map(|(s, e)| format!("S{s:02}E{e:02}"))
        .collect::<Vec<_>>()
        .join("+")
}

/// Compare the files fingerprinted this pass against every comparable file of
/// `show_id`, and record each match as a flag. Pairs of two old files were
/// judged on an earlier pass and are not compared again.
async fn judge_show(
    db: &Db,
    show_id: i64,
    fresh: &HashSet<i64>,
    report: &mut PassReport,
) -> Result<(), sqlx::Error> {
    let fps = show_fingerprints(db, show_id).await?;
    for (i, (a_id, a)) in fps.iter().enumerate() {
        for (b_id, b) in &fps[i + 1..] {
            if !fresh.contains(a_id) && !fresh.contains(b_id) {
                continue;
            }
            report.compared += 1;
            let Some(m) = compare(a, b) else {
                continue;
            };
            let inserted = sqlx::query(
                "INSERT OR IGNORE INTO episode_duplicate_flags \
                 (file_id, other_file_id, show_id, rule, ber_a, ber_b, offset_ms, detected_at) \
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(a_id)
            .bind(b_id)
            .bind(show_id)
            .bind(FINGERPRINT_RULE)
            .bind(m.ber[0] as f64)
            .bind(m.ber[1] as f64)
            .bind(m.offset_ms)
            .bind(chrono::Utc::now().to_rfc3339())
            .execute(&db.pool)
            .await?;
            if inserted.rows_affected() == 1 {
                report.flagged += 1;
                let show: String = sqlx::query_scalar("SELECT title FROM shows WHERE id = ?")
                    .bind(show_id)
                    .fetch_one(&db.pool)
                    .await
                    .unwrap_or_default();
                let slot_a = slot_label(db, show_id, *a_id).await;
                let slot_b = slot_label(db, show_id, *b_id).await;
                tracing::warn!(
                    show_id,
                    show = %show,
                    slot_a = %slot_a,
                    slot_b = %slot_b,
                    file_a = a_id,
                    file_b = b_id,
                    ber_a = m.ber[0],
                    ber_b = m.ber[1],
                    offset_ms = m.offset_ms,
                    "duplicate episode content: two slots of one show hold the same recording (flagged, not removed)"
                );
            }
        }
    }
    Ok(())
}

/// One pass: fingerprint every episode file lacking a current fingerprint,
/// serially, then judge each touched show. Never errors and never deletes a
/// file or an episode row: failures are counted and logged.
pub async fn run_pass(
    db: &Db,
    ffmpeg_bin: &str,
    scanning: &AtomicBool,
    pacing: Pacing,
) -> PassReport {
    let mut report = PassReport::default();
    // Flags found under an older recipe are not evidence under this one.
    if let Err(e) = sqlx::query("DELETE FROM episode_duplicate_flags WHERE rule <> ?")
        .bind(FINGERPRINT_RULE)
        .execute(&db.pool)
        .await
    {
        tracing::warn!(error = %e, "duplicate gate: stale flag purge failed");
    }
    let rows = match candidates(db).await {
        Ok(rows) => rows,
        Err(e) => {
            tracing::warn!(error = %e, "duplicate gate: candidate query failed");
            return report;
        }
    };
    let unique: HashSet<i64> = rows.iter().map(|r| r.1).collect();
    report.candidates = unique.len() as u64;
    if rows.is_empty() {
        return report;
    }
    tracing::info!(
        candidates = report.candidates,
        "duplicate gate pass starting"
    );
    let started = std::time::Instant::now();

    let mut done: HashSet<i64> = HashSet::new();
    let mut idx = 0;
    while idx < rows.len() {
        let show_id = rows[idx].0;
        let mut fresh = HashSet::new();
        while idx < rows.len() && rows[idx].0 == show_id {
            let (_, file_id, ref path, size_bytes, ref mtime, duration_secs) = rows[idx];
            idx += 1;
            if !done.insert(file_id) {
                fresh.insert(file_id);
                continue;
            }
            let processed = report.processed();
            if progress_due(processed) {
                let (per_min, eta_mins) =
                    pass_rate(processed, report.candidates, started.elapsed()).unwrap_or_default();
                tracing::info!(
                    done = processed,
                    total = report.candidates,
                    fingerprinted = report.fingerprinted,
                    failed = report.failed,
                    skipped = report.skipped,
                    flagged = report.flagged,
                    per_min,
                    eta_mins,
                    "duplicate gate pass progress"
                );
            }
            while scanning.load(Ordering::SeqCst) {
                tokio::time::sleep(pacing.scan_poll).await;
            }
            if done.len() > 1 && !pacing.pace.is_zero() {
                tokio::time::sleep(pacing.pace).await;
            }
            // A missing or resized file is the scanner's to re-index first.
            match tokio::fs::metadata(path).await {
                Ok(meta) if meta.len() as i64 == size_bytes => {}
                _ => {
                    report.skipped += 1;
                    continue;
                }
            }
            let duration_ms = duration_secs.unwrap_or(0).max(0) as u64 * 1000;
            let result = fingerprint_file(ffmpeg_bin, Path::new(path), duration_ms).await;
            if let Err(e) = &result {
                tracing::debug!(file_id, path = %path, error = %e, "duplicate gate: fingerprint failed");
            }
            match store(db, file_id, size_bytes, mtime, &result).await {
                Ok(()) if result.is_ok() => {
                    report.fingerprinted += 1;
                    fresh.insert(file_id);
                }
                Ok(()) => report.failed += 1,
                Err(e) => {
                    tracing::warn!(file_id, error = %e, "duplicate gate: write failed");
                    report.failed += 1;
                }
            }
        }
        if !fresh.is_empty()
            && let Err(e) = judge_show(db, show_id, &fresh, &mut report).await
        {
            tracing::warn!(show_id, error = %e, "duplicate gate: judging failed");
        }
    }

    tracing::info!(
        candidates = report.candidates,
        fingerprinted = report.fingerprinted,
        failed = report.failed,
        skipped = report.skipped,
        compared = report.compared,
        flagged = report.flagged,
        elapsed_secs = started.elapsed().as_secs(),
        per_min = pass_rate(report.processed(), report.candidates, started.elapsed())
            .map(|(per_min, _)| per_min)
            .unwrap_or_default(),
        "duplicate gate pass complete"
    );
    report
}

/// `MEDIA_DUPLICATE_GATE=off` (or 0/false) disables the background pass; it is on
/// by default.
pub fn enabled_from_env() -> bool {
    !matches!(
        std::env::var("MEDIA_DUPLICATE_GATE")
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase()
            .as_str(),
        "off" | "0" | "false" | "no"
    )
}

#[cfg(test)]
pub(crate) mod testaudio {
    //! Synthetic programme audio shared by the fingerprint tests.
    use super::SAMPLE_RATE;

    /// Deterministic stand-in for programme audio: 250 ms notes of a seeded
    /// pseudo-random pitch (with a harmonic) over a little noise, so the
    /// spectrum moves the way speech and music do.
    pub(crate) fn programme(seed: u64, secs: f64) -> Vec<i16> {
        let mut state = seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        let mut next = move || {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (state >> 33) as f64 / (1u64 << 31) as f64
        };
        let n = (secs * SAMPLE_RATE as f64) as usize;
        let note = SAMPLE_RATE as usize / 4;
        let mut out = Vec::with_capacity(n);
        let (mut f1, mut f2, mut amp) = (0.0, 0.0, 0.0);
        for i in 0..n {
            if i % note == 0 {
                f1 = 250.0 + next() * 1500.0;
                f2 = 250.0 + next() * 1500.0;
                amp = 0.2 + next() * 0.5;
            }
            let t = i as f64 / SAMPLE_RATE as f64;
            let tone = (2.0 * std::f64::consts::PI * f1 * t).sin()
                + 0.6 * (2.0 * std::f64::consts::PI * f2 * t).sin();
            let noise = (next() - 0.5) * 0.02;
            out.push(((tone * 0.5 * amp + noise) * 20000.0) as i16);
        }
        out
    }

    /// A second encode of the same recording: quieter, with its own noise.
    pub(crate) fn reencode(pcm: &[i16], gain: f64, noise_seed: u64) -> Vec<i16> {
        let noise = programme(noise_seed, pcm.len() as f64 / SAMPLE_RATE as f64);
        pcm.iter()
            .zip(&noise)
            .map(|(&s, &n)| (s as f64 * gain + n as f64 * 0.03) as i16)
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reaped_child_gives_its_output_exit_and_peak_memory() {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "printf ab; printf oops >&2; exit 3"])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let out = run_reaped(cmd, Duration::from_secs(10)).unwrap();
        assert_eq!(out.status.code(), Some(3));
        assert_eq!(
            (out.stdout.as_slice(), out.stderr.as_slice()),
            (&b"ab"[..], &b"oops"[..])
        );
        assert!(
            out.peak_kb > 0 && out.peak_kb < PEAK_RSS_LOG_KB,
            "{}",
            out.peak_kb
        );
        let mut cmd = Command::new("sleep");
        cmd.arg("30").stdout(std::process::Stdio::piped());
        let started = std::time::Instant::now();
        let err = run_reaped(cmd, Duration::from_millis(100)).err().unwrap();
        assert!(err.contains("timed out"), "{err}");
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn a_paused_child_stands_still_and_the_pause_is_not_its_time() {
        // 0.2 s of its own time under a 1 s limit, paused for the first 1.5 s.
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "sleep 0.1; printf a; sleep 0.1; printf b"])
            .stdout(std::process::Stdio::piped());
        let pause = std::sync::Arc::new(AtomicBool::new(true));
        let release = pause.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(1500));
            release.store(false, Ordering::Relaxed);
        });
        let started = std::time::Instant::now();
        let out = run_reaped_with(
            cmd,
            Duration::from_secs(1),
            Some(10),
            Some(&pause),
            Vec::new(),
            |buf: &mut Vec<u8>, chunk| buf.extend_from_slice(chunk),
        )
        .unwrap();
        assert_eq!(
            (out.status.code(), out.stdout.as_slice()),
            (Some(0), &b"ab"[..])
        );
        assert!(started.elapsed() >= Duration::from_millis(1500));
    }

    use super::testaudio::{programme, reencode};

    fn window_of(pcm: &[i16], start_secs: f64) -> Vec<i16> {
        let start = (start_secs * SAMPLE_RATE as f64) as usize;
        pcm[start..start + (WINDOW_SECS * SAMPLE_RATE) as usize].to_vec()
    }

    #[test]
    fn a_progress_line_is_due_every_progress_every_files_and_not_at_the_start() {
        assert!(!progress_due(0));
        assert!(!progress_due(PROGRESS_EVERY - 1));
        assert!(progress_due(PROGRESS_EVERY));
        assert!(!progress_due(PROGRESS_EVERY + 1));
        assert!(progress_due(3 * PROGRESS_EVERY));
    }

    #[test]
    fn the_pass_rate_is_files_per_minute_with_the_minutes_left_rounded_up() {
        assert_eq!(pass_rate(0, 100, Duration::from_secs(60)), None);
        assert_eq!(pass_rate(10, 100, Duration::ZERO), None);
        // 500 files in 10 min = 50/min; 1001 left needs 20.02 min, so 21.
        assert_eq!(
            pass_rate(500, 1501, Duration::from_secs(600)),
            Some((50.0, 21))
        );
        // 2 files in 3 min = 0.666.. -> 0.7; nothing left.
        assert_eq!(pass_rate(2, 2, Duration::from_secs(180)), Some((0.7, 0)));
        // A total under the processed count (files indexed mid-pass) never underflows.
        assert_eq!(pass_rate(5, 3, Duration::from_secs(60)), Some((5.0, 0)));
    }

    #[test]
    fn a_reencode_of_the_same_recording_aligns_with_few_bit_errors() {
        let original = programme(1, WINDOW_SECS as f64);
        let copy = reencode(&original, 0.55, 99);
        let (a, b) = (hash_window(&original).unwrap(), hash_window(&copy).unwrap());
        let (ber, shift) = best_alignment(&a, &b).unwrap();
        assert_eq!(shift, 0);
        assert!(ber < 0.12, "same recording read as different: ber {ber}");
    }

    #[test]
    fn unrelated_programmes_differ_in_about_half_the_bits() {
        let a = hash_window(&programme(1, WINDOW_SECS as f64)).unwrap();
        let b = hash_window(&programme(2, WINDOW_SECS as f64)).unwrap();
        let (ber, _) = best_alignment(&a, &b).unwrap();
        assert!(ber > 0.38, "unrelated audio read as a copy: ber {ber}");
    }

    #[test]
    fn a_shifted_copy_is_found_at_its_shift() {
        // The copy carries 1.3 s more pre-roll, so its window starts 1.3 s
        // earlier in the content: a[i] lines up with b[i + 14].
        let long = programme(3, 40.0);
        let a = hash_window(&window_of(&long, 10.0)).unwrap();
        let b = hash_window(&reencode(&window_of(&long, 8.7), 0.8, 7)).unwrap();
        let (ber, shift) = best_alignment(&a, &b).unwrap();
        assert!(ber < 0.15, "shifted copy missed: ber {ber}");
        assert!((13..=15).contains(&shift), "shift {shift}");
    }

    #[test]
    fn silence_and_short_windows_do_not_hash() {
        assert_eq!(
            hash_window(&vec![0i16; (WINDOW_SECS * SAMPLE_RATE) as usize]),
            None
        );
        assert_eq!(
            hash_window(&vec![3i16; (WINDOW_SECS * SAMPLE_RATE) as usize]),
            None
        );
        assert_eq!(hash_window(&programme(4, 2.0)), None);
    }

    #[test]
    fn window_plan_puts_the_second_window_at_three_quarters_with_room_to_search() {
        let plan = window_plan(44 * 60_000).unwrap();
        assert_eq!(
            plan,
            [
                WindowSpec {
                    start_ms: 240_000,
                    len_ms: 12_000
                },
                WindowSpec {
                    start_ms: 1_944_000,
                    len_ms: 72_000
                },
            ]
        );
        // A 22-minute cartoon of two 11-minute segments: the first window in
        // segment one, the whole second span in segment two.
        let plan = window_plan(22 * 60_000).unwrap();
        assert!(plan[0].start_ms + plan[0].len_ms < 11 * 60_000, "{plan:?}");
        assert!(plan[1].start_ms > 11 * 60_000, "{plan:?}");
        assert!(plan[1].start_ms + plan[1].len_ms < 22 * 60_000, "{plan:?}");
        // Short files scale both down.
        assert_eq!(
            window_plan(120_000),
            Some([
                WindowSpec {
                    start_ms: 36_000,
                    len_ms: 12_000
                },
                WindowSpec {
                    start_ms: 78_000,
                    len_ms: 24_000
                },
            ])
        );
        assert_eq!(window_plan(MIN_DURATION_MS - 1), None);
    }

    fn span_of(pcm: &[i16], spec: WindowSpec) -> Vec<i16> {
        let rate = u64::from(SAMPLE_RATE);
        let start = (spec.start_ms * rate / 1000) as usize;
        let end = (((spec.start_ms + spec.len_ms) * rate / 1000) as usize).min(pcm.len());
        pcm[start..end].to_vec()
    }

    /// The gate's fingerprint of a whole programme, by `window_plan`.
    fn fingerprint_of(pcm: &[i16]) -> Fingerprint {
        let duration_ms = pcm.len() as u64 * 1000 / u64::from(SAMPLE_RATE);
        let plan = window_plan(duration_ms).unwrap();
        Fingerprint {
            starts_ms: [plan[0].start_ms, plan[1].start_ms],
            windows: [
                hash_window(&span_of(pcm, plan[0])),
                hash_window(&span_of(pcm, plan[1])),
            ],
        }
    }

    #[test]
    fn compare_needs_both_windows_at_one_offset() {
        let episode = programme(5, 120.0);
        let copy = reencode(&episode, 0.7, 11);
        let other = programme(6, 120.0);
        let a = fingerprint_of(&episode);

        let m = compare(&a, &fingerprint_of(&copy)).expect("copy not matched");
        assert!(m.ber.iter().all(|b| *b < 0.15), "{m:?}");
        assert_eq!(m.offset_ms, 0);

        // Same opening in the first window, a different episode after it.
        let mut shared_opening = episode.clone();
        let tail = (50.0 * SAMPLE_RATE as f64) as usize;
        shared_opening[tail..].copy_from_slice(&other[tail..]);
        assert_eq!(compare(&a, &fingerprint_of(&shared_opening)), None);

        // Both windows match, but at offsets 40 s apart: two different cuts.
        let mut drifted = fingerprint_of(&copy);
        drifted.starts_ms[1] += 40_000;
        assert_eq!(compare(&a, &drifted), None);
        // A few seconds of drift (a re-timed act break) is still one copy.
        let mut retimed = fingerprint_of(&copy);
        retimed.starts_ms[1] += 5_000;
        assert!(compare(&a, &retimed).is_some());

        // A silent window is never evidence.
        let silent = Fingerprint {
            starts_ms: a.starts_ms,
            windows: [a.windows[0].clone(), None],
        };
        assert_eq!(compare(&a, &silent), None);
    }

    #[test]
    fn two_segment_episodes_sharing_their_first_segment_are_not_one_recording() {
        // Two 5-minute segments per episode; the same first segment paired
        // with a different second one (Dragon Tales S02E01 and S03E07).
        let segment = 300.0;
        let shared = programme(40, segment);
        let one = [shared.clone(), programme(41, segment)].concat();
        let two = [reencode(&shared, 0.8, 42), programme(43, segment)].concat();
        let (a, b) = (fingerprint_of(&one), fingerprint_of(&two));
        let (first_ber, _) = best_alignment(
            a.windows[0].as_ref().unwrap(),
            b.windows[0].as_ref().unwrap(),
        )
        .unwrap();
        assert!(
            first_ber < 0.15,
            "the shared segment should agree: {first_ber}"
        );
        assert_eq!(compare(&a, &b), None);
        // The same episode re-encoded still reads as one recording.
        assert!(compare(&a, &fingerprint_of(&reencode(&one, 0.6, 44))).is_some());
    }

    #[test]
    fn a_copy_with_a_longer_ending_still_matches() {
        // 20 s more at the end moves the 75 % point 15 s later; the second
        // window's span search absorbs it and the offsets still agree.
        let episode = programme(50, 1200.0);
        let longer = [reencode(&episode, 0.7, 51), programme(52, 20.0)].concat();
        let m = compare(&fingerprint_of(&episode), &fingerprint_of(&longer))
            .expect("copy with a longer ending missed");
        // The 15 s move is 161.5 hops, so the second window aligns half a hop
        // off and keeps more bit errors than the first.
        assert!(m.ber[0] < 0.15, "{m:?}");
        assert_eq!(m.offset_ms, 0);
    }

    #[test]
    fn blobs_round_trip() {
        let words = vec![0u32, 1, 0xdead_beef, u32::MAX];
        assert_eq!(from_blob(&to_blob(&words)), words);
    }

    #[cfg(unix)]
    mod pass {
        use super::*;
        use std::os::unix::fs::PermissionsExt;

        const NO_WAIT: Pacing = Pacing {
            pace: Duration::ZERO,
            scan_poll: Duration::from_millis(10),
        };

        /// Stand-in ffmpeg: the "media file" IS raw s16le PCM at SAMPLE_RATE,
        /// and the stub prints the -t seconds that start at the -ss second
        /// (both truncated to whole seconds).
        fn stub_ffmpeg(dir: &Path) -> String {
            let p = dir.join("ffmpeg_stub.sh");
            let bytes_per_sec = SAMPLE_RATE * 2;
            std::fs::write(
                &p,
                format!(
                    "#!/bin/sh\n\
                     while [ $# -gt 0 ]; do case \"$1\" in \
                     -ss) ss=\"${{2%.*}}\"; shift 2;; -t) t=\"${{2%.*}}\"; shift 2;; \
                     -i) in=\"$2\"; shift 2;; *) shift;; esac; done\n\
                     exec dd if=\"$in\" bs={bytes_per_sec} skip=\"$ss\" count=\"$t\" 2>/dev/null\n"
                ),
            )
            .unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
            p.to_str().unwrap().to_string()
        }

        fn write_pcm(path: &Path, pcm: &[i16]) -> i64 {
            let bytes: Vec<u8> = pcm.iter().flat_map(|s| s.to_le_bytes()).collect();
            std::fs::write(path, &bytes).unwrap();
            bytes.len() as i64
        }

        async fn seed_show(db: &Db, title: &str) -> i64 {
            sqlx::query("INSERT INTO shows (title, added_at) VALUES (?, 't')")
                .bind(title)
                .execute(&db.pool)
                .await
                .unwrap()
                .last_insert_rowid()
        }

        /// Index pcm as the file of one episode slot of show_id.
        async fn seed_episode(
            db: &Db,
            dir: &Path,
            show_id: i64,
            season: i64,
            episode: i64,
            pcm: &[i16],
        ) -> i64 {
            let path = dir.join(format!("show{show_id}-s{season}e{episode}.pcm"));
            let size = write_pcm(&path, pcm);
            let file_id = sqlx::query(
                "INSERT INTO media_files (path, size_bytes, mtime, duration_secs, \
                 audio_tracks_json, subtitle_tracks_json, scanned_at) \
                 VALUES (?, ?, 'm1', ?, '[]', '[]', 't')",
            )
            .bind(path.to_str().unwrap())
            .bind(size)
            .bind((pcm.len() / SAMPLE_RATE as usize) as i64)
            .execute(&db.pool)
            .await
            .unwrap()
            .last_insert_rowid();
            sqlx::query(
                "INSERT INTO episodes (show_id, season, episode, file_id) VALUES (?, ?, ?, ?)",
            )
            .bind(show_id)
            .bind(season)
            .bind(episode)
            .bind(file_id)
            .execute(&db.pool)
            .await
            .unwrap();
            file_id
        }

        async fn flags(db: &Db) -> Vec<(i64, i64, i64)> {
            sqlx::query_as(
                "SELECT file_id, other_file_id, show_id FROM episode_duplicate_flags ORDER BY 1, 2",
            )
            .fetch_all(&db.pool)
            .await
            .unwrap()
        }

        async fn count(db: &Db, table: &str) -> i64 {
            sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT COUNT(*) FROM {table}")))
                .fetch_one(&db.pool)
                .await
                .unwrap()
        }

        #[tokio::test]
        async fn a_copy_in_another_slot_is_flagged_once_and_nothing_is_removed() {
            let db = Db::connect_memory().await.unwrap();
            let dir = tempfile::tempdir().unwrap();
            let d = dir.path();
            let ffmpeg = stub_ffmpeg(d);
            let scanning = AtomicBool::new(false);

            let bake = seed_show(&db, "Bake Off").await;
            let other_show = seed_show(&db, "Another Show").await;
            let s12e02 = programme(20, 120.0);
            let real = seed_episode(&db, d, bake, 12, 2, &s12e02).await;
            // The mislabelled post: S12E02 again, re-encoded, filed as S05E02.
            let mislabelled = seed_episode(&db, d, bake, 5, 2, &reencode(&s12e02, 0.6, 21)).await;
            seed_episode(&db, d, bake, 5, 3, &programme(22, 120.0)).await;
            let silent =
                seed_episode(&db, d, bake, 5, 4, &vec![0i16; 120 * SAMPLE_RATE as usize]).await;
            let short = seed_episode(&db, d, bake, 0, 1, &programme(23, 30.0)).await;
            // The same recording in ANOTHER show is not this gate's business.
            seed_episode(&db, d, other_show, 1, 1, &s12e02).await;

            let report = run_pass(&db, &ffmpeg, &scanning, NO_WAIT).await;
            assert_eq!(report.candidates, 6);
            assert_eq!(report.fingerprinted, 5, "{report:?}");
            assert_eq!(
                report.failed, 1,
                "the 30 s file has no room for two windows"
            );
            assert_eq!(report.flagged, 1);
            assert_eq!(flags(&db).await, vec![(real, mislabelled, bake)]);

            let rows: Vec<(i64, Option<String>, bool)> = sqlx::query_as(
                "SELECT file_id, error, fp_b IS NULL FROM media_fingerprints \
                 WHERE file_id IN (?, ?) ORDER BY file_id",
            )
            .bind(silent)
            .bind(short)
            .fetch_all(&db.pool)
            .await
            .unwrap();
            assert_eq!(
                rows[0],
                (silent, None, true),
                "silence stored as an empty window"
            );
            assert_eq!(rows[1].0, short);
            assert!(rows[1].1.as_deref().unwrap().contains("too short"));

            // Incremental: nothing new, nothing done, the flag stays.
            let again = run_pass(&db, &ffmpeg, &scanning, NO_WAIT).await;
            assert_eq!(again, PassReport::default());
            assert_eq!(flags(&db).await.len(), 1);

            // Flags only: every file and episode row is still there.
            assert_eq!(
                (
                    count(&db, "media_files").await,
                    count(&db, "episodes").await
                ),
                (6, 6)
            );
            let paths: Vec<(String,)> = sqlx::query_as("SELECT path FROM media_files")
                .fetch_all(&db.pool)
                .await
                .unwrap();
            for (path,) in paths {
                assert!(Path::new(&path).exists(), "{path} was removed");
            }

            // The owner replaces S05E02 with the right episode: the scanner
            // records the new size and mtime, the next pass re-fingerprints
            // only that file and the flag clears.
            let (path,): (String,) = sqlx::query_as("SELECT path FROM media_files WHERE id = ?")
                .bind(mislabelled)
                .fetch_one(&db.pool)
                .await
                .unwrap();
            let size = write_pcm(Path::new(&path), &programme(24, 121.0));
            sqlx::query("UPDATE media_files SET size_bytes = ?, mtime = 'm2', duration_secs = 121 WHERE id = ?")
                .bind(size)
                .bind(mislabelled)
                .execute(&db.pool)
                .await
                .unwrap();
            let fixed = run_pass(&db, &ffmpeg, &scanning, NO_WAIT).await;
            assert_eq!(
                (fixed.candidates, fixed.fingerprinted, fixed.flagged),
                (1, 1, 0)
            );
            assert!(flags(&db).await.is_empty());
        }

        #[tokio::test]
        async fn a_file_resized_since_the_scan_is_left_for_the_scanner() {
            let db = Db::connect_memory().await.unwrap();
            let dir = tempfile::tempdir().unwrap();
            let ffmpeg = stub_ffmpeg(dir.path());
            let show = seed_show(&db, "Show").await;
            let id = seed_episode(&db, dir.path(), show, 1, 1, &programme(30, 120.0)).await;
            sqlx::query("UPDATE media_files SET size_bytes = size_bytes + 1 WHERE id = ?")
                .bind(id)
                .execute(&db.pool)
                .await
                .unwrap();
            let report = run_pass(&db, &ffmpeg, &AtomicBool::new(false), NO_WAIT).await;
            assert_eq!(
                (report.candidates, report.skipped, report.fingerprinted),
                (1, 1, 0)
            );
            assert_eq!(count(&db, "media_fingerprints").await, 0);
        }
    }
}

#[cfg(test)]
mod window_props {
    use super::*;
    use proptest::prelude::*;

    fn end(w: WindowSpec) -> u64 {
        w.start_ms + w.len_ms
    }

    proptest! {
        /// Fix fc06d0c: both windows sat in the first 8 minutes, so a 22-minute
        /// episode of two 11-minute segments was sampled in its first segment
        /// only, and two episodes sharing that segment read as one recording.
        /// For any runtime long enough to fingerprint, the first window lies in
        /// the first half, the second wholly in the second half centred on 75 %,
        /// and both inside the file.
        #[test]
        fn the_two_windows_sample_both_halves_of_the_runtime(
            duration_ms in MIN_DURATION_MS..=12 * 3_600_000u64,
        ) {
            let [first, second] = window_plan(duration_ms).expect("long enough to fingerprint");
            prop_assert_eq!(first.len_ms, u64::from(WINDOW_SECS) * 1000);
            prop_assert!(first.start_ms <= FIRST_START.0);
            prop_assert!(end(first) * 2 <= duration_ms, "{:?}", first);
            prop_assert!(second.start_ms * 2 >= duration_ms, "{:?}", second);
            prop_assert!(end(second) <= duration_ms, "{:?}", second);
            prop_assert!(second.len_ms >= first.len_ms);
            let centre = second.start_ms + second.len_ms / 2;
            prop_assert!(centre.abs_diff(duration_ms * 3 / 4) <= 1, "centre {}", centre);
        }

        /// A file too short for two windows is never fingerprinted.
        #[test]
        fn a_file_too_short_for_two_windows_has_no_plan(duration_ms in 0..MIN_DURATION_MS) {
            prop_assert_eq!(window_plan(duration_ms), None);
        }
    }
}
