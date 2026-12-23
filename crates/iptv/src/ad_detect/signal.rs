//! The decode pass: one ffmpeg child turns a recording into small luma frames
//! (stdout) and mono PCM (fd 3) at the same time, and two reader threads boil
//! them down to compact per-frame, per-second and per-block features as they
//! arrive. Nothing but those features is kept, so a three-hour recording costs
//! about 25 MB (most of it the corner edge maps the logo is learned from).
//!
//! Times: frame `n` is `n / FPS` seconds and PCM sample `k` is
//! `k / SAMPLE_RATE` seconds from the first timestamp in the file (`fps` with
//! `start_time=0` and `aresample` with `first_pts=0` pin both to it), so the
//! two streams share one clock and a marker lands where a player puts it.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use media_core::launch;

/// Frames per second of the analysis picture: a cut is placed within 0.1 s.
pub const FPS: usize = 5;
pub const W: usize = 320;
pub const H: usize = 180;
pub const FRAME_BYTES: usize = W * H;
/// The thumbnail hard cuts are measured on (10x10 px block means).
const TW: usize = 32;
const TH: usize = 18;
/// Each corner the logo is looked for in: a quarter of the picture each way.
pub const CW: usize = 80;
pub const CH: usize = 45;
pub const CORNER_BITS: usize = CW * CH;
/// u64 words holding one second's edge bits for one corner: a bit plane
/// per edge direction (`logo::DIRS`).
pub const EDGE_WORDS: usize = (4 * CORNER_BITS).div_ceil(64);
/// The corner the logo is in is looked for at this many seconds, and again
/// at twice and three times that. Once it is known only that corner is
/// kept; if it is still unknown after the third look, none is (no logo).
const CORNER_PICK_SECS: usize = 600;
/// Gradient (|dx| + |dy| of the second's mean picture) that counts as an edge.
const EDGE_GRADIENT: i32 = 12;

/// Same audio the duplicate gate in media-core fingerprints.
pub const SAMPLE_RATE: usize = 5512;
/// Loudness block: 110 samples, just under 20 ms.
pub const BLOCK: usize = 110;
pub const BLOCK_SECS: f64 = BLOCK as f64 / SAMPLE_RATE as f64;
/// Haitsma-Kalker frame and hop (one 32-bit word per 93 ms).
const HK_FRAME: usize = 2048;
pub const HK_HOP: usize = 512;
pub const HK_HOP_SECS: f64 = HK_HOP as f64 / SAMPLE_RATE as f64;
/// Seconds into the audio of the middle of word `i` (it spans two frames).
pub fn word_secs(i: usize) -> f64 {
    ((i + 1) * HK_HOP + HK_FRAME / 2) as f64 / SAMPLE_RATE as f64
}
const HK_BANDS: usize = 33;
/// Bands of the coarse spectrum kept per hop (four fingerprint bands each).
pub const SPECTRUM_BANDS: usize = 8;
const HK_LO_HZ: f64 = 300.0;
const HK_HI_HZ: f64 = 2000.0;
/// A frame quieter than this (RMS of full scale) hashes noise: not matched.
const HK_SILENCE_RMS: f64 = 0.003;

/// A frame this dark, with a picture this flat, is black.
pub const BLACK_MEAN: u8 = 34;
pub const BLACK_STD: u8 = 9;
/// A row or column darker than this is part of a letterbox bar.
const BAR_LUMA: u32 = 24;

/// Everything the detector looks at, for one recording.
#[derive(Clone, Debug, Default)]
pub struct Features {
    /// Per frame (FPS a second): mean luma, luma spread, and the mean absolute
    /// difference of the thumbnail against the previous frame.
    pub luma_mean: Vec<u8>,
    pub luma_std: Vec<u8>,
    pub diff: Vec<u8>,
    /// Per second: black bar size (rows at the top, columns at the left) of a
    /// lit frame, or None when every frame of the second was dark.
    pub bars: Vec<Option<(u8, u8)>>,
    /// Per second: the corner edge bits (EDGE_WORDS words for each corner
    /// kept), and whether the second had a picture to take edges from.
    pub edges: Vec<u64>,
    pub edge_info: Vec<bool>,
    /// The one corner whose edges are kept, once the logo's is known; None
    /// while all four are kept.
    pub edge_corner: Option<usize>,
    /// The logo was looked for three times and not found: no edges kept.
    pub edges_dropped: bool,
    /// Per BLOCK of audio: level in dBFS, clamped to -100..=0.
    pub level_db: Vec<i8>,
    /// Per HK_HOP of audio: the fingerprint word and whether it is usable.
    pub words: Vec<u32>,
    pub word_ok: Vec<bool>,
    /// Per HK_HOP of audio: the sound's spectrum, as dB in SPECTRUM_BANDS
    /// bands from 300 to 2000 Hz (what the sound is like, apart from the words).
    pub spectrum: Vec<[u8; SPECTRUM_BANDS]>,
}

impl Features {
    pub fn video_secs(&self) -> f64 {
        self.luma_mean.len() as f64 / FPS as f64
    }

    pub fn audio_secs(&self) -> f64 {
        self.level_db.len() as f64 * BLOCK_SECS
    }

    /// The recording's length: the picture's, which is what a player shows.
    pub fn duration_secs(&self) -> f64 {
        self.video_secs()
    }

    /// Heap bytes held, for the memory bound test and the eval report.
    pub fn heap_bytes(&self) -> usize {
        self.luma_mean.len() * 3
            + self.bars.len() * 3
            + self.edges.len() * 8
            + self.edge_info.len()
            + self.level_db.len()
            + self.words.len() * (5 + SPECTRUM_BANDS)
    }
}

// ---- video ---------------------------------------------------------------------------

/// Turns frames into per-frame and per-second features as they arrive.
pub struct VideoAnalyzer {
    out: Features,
    prev_thumb: Option<[u8; TW * TH]>,
    /// Sum of this second's frames in the four corners, and how many.
    corner_sum: Vec<u16>,
    corner_frames: u16,
    second_bars: Option<(u8, u8)>,
    frames_in_second: usize,
}

impl Default for VideoAnalyzer {
    fn default() -> Self {
        VideoAnalyzer {
            out: Features::default(),
            prev_thumb: None,
            corner_sum: vec![0; 4 * CORNER_BITS],
            corner_frames: 0,
            second_bars: None,
            frames_in_second: 0,
        }
    }
}

/// Top-left pixel of corner `c` (0 top-left, 1 top-right, 2 bottom-left,
/// 3 bottom-right) in the analysis frame.
pub fn corner_origin(c: usize) -> (usize, usize) {
    (
        if c.is_multiple_of(2) { 0 } else { W - CW },
        if c < 2 { 0 } else { H - CH },
    )
}

impl VideoAnalyzer {
    /// One W x H luma frame.
    pub fn push(&mut self, frame: &[u8]) {
        debug_assert_eq!(frame.len(), FRAME_BYTES);
        let mut thumb = [0u8; TW * TH];
        let (mut sum, mut sq) = (0u64, 0u64);
        for ty in 0..TH {
            let mut acc = [0u32; TW];
            for row in frame[ty * 10 * W..(ty + 1) * 10 * W].chunks_exact(W) {
                for (tx, block) in row.chunks_exact(10).enumerate() {
                    for &v in block {
                        acc[tx] += v as u32;
                        sq += (v as u64) * (v as u64);
                    }
                }
            }
            for (tx, a) in acc.iter().enumerate() {
                sum += *a as u64;
                thumb[ty * TW + tx] = (a / 100) as u8;
            }
        }
        let n = FRAME_BYTES as f64;
        let mean = sum as f64 / n;
        let std = (sq as f64 / n - mean * mean).max(0.0).sqrt();
        let diff = self.prev_thumb.map_or(0.0, |p| {
            let total: u32 = p
                .iter()
                .zip(&thumb)
                .map(|(&a, &b)| a.abs_diff(b) as u32)
                .sum();
            total as f64 / (TW * TH) as f64
        });
        self.prev_thumb = Some(thumb);
        self.out.luma_mean.push(mean.round() as u8);
        self.out.luma_std.push(std.round().min(255.0) as u8);
        self.out.diff.push(diff.round().min(255.0) as u8);

        // Bars only from a frame with a lit picture in it.
        if mean >= 40.0 && std >= 12.0 && self.second_bars.is_none() {
            self.second_bars = Some(bars(frame));
        }
        // Corners from every frame that is not black: a logo shows on a dark
        // scene too, and a dark advertisement shows that it is not there.
        let black = mean <= BLACK_MEAN as f64 && std <= BLACK_STD as f64;
        if !black {
            for c in 0..4 {
                let (x0, y0) = corner_origin(c);
                let dst = &mut self.corner_sum[c * CORNER_BITS..(c + 1) * CORNER_BITS];
                for y in 0..CH {
                    let src = &frame[(y0 + y) * W + x0..(y0 + y) * W + x0 + CW];
                    for (d, &s) in dst[y * CW..(y + 1) * CW].iter_mut().zip(src) {
                        *d += s as u16;
                    }
                }
            }
            self.corner_frames += 1;
        }
        self.frames_in_second += 1;
        if self.frames_in_second == FPS {
            self.close_second();
        }
    }

    fn close_second(&mut self) {
        // A second that is mostly dark frames says nothing about the logo.
        let info = self.corner_frames as usize * 2 > self.frames_in_second;
        if !self.out.edges_dropped {
            let corners = match self.out.edge_corner {
                Some(c) => c..c + 1,
                None => 0..4,
            };
            let start = self.out.edges.len();
            self.out.edges.resize(start + corners.len() * EDGE_WORDS, 0);
            if info {
                let k = self.corner_frames as i32;
                for (slot, c) in corners.enumerate() {
                    let bits = &mut self.out.edges[start + slot * EDGE_WORDS..];
                    let a = &self.corner_sum[c * CORNER_BITS..(c + 1) * CORNER_BITS];
                    for y in 1..CH - 1 {
                        for x in 1..CW - 1 {
                            let i = y * CW + x;
                            let gx = a[i + 1] as i32 - a[i - 1] as i32;
                            let gy = a[i + CW] as i32 - a[i - CW] as i32;
                            if gx.abs() + gy.abs() >= EDGE_GRADIENT * k {
                                // The plane of the way it brightens: right,
                                // left, down, up.
                                let dir = match (gx.abs() >= gy.abs(), gx > 0, gy > 0) {
                                    (true, true, _) => 0,
                                    (true, false, _) => 1,
                                    (false, _, true) => 2,
                                    (false, _, false) => 3,
                                };
                                let bit = dir * CORNER_BITS + i;
                                bits[bit / 64] |= 1 << (bit % 64);
                            }
                        }
                    }
                }
            }
        }
        self.out.edge_info.push(info);
        self.out.bars.push(self.second_bars.take());
        self.corner_sum.fill(0);
        self.corner_frames = 0;
        self.frames_in_second = 0;
        let seconds = self.out.edge_info.len();
        if self.out.edge_corner.is_none()
            && !self.out.edges_dropped
            && seconds.is_multiple_of(CORNER_PICK_SECS)
        {
            self.pick_corner(seconds / CORNER_PICK_SECS >= 3);
        }
    }

    /// Four corners of edge maps are four times the memory: find the logo's
    /// corner in what has been seen and keep only that one from here on.
    fn pick_corner(&mut self, last_look: bool) {
        let maps = super::logo::EdgeMaps {
            words: &self.out.edges,
            corner: None,
        };
        match super::logo::learn(&maps, &self.out.edge_info) {
            Some(logo) => {
                let c = logo.corner;
                let mut kept = Vec::with_capacity(self.out.edges.len() / 4);
                for second in self.out.edges.chunks_exact(4 * EDGE_WORDS) {
                    kept.extend_from_slice(&second[c * EDGE_WORDS..(c + 1) * EDGE_WORDS]);
                }
                self.out.edges = kept;
                self.out.edge_corner = Some(c);
            }
            None if last_look => {
                self.out.edges = Vec::new();
                self.out.edges_dropped = true;
            }
            None => {}
        }
    }

    pub fn finish(mut self) -> Features {
        if self.frames_in_second > 0 {
            self.close_second();
        }
        self.out
    }
}

/// Black bar size of a lit frame: rows from the top and columns from the left
/// whose mean luma is below BAR_LUMA (at most half the picture).
fn bars(frame: &[u8]) -> (u8, u8) {
    let mut top = 0;
    for row in frame.chunks_exact(W).take(H / 2) {
        if row.iter().map(|&v| v as u32).sum::<u32>() >= BAR_LUMA * W as u32 {
            break;
        }
        top += 1;
    }
    let mut left = 0;
    for x in 0..W / 2 {
        let col: u32 = (0..H).map(|y| frame[y * W + x] as u32).sum();
        if col >= BAR_LUMA * H as u32 {
            break;
        }
        left += 1;
    }
    (top as u8, left as u8)
}

// ---- audio ---------------------------------------------------------------------------

/// In-place radix-2 FFT (the one media-core's duplicate gate uses; private
/// there, and that hasher takes a whole window where this one streams).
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

/// Turns PCM into loudness blocks and fingerprint words as it arrives.
pub struct AudioAnalyzer {
    level_db: Vec<i8>,
    words: Vec<u32>,
    word_ok: Vec<bool>,
    spectrum: Vec<[u8; SPECTRUM_BANDS]>,
    block_sq: f64,
    block_n: usize,
    /// The samples of the frame being filled, oldest first.
    window: Vec<f64>,
    previous: Option<[f64; HK_BANDS]>,
    fft: Fft,
    hann: Vec<f64>,
    edges: [usize; HK_BANDS + 1],
    re: Vec<f64>,
    im: Vec<f64>,
}

impl Default for AudioAnalyzer {
    fn default() -> Self {
        let mut edges = [0usize; HK_BANDS + 1];
        for (k, edge) in edges.iter_mut().enumerate() {
            let hz = HK_LO_HZ * (HK_HI_HZ / HK_LO_HZ).powf(k as f64 / HK_BANDS as f64);
            *edge = (hz * HK_FRAME as f64 / SAMPLE_RATE as f64).round() as usize;
        }
        AudioAnalyzer {
            level_db: Vec::new(),
            words: Vec::new(),
            word_ok: Vec::new(),
            spectrum: Vec::new(),
            block_sq: 0.0,
            block_n: 0,
            window: Vec::with_capacity(HK_FRAME),
            previous: None,
            fft: Fft::new(HK_FRAME),
            hann: (0..HK_FRAME)
                .map(|i| {
                    0.5 - 0.5 * (2.0 * std::f64::consts::PI * i as f64 / HK_FRAME as f64).cos()
                })
                .collect(),
            edges,
            re: vec![0.0; HK_FRAME],
            im: vec![0.0; HK_FRAME],
        }
    }
}

impl AudioAnalyzer {
    pub fn push(&mut self, pcm: &[i16]) {
        for &s in pcm {
            let v = s as f64 / 32768.0;
            self.block_sq += v * v;
            self.block_n += 1;
            if self.block_n == BLOCK {
                let rms = (self.block_sq / BLOCK as f64).sqrt();
                let db = if rms > 0.0 {
                    20.0 * rms.log10()
                } else {
                    -100.0
                };
                self.level_db.push(db.clamp(-100.0, 0.0).round() as i8);
                self.block_sq = 0.0;
                self.block_n = 0;
            }
            self.window.push(s as f64);
            if self.window.len() == HK_FRAME {
                self.hash_frame();
                self.window.drain(..HK_HOP);
            }
        }
    }

    fn hash_frame(&mut self) {
        let mut energy = 0.0;
        for i in 0..HK_FRAME {
            let v = self.window[i];
            energy += (v / 32768.0) * (v / 32768.0);
            self.re[i] = v * self.hann[i];
            self.im[i] = 0.0;
        }
        self.fft.run(&mut self.re, &mut self.im);
        let mut bands = [0.0f64; HK_BANDS];
        for (m, band) in bands.iter_mut().enumerate() {
            *band = (self.edges[m]..self.edges[m + 1].max(self.edges[m] + 1))
                .map(|bin| self.re[bin] * self.re[bin] + self.im[bin] * self.im[bin])
                .sum();
        }
        if let Some(prev) = self.previous {
            let mut word = 0u32;
            for m in 0..HK_BANDS - 1 {
                let delta = (bands[m] - bands[m + 1]) - (prev[m] - prev[m + 1]);
                if delta > 0.0 {
                    word |= 1 << m;
                }
            }
            self.words.push(word);
            self.word_ok
                .push((energy / HK_FRAME as f64).sqrt() >= HK_SILENCE_RMS);
            let mut coarse = [0u8; SPECTRUM_BANDS];
            for (k, c) in coarse.iter_mut().enumerate() {
                let hi = if k + 1 == SPECTRUM_BANDS {
                    HK_BANDS
                } else {
                    4 * k + 4
                };
                let power: f64 = bands[4 * k..hi].iter().sum();
                *c = (10.0 * (power + 1.0).log10()).clamp(0.0, 255.0) as u8;
            }
            self.spectrum.push(coarse);
        }
        self.previous = Some(bands);
    }

    /// Fold the audio features into `out` (the video features).
    pub fn finish(self, out: &mut Features) {
        out.level_db = self.level_db;
        out.words = self.words;
        out.word_ok = self.word_ok;
        out.spectrum = self.spectrum;
    }
}

// ---- the ffmpeg child ----------------------------------------------------------------

#[derive(Clone)]
pub struct DecodeOpts {
    pub ffmpeg: std::path::PathBuf,
    /// Wall-clock limit on the decode, not counting time spent paused.
    pub timeout: Duration,
    /// Set while a recording or a live remux runs: the child is stopped
    /// (SIGSTOP) until it clears.
    pub pause: Arc<AtomicBool>,
    /// Set to abandon the decode (shutdown).
    pub cancel: Arc<AtomicBool>,
}

impl DecodeOpts {
    pub fn new(ffmpeg: impl Into<std::path::PathBuf>, timeout: Duration) -> Self {
        DecodeOpts {
            ffmpeg: ffmpeg.into(),
            timeout,
            pause: Arc::default(),
            cancel: Arc::default(),
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct DecodeStats {
    /// CPU seconds (user + system) of the ffmpeg child and of this process's
    /// two reader threads.
    pub cpu_secs: f64,
    pub wall_secs: f64,
    /// Peak resident memory of the ffmpeg child, kB.
    pub child_peak_kb: i64,
}

/// ffmpeg argv: frames to stdout, PCM to fd 3. Two decode threads and no
/// deblocking as in `fingerprint`, and frames nothing else refers to are
/// skipped (the picture is sampled at FPS anyway).
pub fn decode_args(path: &Path) -> Vec<String> {
    let mut a: Vec<String> = [
        "-hide_banner",
        "-loglevel",
        "error",
        "-nostdin",
        "-nostats",
        "-fflags",
        "+discardcorrupt",
        "-skip_loop_filter:v",
        "all",
        "-skip_frame:v",
        "noref",
        "-threads",
        "2",
    ]
    .map(String::from)
    .into();
    a.extend(media_core::local_input::LOCAL_INPUT.map(String::from));
    a.extend(["-i".into(), launch::file_arg(&path.to_string_lossy())]);
    a.extend(
        [
            "-filter_threads",
            "1",
            "-map",
            "0:v:0",
            "-an",
            "-sn",
            "-dn",
            "-vf",
        ]
        .map(String::from),
    );
    a.push(format!(
        "fps={FPS}:start_time=0,scale={W}:{H}:flags=area,format=gray"
    ));
    a.extend(
        [
            "-f", "rawvideo", "pipe:1", "-map", "0:a:0", "-vn", "-sn", "-dn", "-ac", "1", "-af",
        ]
        .map(String::from),
    );
    a.push(format!("aresample={SAMPLE_RATE}:async=1:first_pts=0"));
    a.extend(["-f", "s16le", "pipe:3"].map(String::from));
    a
}

#[cfg(unix)]
fn thread_cpu_secs() -> f64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: clock_gettime writes one timespec we own.
    unsafe {
        libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut ts);
    }
    ts.tv_sec as f64 + ts.tv_nsec as f64 / 1e9
}

/// Decode `path` and analyse it. Blocks the calling thread for the whole
/// decode; call it from a thread of its own.
#[cfg(unix)]
pub fn analyse_file(path: &Path, opts: &DecodeOpts) -> Result<(Features, DecodeStats), String> {
    use std::io::Read;
    use std::os::fd::AsRawFd;
    use std::os::unix::process::CommandExt;
    use std::process::Stdio;

    let (mut pcm_rd, pcm_wr) = std::io::pipe().map_err(|e| format!("pipe: {e}"))?;
    let wr_fd = pcm_wr.as_raw_fd();
    let mut cmd = launch::std_command(launch::Tool::Ffmpeg, &opts.ffmpeg, &decode_args(path))
        .map_err(|e| format!("ffmpeg spawn error: {e}"))?;
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // SAFETY: the closure runs in the forked child before exec and only makes
    // async-signal-safe calls (dup2, fcntl, nice) on an fd this function owns
    // until after spawn.
    unsafe {
        cmd.pre_exec(move || {
            // The PCM pipe becomes the child's fd 3. dup2 clears close-on-exec
            // on the copy; when the pipe already is fd 3, clear it in place.
            let rc = if wr_fd == 3 {
                let flags = libc::fcntl(3, libc::F_GETFD);
                libc::fcntl(3, libc::F_SETFD, flags & !libc::FD_CLOEXEC)
            } else {
                libc::dup2(wr_fd, 3)
            };
            if rc < 0 {
                return Err(std::io::Error::last_os_error());
            }
            // nice 19: the decode yields the CPU to Plex and every transcode.
            libc::nice(19);
            Ok(())
        });
    }
    let started = Instant::now();
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("ffmpeg spawn error: {e}"))?;
    // Our copy of the write end must go, or the PCM reader never sees EOF.
    drop(pcm_wr);
    let pid = child.id() as libc::pid_t;
    let mut stdout = child.stdout.take().expect("stdout piped");
    let mut stderr = child.stderr.take().expect("stderr piped");

    let video = std::thread::spawn(move || {
        let mut an = VideoAnalyzer::default();
        let mut frame = vec![0u8; FRAME_BYTES];
        while stdout.read_exact(&mut frame).is_ok() {
            an.push(&frame);
        }
        (an.finish(), thread_cpu_secs())
    });
    let audio = std::thread::spawn(move || {
        let mut an = AudioAnalyzer::default();
        let mut buf = vec![0u8; 32 * 1024];
        let mut held = 0;
        let mut pcm = Vec::with_capacity(buf.len() / 2);
        loop {
            match pcm_rd.read(&mut buf[held..]) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let have = held + n;
                    pcm.clear();
                    pcm.extend(
                        buf[..have & !1]
                            .chunks_exact(2)
                            .map(|c| i16::from_le_bytes([c[0], c[1]])),
                    );
                    an.push(&pcm);
                    // An odd trailing byte waits for its other half.
                    held = have & 1;
                    if held == 1 {
                        buf[0] = buf[have - 1];
                    }
                }
            }
        }
        (an, thread_cpu_secs())
    });
    let errors = std::thread::spawn(move || {
        let mut tail = Vec::new();
        let mut buf = [0u8; 4096];
        while let Ok(n) = stderr.read(&mut buf) {
            if n == 0 {
                break;
            }
            // Keep the first 4 kB; keep reading so the child never blocks.
            let room = 4096usize.saturating_sub(tail.len());
            tail.extend_from_slice(&buf[..n.min(room)]);
        }
        String::from_utf8_lossy(&tail).trim().to_string()
    });

    // Reap with wait4 so the child's own CPU time comes back with its exit.
    let mut status: libc::c_int = 0;
    // SAFETY: rusage is plain old data; zeroed is a valid value.
    let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
    let mut reap = |flags: libc::c_int| -> bool {
        // SAFETY: wait4 on our own unreaped child with out-pointers we own.
        unsafe { libc::wait4(pid, &mut status, flags, &mut usage) == pid }
    };
    let signal = |sig: libc::c_int| {
        // SAFETY: kill(2) on our own child, not yet reaped; no pointers.
        unsafe {
            libc::kill(pid, sig);
        }
    };
    let (mut ran, mut tick, mut stopped) = (Duration::ZERO, Instant::now(), false);
    let mut failure = None;
    loop {
        if reap(libc::WNOHANG) {
            break;
        }
        let now = Instant::now();
        if !stopped {
            ran += now - tick;
        }
        tick = now;
        let give_up = if opts.cancel.load(Ordering::Relaxed) {
            Some("cancelled".to_string())
        } else if ran > opts.timeout {
            Some(format!("timed out after {} s", opts.timeout.as_secs()))
        } else {
            None
        };
        if let Some(why) = give_up {
            signal(libc::SIGKILL);
            reap(0);
            failure = Some(why);
            break;
        }
        let pause = opts.pause.load(Ordering::Relaxed);
        if pause != stopped {
            signal(if pause { libc::SIGSTOP } else { libc::SIGCONT });
            stopped = pause;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    // std's Child must not reap (or kill) a pid that is already gone.
    drop(child);
    let (mut features, video_cpu) = video.join().map_err(|_| "video thread panicked")?;
    let (audio, audio_cpu) = audio.join().map_err(|_| "audio thread panicked")?;
    audio.finish(&mut features);
    let stderr = errors.join().unwrap_or_default();
    if let Some(why) = failure {
        return Err(why);
    }
    let exited_ok = libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0;
    if !exited_ok {
        let line: String = stderr.chars().take(300).collect();
        return Err(format!("ffmpeg failed (wait status {status}): {line}"));
    }
    let secs = |t: libc::timeval| t.tv_sec as f64 + t.tv_usec as f64 / 1e6;
    let stats = DecodeStats {
        cpu_secs: secs(usage.ru_utime) + secs(usage.ru_stime) + video_cpu + audio_cpu,
        wall_secs: started.elapsed().as_secs_f64(),
        child_peak_kb: usage.ru_maxrss as i64,
    };
    Ok((features, stats))
}

#[cfg(not(unix))]
pub fn analyse_file(_: &Path, _: &DecodeOpts) -> Result<(Features, DecodeStats), String> {
    Err("ad detection needs a unix host".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flag<'a>(a: &'a [String], name: &str) -> &'a str {
        &a[a.iter().position(|x| x == name).unwrap() + 1]
    }

    #[test]
    fn decode_is_one_cheap_local_pass_with_frames_and_pcm_on_separate_pipes() {
        let a = decode_args(Path::new("/rec/a:b.ts"));
        assert_eq!(flag(&a, "-i"), "/rec/a:b.ts");
        assert_eq!(flag(&a, "-protocol_whitelist"), "file");
        assert_eq!(flag(&a, "-threads"), "2");
        assert_eq!(flag(&a, "-skip_loop_filter:v"), "all");
        assert_eq!(flag(&a, "-skip_frame:v"), "noref");
        assert_eq!(
            flag(&a, "-vf"),
            "fps=5:start_time=0,scale=320:180:flags=area,format=gray"
        );
        assert_eq!(flag(&a, "-af"), "aresample=5512:async=1:first_pts=0");
        assert!(a.contains(&"pipe:1".to_string()));
        assert_eq!(a.last().unwrap(), "pipe:3");
        assert_eq!(a.iter().filter(|x| *x == "-i").count(), 1);
    }

    fn lit(level: u8) -> Vec<u8> {
        // A textured frame around `level`.
        (0..FRAME_BYTES)
            .map(|i| level.saturating_add(((i * 37) % 61) as u8))
            .collect()
    }

    #[test]
    fn frames_become_luma_spread_cut_and_bar_features() {
        let mut an = VideoAnalyzer::default();
        let mut boxed = lit(90);
        for row in boxed.chunks_exact_mut(W).take(20) {
            row.fill(16);
        }
        for f in [lit(90), lit(90), vec![16u8; FRAME_BYTES], lit(170), boxed] {
            an.push(&f);
        }
        an.push(&lit(90));
        let f = an.finish();
        assert_eq!(f.luma_mean.len(), 6);
        // Frame 2 is black: dark and flat.
        assert!(f.luma_mean[2] <= BLACK_MEAN && f.luma_std[2] <= BLACK_STD);
        assert!(f.luma_mean[0] > BLACK_MEAN && f.luma_std[0] > BLACK_STD);
        // No change between identical frames, a large one into and out of black.
        assert_eq!(f.diff[1], 0);
        assert!(f.diff[2] > 60 && f.diff[3] > 60);
        // Two seconds: the first has no bars, the second is all lit too.
        assert_eq!(f.bars, vec![Some((0, 0)), Some((0, 0))]);
        assert_eq!(f.edge_info, vec![true, true]);
        assert_eq!(f.edges.len(), 2 * 4 * EDGE_WORDS);
    }

    #[test]
    fn a_letterboxed_frame_reports_its_top_bar() {
        let mut boxed = lit(90);
        for row in boxed.chunks_exact_mut(W).take(22) {
            row.fill(16);
        }
        assert_eq!(bars(&boxed), (22, 0));
        assert_eq!(bars(&lit(90)), (0, 0));
    }

    #[test]
    fn a_three_hour_recording_is_held_in_about_twenty_megabytes() {
        // One minute through both analyzers, then the same rate for 3 h.
        let mut video = VideoAnalyzer::default();
        for i in 0..60 * FPS {
            video.push(&lit(60 + (i % 100) as u8));
        }
        let mut f = video.finish();
        let mut audio = AudioAnalyzer::default();
        audio.push(&tone(440.0, 60.0, 0.3));
        audio.finish(&mut f);
        assert_eq!(
            (f.video_secs(), f.bars.len(), f.edge_info.len()),
            (60.0, 60, 60)
        );
        // All four corners are kept until the logo's is known...
        assert_eq!(f.edges.len(), 60 * 4 * EDGE_WORDS);
        let mb = |bytes: f64| bytes / 1048576.0;
        let one_corner = (EDGE_WORDS * 8) as f64;
        let rest = (f.heap_bytes() - f.edges.len() * 8) as f64 / 60.0;
        // ...which is looked for three times, the last at half an hour: at
        // worst 30 minutes of four corners, 13 MB, and then none at all.
        let worst_before_pick = mb(3.0 * CORNER_PICK_SECS as f64 * (rest + 4.0 * one_corner));
        assert!(worst_before_pick < 14.0, "{worst_before_pick}");
        // With the corner known, one corner a second: 3 h is about 20 MB.
        let three_hours = mb(3.0 * 3600.0 * (rest + one_corner));
        assert!((15.0..24.0).contains(&three_hours), "{three_hours}");
    }

    #[test]
    fn once_the_logos_corner_is_known_only_that_corner_is_kept() {
        // Ten minutes of changing picture with a white box top-right.
        let mut r = crate::ad_detect::logo::tests::rng(5);
        let mut video = VideoAnalyzer::default();
        let mut frame = vec![0u8; FRAME_BYTES];
        for i in 0..CORNER_PICK_SECS * FPS + FPS {
            if i % 7 == 0 {
                // A new picture: soft blobs, different every time.
                let (a, b, c) = (r() * 0.2, r() * 0.2, 60.0 + r() * 80.0);
                for (p, v) in frame.iter_mut().enumerate() {
                    let (x, y) = ((p % W) as f64, (p / W) as f64);
                    *v = (c + 40.0 * (x * a).sin() * (y * b).cos()) as u8;
                }
                for y in 12..24 {
                    frame[y * W + 270..y * W + 300].fill(235);
                }
            }
            video.push(&frame);
        }
        let f = video.finish();
        assert_eq!(f.edge_corner, Some(1));
        assert!(!f.edges_dropped);
        assert_eq!(f.edge_info.len(), CORNER_PICK_SECS + 1);
        assert_eq!(f.edges.len(), (CORNER_PICK_SECS + 1) * EDGE_WORDS);
        let maps = crate::ad_detect::logo::EdgeMaps {
            words: &f.edges,
            corner: f.edge_corner,
        };
        let logo = crate::ad_detect::logo::learn(&maps, &f.edge_info).unwrap();
        assert_eq!(logo.corner, 1);
        assert!(logo.presence.iter().all(|&v| v > 0.8));
    }

    fn tone(hz: f64, secs: f64, amp: f64) -> Vec<i16> {
        (0..(secs * SAMPLE_RATE as f64) as usize)
            .map(|i| {
                let t = i as f64 / SAMPLE_RATE as f64;
                ((2.0 * std::f64::consts::PI * hz * t).sin() * amp * 32767.0) as i16
            })
            .collect()
    }

    #[test]
    fn pcm_becomes_loudness_blocks_and_fingerprint_words_whatever_the_chunking() {
        let mut pcm = tone(440.0, 2.0, 0.5);
        pcm.extend(vec![0i16; SAMPLE_RATE]);
        pcm.extend(tone(900.0, 2.0, 0.25));
        let mut whole = AudioAnalyzer::default();
        whole.push(&pcm);
        let mut pieces = AudioAnalyzer::default();
        for chunk in pcm.chunks(777) {
            pieces.push(chunk);
        }
        let (mut a, mut b) = (Features::default(), Features::default());
        whole.finish(&mut a);
        pieces.finish(&mut b);
        assert_eq!(a.level_db, b.level_db);
        assert_eq!(a.words, b.words);
        assert_eq!(a.spectrum, b.spectrum);
        assert_eq!(a.spectrum.len(), a.words.len());
        assert_eq!(a.level_db.len(), pcm.len() / BLOCK);
        assert_eq!(a.words.len(), (pcm.len() - HK_FRAME) / HK_HOP);
        // A 0.5 sine is -9 dBFS RMS; digital silence is the floor.
        assert_eq!(a.level_db[10], -9);
        let silent = (2.5 / BLOCK_SECS) as usize;
        assert_eq!(a.level_db[silent], -100);
        // Words hashed inside the silence are not usable.
        let quiet_word = (2.3 * SAMPLE_RATE as f64 / HK_HOP as f64) as usize;
        assert!(a.word_ok[2] && !a.word_ok[quiet_word]);
    }
}
