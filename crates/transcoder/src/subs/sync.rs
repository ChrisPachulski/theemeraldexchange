//! Subtitle timing check against the file's own audio.
//!
//! A track is only worth offering if its cues sit on the speech. This module
//! measures that, in two halves:
//!
//! 1. [`SpeechActivity`]: one cheap pass over the audio (8 kHz mono, one niced
//!    single-thread ffmpeg) reduced to a per-10 ms "is someone speaking" value.
//!    Two hours of audio is ~720 k floats; the PCM itself is never held.
//! 2. [`check`]: pure arithmetic on that vector and a cue list. It slides the
//!    cues over the activity (every lag in ±[`MAX_OFFSET_MS`], for each of the
//!    frame-rate ratios in [`SCALES`]) and scores how well cue starts land on
//!    speech onsets. The caller decodes once and checks every track of the file.
//!
//! ## The score
//!
//! Subtitle *starts* are authored tightly against the first word; *ends* linger
//! for reading time. So each cue contributes a balanced step at its start:
//! `+1` over the first second or so that should be speech, and an equal
//! negative area over the half second before. Silence throughout, or speech
//! throughout, scores nothing; an onset at the cue start scores. Summed over
//! the activity with a prefix sum, one lag costs four lookups per cue, so the
//! whole search is `O(cues x lags x scales)` with no FFT and no extra
//! dependency (0.12 s for 918 cues against two hours of audio).
//!
//! ## The confidence
//!
//! The peak is compared with the scores at every other lag of the same scale:
//! `z = (peak - median) / sigma`, a peak-vs-background statistic. Cues from a
//! different programme produce a maximum that is just the largest of some
//! thousands of background values; cues from this programme stand far
//! outside. A track that is already in place gets a second, sharper test: one
//! hypothesis ("there is a peak right here") instead of thousands of lags, so
//! a sparse forced track can be verified where a full search could not find it.
//!
//! The thresholds were chosen on public real speech: LibriSpeech with
//! forced-alignment word timings, assembled into 10-40 minute programmes and
//! mixed with music and sound effects from clean down to 0 dB, on a
//! development split of speakers; the figures beside each constant are from
//! that split.

use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use media_core::launch::{self, Tool};
use tokio::io::AsyncReadExt;

use super::{Cue, SyncVerdict, vtt};

/// Activity frame step.
pub const FRAME_MS: u64 = 10;
/// Sample rate [`SpeechActivity::decode`] asks ffmpeg for. Speech lives below
/// 4 kHz; a lower rate is a cheaper decode and a smaller pipe.
pub const DECODE_SAMPLE_RATE: u32 = 8000;
/// Largest constant offset searched, either direction.
pub const MAX_OFFSET_MS: i64 = 75_000;

/// Timeline ratios tried: `new = old * scale`. Unity, then the six ways a
/// track timed for one of 23.976 / 24 / 25 fps meets a file at another.
pub const SCALES: [f64; 7] = [
    1.0,
    25.0 / 23.976,
    23.976 / 25.0,
    24.0 / 23.976,
    23.976 / 24.0,
    25.0 / 24.0,
    24.0 / 25.0,
];

/// Below this many cues inside the audio nothing is concluded.
pub const MIN_CUES: usize = 12;
/// Below this much detected speech there is nothing to align against.
const MIN_SPEECH_MS: u64 = 20_000;

/// Residual under which a unity-scale track is left untouched (`Verified`).
///
/// Three things set it. (1) Viewers do not notice subtitle timing errors
/// below roughly a fifth of a second, and authoring practice itself places a
/// cue anywhere from on the first word to a few frames ahead of it, so "in
/// sync" is a band, not a point. (2) The measurement has its own error: on
/// the development programmes the measured offset was within 34 ms of the
/// first word's forced-alignment start in the worst case (median 6 ms), so
/// 150 ms is several times the measurement noise and a correct track is never
/// re-timed by noise. (3) Leaving a track untouched is the safe act: an
/// embedded track is right by construction far more often than any estimator.
pub const VERIFIED_RESIDUAL_MS: i64 = 150;

/// Peak-vs-background `z` required to act on a full search.
///
/// Development split (24 programmes, 5 mixes): the largest `z` any of 8,280
/// wrong-programme cue lists reached was 7.1; the smallest for a complete
/// correct track, under any injected offset or scale, was 10.2 (at 0 dB
/// music). The threshold sits between.
const Z_ACCEPT: f32 = 8.5;
/// The best peak must beat the best peak elsewhere (a lag at least
/// [`PEAK_GUARD_MS`] away, or a scale outside the winner's family) by this
/// ratio. Correct tracks that cleared [`Z_ACCEPT`] never fell below 1.46
/// (complete tracks: 2.3).
const RUNNER_UP_RATIO: f32 = 1.3;
/// A non-unity scale must beat the best unity-scale peak by this ratio. On
/// the development split unity never lost to another scale when it was the
/// truth (0 of 2,400), and the true non-unity scale won by at least 1.08.
const SCALE_ADVANTAGE: f32 = 1.03;
/// Fewer cues than this cannot tell a frame-rate ratio from an offset, so
/// only unity is tried. With 12-24 cues, 5 % of correctly timed development
/// tracks scored best at another ratio (and one held-out track was mis-shifted
/// by 0.38 s that way); with 25 or more, none of 4,125 did.
const MIN_CUES_FOR_SCALE: usize = 40;
/// `z` required of the in-place test. It examines one place, not thousands
/// of lags, so its bar is lower: wrong-programme cues reached at most 4.0.
const Z_IN_PLACE: f32 = 5.5;
/// Window the in-place peak must dominate.
pub const LOCAL_WINDOW_MS: i64 = 1_500;
/// With fewer cues than this inside the audio, a missing peak is not evidence
/// of a wrong track: correct tracks of 100-150 cues under 0 dB music fell
/// short of [`Z_ACCEPT`] 6 % of the time, and none of 150 or more ever did.
const MIN_CUES_TO_REJECT: usize = 150;
/// Speech-band energy crosses the activity gate this long after the
/// forced-alignment start of a word (development split mean); removed so
/// that offset zero means "cue starts on the first word".
const ONSET_BIAS_MS: f64 = 40.0;

const COARSE_STEP_MS: i64 = 40;
const FINE_STEP_MS: i64 = 10;
const PEAK_GUARD_MS: i64 = 3_000;

/// Template: the lead-in before a cue start that should be quiet.
const PRE_MS: f64 = 500.0;
/// Template: how much of a cue's tail is assumed to be reading linger.
const LINGER_MS: f64 = 500.0;
/// Template: bounds on the positive part.
const POS_MIN_MS: f64 = 300.0;
const POS_MAX_MS: f64 = 1_000.0;

/// Whole-decode budget. A 2 h stream decodes in well under a minute on a
/// loaded box; this only bounds a wedged ffmpeg.
const DECODE_TIMEOUT: Duration = Duration::from_secs(20 * 60);

/// Why an audio decode produced no activity.
#[derive(Debug, thiserror::Error)]
pub enum SyncError {
    #[error("ffmpeg could not be started: {0}")]
    Spawn(#[from] std::io::Error),
    #[error("audio decode failed: {0}")]
    Decode(String),
    #[error("audio decode timed out")]
    Timeout,
    #[error("the stream decoded to no audio")]
    NoAudio,
}

/// Voice activity of one audio stream, one value in `[0, 1]` per
/// [`FRAME_MS`], with the prefix sum the search runs on.
#[derive(Debug, Clone)]
pub struct SpeechActivity {
    frames: Vec<f32>,
    /// `prefix[k]` = sum of `frames[..k]` minus `k * mean`, so any interval
    /// reads as "more or less speech than average" and time outside the audio
    /// reads as zero.
    prefix: Vec<f64>,
}

impl SpeechActivity {
    /// Build from mono 16-bit PCM at any sample rate.
    pub fn from_pcm_s16le_mono(samples: &[i16], sample_rate: u32) -> Self {
        let mut b = ActivityBuilder::new(sample_rate);
        b.push(samples);
        b.finish()
    }

    /// Build from ready-made per-frame activity in `[0, 1]`.
    pub fn from_frames(frames: Vec<f32>) -> Self {
        let mean = if frames.is_empty() {
            0.0
        } else {
            frames.iter().map(|&v| v as f64).sum::<f64>() / frames.len() as f64
        };
        let mut prefix = Vec::with_capacity(frames.len() + 1);
        let mut acc = 0.0f64;
        prefix.push(0.0);
        for &v in &frames {
            acc += v as f64 - mean;
            prefix.push(acc);
        }
        Self { frames, prefix }
    }

    /// Per-frame activity, [`FRAME_MS`] apart.
    pub fn frames(&self) -> &[f32] {
        &self.frames
    }

    pub fn duration_ms(&self) -> u64 {
        self.frames.len() as u64 * FRAME_MS
    }

    /// Total time judged to be speech.
    pub fn speech_ms(&self) -> u64 {
        self.frames.iter().filter(|&&v| v >= 0.5).count() as u64 * FRAME_MS
    }

    /// Zero-mean activity integrated from the start to frame position `x`
    /// (fractional, clamped to the audio), linear inside a frame.
    #[inline]
    fn integral(&self, x: f64) -> f64 {
        if x <= 0.0 {
            return 0.0;
        }
        let n = self.frames.len();
        if x >= n as f64 {
            return self.prefix[n];
        }
        let i = x as usize;
        let f = x - i as f64;
        self.prefix[i] + (self.prefix[i + 1] - self.prefix[i]) * f
    }

    /// Decode one audio stream of `input` to activity. `audio_index` is the
    /// absolute stream index (`None` = the first audio stream).
    ///
    /// One ffmpeg at `nice 19` with a single decode thread, 8 kHz mono PCM on
    /// stdout, consumed as it arrives: memory is the activity vector, not the
    /// PCM. `aresample=async=1:first_pts=0` pins sample 0 to container time 0
    /// (pads a late-starting stream, fills timestamp gaps), so frame times are
    /// on the clock the cues use.
    pub async fn decode(
        ffmpeg_bin: &str,
        input: &Path,
        audio_index: Option<i64>,
    ) -> Result<SpeechActivity, SyncError> {
        let args = decode_args(&input.to_string_lossy(), audio_index);
        let mut cmd = launch::niced(Tool::Ffmpeg, ffmpeg_bin, &args)?;
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let mut child = cmd.spawn()?;
        let mut stdout = child.stdout.take().expect("piped stdout");
        let mut stderr = child.stderr.take().expect("piped stderr");
        let errors = tokio::spawn(async move {
            let mut buf = Vec::new();
            let _ = (&mut stderr).take(64 * 1024).read_to_end(&mut buf).await;
            // Keep draining so a chatty ffmpeg can never block on the pipe.
            let _ = tokio::io::copy(&mut stderr, &mut tokio::io::sink()).await;
            buf
        });

        let run = async {
            let mut builder = ActivityBuilder::new(DECODE_SAMPLE_RATE);
            let mut buf = vec![0u8; 64 * 1024];
            loop {
                let n = stdout.read(&mut buf).await?;
                if n == 0 {
                    break;
                }
                builder.push_bytes(&buf[..n]);
            }
            let status = child.wait().await?;
            Ok::<_, std::io::Error>((builder, status))
        };
        let (builder, status) = match tokio::time::timeout(DECODE_TIMEOUT, run).await {
            Err(_) => return Err(SyncError::Timeout),
            Ok(Err(e)) => return Err(SyncError::Decode(e.to_string())),
            Ok(Ok(v)) => v,
        };
        if !status.success() {
            let err = errors.await.unwrap_or_default();
            let line = String::from_utf8_lossy(&err)
                .lines()
                .next()
                .unwrap_or("")
                .chars()
                .take(200)
                .collect::<String>();
            return Err(SyncError::Decode(format!("{status}: {line}")));
        }
        if builder.is_empty() {
            return Err(SyncError::NoAudio);
        }
        Ok(builder.finish())
    }
}

/// The arguments of [`SpeechActivity::decode`].
pub(crate) fn decode_args(input: &str, audio_index: Option<i64>) -> Vec<String> {
    let mut a = ["-nostdin", "-v", "error", "-threads", "1"]
        .map(String::from)
        .to_vec();
    a.extend(media_core::local_input::LOCAL_INPUT.map(String::from));
    a.extend(["-i".into(), launch::file_arg(input), "-map".into()]);
    a.push(match audio_index {
        Some(i) => format!("0:{i}"),
        None => "0:a:0".to_string(),
    });
    a.extend(["-vn", "-sn", "-dn", "-ac", "1", "-ar"].map(String::from));
    a.push(DECODE_SAMPLE_RATE.to_string());
    a.extend(
        [
            "-af",
            "aresample=async=1:first_pts=0",
            "-filter_threads",
            "1",
            "-c:a",
            "pcm_s16le",
            "-f",
            "s16le",
            "pipe:1",
        ]
        .map(String::from),
    );
    a.extend(crate::args::clock_anchor(input));
    a
}

/// A second-order IIR section (RBJ cookbook), direct form I.
#[derive(Debug, Clone, Copy)]
struct Biquad {
    b: [f32; 3],
    a: [f32; 2],
    x: [f32; 2],
    y: [f32; 2],
}

impl Biquad {
    fn new(high_pass: bool, cutoff_hz: f32, sample_rate: f32) -> Self {
        let w = 2.0 * std::f32::consts::PI * cutoff_hz / sample_rate;
        let (sin, cos) = w.sin_cos();
        let alpha = sin / (2.0 * std::f32::consts::FRAC_1_SQRT_2);
        let a0 = 1.0 + alpha;
        let b = if high_pass {
            [(1.0 + cos) / 2.0, -(1.0 + cos), (1.0 + cos) / 2.0]
        } else {
            [(1.0 - cos) / 2.0, 1.0 - cos, (1.0 - cos) / 2.0]
        };
        Self {
            b: [b[0] / a0, b[1] / a0, b[2] / a0],
            a: [-2.0 * cos / a0, (1.0 - alpha) / a0],
            x: [0.0; 2],
            y: [0.0; 2],
        }
    }

    #[inline]
    fn step(&mut self, x: f32) -> f32 {
        let y = self.b[0] * x + self.b[1] * self.x[0] + self.b[2] * self.x[1]
            - self.a[0] * self.y[0]
            - self.a[1] * self.y[1];
        self.x = [x, self.x[0]];
        self.y = [y, self.y[0]];
        y
    }
}

/// Streaming PCM -> activity. Feed chunks as they arrive, then [`finish`].
///
/// [`finish`]: ActivityBuilder::finish
#[derive(Debug)]
pub struct ActivityBuilder {
    high: Biquad,
    low: Option<Biquad>,
    frame_len: usize,
    filled: usize,
    energy: f64,
    /// Speech-band level per frame, dB.
    levels: Vec<f32>,
    /// A dangling odd byte between [`push_bytes`](Self::push_bytes) calls.
    carry: Option<u8>,
}

impl ActivityBuilder {
    pub fn new(sample_rate: u32) -> Self {
        let sr = sample_rate.max(1000) as f32;
        Self {
            // Below ~250 Hz is rumble, hum and bass; above ~3.4 kHz carries
            // little speech energy. At 8 kHz the top is already band-limited.
            high: Biquad::new(true, 250.0, sr),
            low: (sr > 8500.0).then(|| Biquad::new(false, 3400.0, sr)),
            frame_len: ((sample_rate.max(1000) as u64 * FRAME_MS) / 1000) as usize,
            filled: 0,
            energy: 0.0,
            levels: Vec::new(),
            carry: None,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.levels.is_empty()
    }

    pub fn push(&mut self, samples: &[i16]) {
        for &s in samples {
            self.sample(s);
        }
    }

    /// Little-endian 16-bit bytes, split anywhere.
    pub fn push_bytes(&mut self, mut bytes: &[u8]) {
        if let Some(lo) = self.carry.take() {
            let Some((&hi, rest)) = bytes.split_first() else {
                self.carry = Some(lo);
                return;
            };
            self.sample(i16::from_le_bytes([lo, hi]));
            bytes = rest;
        }
        let mut pairs = bytes.chunks_exact(2);
        for p in &mut pairs {
            self.sample(i16::from_le_bytes([p[0], p[1]]));
        }
        self.carry = pairs.remainder().first().copied();
    }

    #[inline]
    fn sample(&mut self, s: i16) {
        let mut v = self.high.step(s as f32);
        if let Some(low) = self.low.as_mut() {
            v = low.step(v);
        }
        self.energy += (v as f64) * (v as f64);
        self.filled += 1;
        if self.filled == self.frame_len {
            let mean = self.energy / self.frame_len as f64;
            self.levels.push((10.0 * (mean + 1.0).log10()) as f32);
            self.filled = 0;
            self.energy = 0.0;
        }
    }

    pub fn finish(self) -> SpeechActivity {
        SpeechActivity::from_frames(activity_from_levels(&self.levels))
    }
}

/// Noise-floor window and percentile: the level a frame must clear is the
/// quiet end of what surrounds it, so a music bed raises the bar locally.
const FLOOR_BLOCK: usize = 100; // frames (1 s)
const FLOOR_HALF_WINDOW: usize = 15; // blocks either side
const FLOOR_PERCENTILE: f32 = 0.10;
const TOP_PERCENTILE: f32 = 0.95;
/// dB above the floor where activity starts, and the width of the ramp to 1.
const ACTIVE_LO_DB: f32 = 4.0;
const ACTIVE_RAMP_DB: f32 = 12.0;
/// A frame this far below the loud end of its surroundings (or of the whole
/// file) is not speech however quiet the floor is: digital silence between
/// lines must not make room tone count as talking.
const LOCAL_RANGE_DB: f32 = 28.0;
const GLOBAL_RANGE_DB: f32 = 40.0;

fn percentile(scratch: &mut [f32], p: f32) -> f32 {
    let k = ((scratch.len() - 1) as f32 * p) as usize;
    *scratch.select_nth_unstable_by(k, f32::total_cmp).1
}

/// Per-frame level (dB) -> activity in `[0, 1]`.
fn activity_from_levels(levels: &[f32]) -> Vec<f32> {
    let n = levels.len();
    if n == 0 {
        return Vec::new();
    }
    let blocks = n.div_ceil(FLOOR_BLOCK);
    let mut scratch: Vec<f32> = levels.to_vec();
    let global_gate = percentile(&mut scratch, TOP_PERCENTILE) - GLOBAL_RANGE_DB;
    let mut gate = Vec::with_capacity(blocks);
    for b in 0..blocks {
        let lo = b.saturating_sub(FLOOR_HALF_WINDOW) * FLOOR_BLOCK;
        let hi = ((b + FLOOR_HALF_WINDOW + 1) * FLOOR_BLOCK).min(n);
        scratch.clear();
        scratch.extend_from_slice(&levels[lo..hi]);
        let floor = percentile(&mut scratch, FLOOR_PERCENTILE);
        let top = percentile(&mut scratch, TOP_PERCENTILE);
        gate.push(
            (floor + ACTIVE_LO_DB)
                .max(top - LOCAL_RANGE_DB)
                .max(global_gate),
        );
    }
    let raw: Vec<f32> = levels
        .iter()
        .enumerate()
        .map(|(i, &l)| {
            // Linear interpolation between block centres.
            let x = (i as f32 + 0.5) / FLOOR_BLOCK as f32 - 0.5;
            let b0 = (x.floor().max(0.0) as usize).min(blocks - 1);
            let b1 = (b0 + 1).min(blocks - 1);
            let f = (x - b0 as f32).clamp(0.0, 1.0);
            let g = gate[b0] + (gate[b1] - gate[b0]) * f;
            ((l - g) / ACTIVE_RAMP_DB).clamp(0.0, 1.0)
        })
        .collect();
    // Symmetric 50 ms smoothing: no phase shift, so no timing bias.
    (0..n)
        .map(|i| {
            let lo = i.saturating_sub(2);
            let hi = (i + 3).min(n);
            raw[lo..hi].iter().sum::<f32>() / (hi - lo) as f32
        })
        .collect()
}

/// The measured relation between a cue list and the audio.
#[derive(Debug, Clone, PartialEq)]
pub struct Alignment {
    /// Timeline ratio of the best fit (one of [`SCALES`]).
    pub scale: f64,
    /// `cue * scale - offset_ms` puts the cue on the speech.
    pub offset_ms: i64,
    /// Peak-vs-background of the alignment score: `(peak - median) / sigma`
    /// over all lags of the winning scale, `sigma` the larger of `1.4826 *
    /// MAD` and the standard deviation about the median.
    pub z: f32,
    /// Best score divided by the best competing score (a lag at least 3 s
    /// away, or a scale outside the winner's family); `inf` when nothing else
    /// is positive.
    pub runner_up_ratio: f32,
    /// Best score divided by the best unity-scale score (1 when unity wins).
    pub scale_advantage: f32,
    /// The same statistic for the single hypothesis "these cues are already
    /// in place": set when the best unity-scale score within
    /// ±[`LOCAL_WINDOW_MS`] sits within ±[`VERIFIED_RESIDUAL_MS`] of zero.
    pub in_place: Option<InPlace>,
    /// Cues that land inside the audio at the best fit.
    pub cues: usize,
}

/// Evidence that a track needs no correction.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct InPlace {
    pub offset_ms: i64,
    pub z: f32,
}

/// One weighted interval of the template, in activity frames at lag zero.
#[derive(Clone, Copy)]
struct Span {
    t0: f64,
    t1: f64,
    w: f64,
}

/// A cue that describes a sound rather than carrying speech (`[door slams]`,
/// `(LAUGHTER)`, a line behind a music note). It says nothing about where speech starts.
fn is_sound_cue(text: &str) -> bool {
    let plain = vtt::plain_text(text);
    let t = plain.trim();
    t.contains(['\u{266A}', '\u{266B}'])
        || (t.starts_with('[') && t.ends_with(']'))
        || (t.starts_with('(') && t.ends_with(')'))
}

/// `(start, end)` in ms of the cues to align on, in time order.
fn usable(cues: &[Cue]) -> Vec<(f64, f64)> {
    let pick = |spoken_only: bool| -> Vec<(f64, f64)> {
        cues.iter()
            .filter(|c| c.end_ms > c.start_ms && !(spoken_only && is_sound_cue(&c.text)))
            .map(|c| (c.start_ms as f64, c.end_ms as f64))
            .collect()
    };
    let mut v = pick(true);
    if v.len() < MIN_CUES {
        v = pick(false);
    }
    v.sort_by(|a, b| a.0.total_cmp(&b.0));
    v
}

/// The template at one scale. Each cue is a balanced step at its start:
/// `+1` over the leading part that should be speech, and an equal negative
/// area over the half second before. Silence throughout, or speech
/// throughout, scores zero; only an onset at the cue start scores.
fn template(cues: &[(f64, f64)], scale: f64) -> Vec<Span> {
    let f = scale / FRAME_MS as f64;
    let mut spans = Vec::with_capacity(cues.len() * 2);
    for &(s, e) in cues {
        let pos = (e - s - LINGER_MS).clamp(POS_MIN_MS, POS_MAX_MS);
        spans.push(Span {
            t0: s * f,
            t1: (s + pos) * f,
            w: 1.0,
        });
        spans.push(Span {
            t0: (s - PRE_MS) * f,
            t1: s * f,
            w: -pos / PRE_MS,
        });
    }
    spans
}

/// Score at a lag given in (fractional) frames.
#[inline]
fn score(activity: &SpeechActivity, spans: &[Span], lag: f64) -> f64 {
    let mut total = 0.0;
    for sp in spans {
        total += sp.w * (activity.integral(sp.t1 + lag) - activity.integral(sp.t0 + lag));
    }
    total
}

/// Score at a whole-frame lag with span edges rounded to frames: the coarse
/// pass, with no interpolation.
#[inline]
fn score_coarse(activity: &SpeechActivity, edges: &[(i64, i64, f64)], lag: i64) -> f64 {
    let n = activity.frames.len() as i64;
    let mut total = 0.0;
    for &(a, b, w) in edges {
        let a = (a + lag).clamp(0, n) as usize;
        let b = (b + lag).clamp(0, n) as usize;
        total += w * (activity.prefix[b] - activity.prefix[a]);
    }
    total
}

struct ScaleResult {
    scale: f64,
    /// Lag of the peak, ms (cues must move by this much).
    lag_ms: f64,
    peak: f64,
    median: f64,
    sigma: f64,
    /// Best score at least [`PEAK_GUARD_MS`] from the peak.
    second: f64,
}

impl ScaleResult {
    fn z(&self, score: f64) -> f32 {
        ((score - self.median) / self.sigma) as f32
    }
}

const FRAME: i64 = FRAME_MS as i64;

/// Best lag in `[lo, hi]` ms at the fine step, refined with a parabola.
fn fine_peak(activity: &SpeechActivity, spans: &[Span], lo: i64, hi: i64) -> (f64, f64) {
    let n = ((hi - lo) / FINE_STEP_MS) as usize + 1;
    let fine: Vec<f64> = (0..n)
        .map(|i| {
            let lag = lo + i as i64 * FINE_STEP_MS;
            score(activity, spans, lag as f64 / FRAME_MS as f64)
        })
        .collect();
    let (fi, &peak) = fine
        .iter()
        .enumerate()
        .max_by(|a, b| a.1.total_cmp(b.1))
        .expect("non-empty fine range");
    let mut lag_ms = (lo + fi as i64 * FINE_STEP_MS) as f64;
    if fi > 0 && fi + 1 < fine.len() {
        let (l, c, r) = (fine[fi - 1], fine[fi], fine[fi + 1]);
        let denom = l - 2.0 * c + r;
        if denom < 0.0 {
            lag_ms += (0.5 * (l - r) / denom).clamp(-0.5, 0.5) * FINE_STEP_MS as f64;
        }
    }
    (lag_ms, peak)
}

fn search_scale(activity: &SpeechActivity, spans: &[Span], scale: f64) -> ScaleResult {
    let edges: Vec<(i64, i64, f64)> = spans
        .iter()
        .map(|s| (s.t0.round() as i64, s.t1.round() as i64, s.w))
        .collect();
    let steps = (2 * MAX_OFFSET_MS / COARSE_STEP_MS) as usize + 1;
    let coarse: Vec<f64> = (0..steps)
        .map(|i| {
            let lag = -MAX_OFFSET_MS + i as i64 * COARSE_STEP_MS;
            score_coarse(activity, &edges, lag / FRAME)
        })
        .collect();
    let (best_i, _) = coarse
        .iter()
        .enumerate()
        .max_by(|a, b| a.1.total_cmp(b.1))
        .expect("non-empty lag range");
    let coarse_lag = -MAX_OFFSET_MS + best_i as i64 * COARSE_STEP_MS;
    let (lag_ms, peak) = fine_peak(
        activity,
        spans,
        coarse_lag - 2 * COARSE_STEP_MS,
        coarse_lag + 2 * COARSE_STEP_MS,
    );

    let guard = (PEAK_GUARD_MS / COARSE_STEP_MS) as usize;
    let mut background: Vec<f64> = Vec::with_capacity(steps);
    let mut second = f64::NEG_INFINITY;
    for (i, &v) in coarse.iter().enumerate() {
        if i.abs_diff(best_i) > guard {
            background.push(v);
            second = second.max(v);
        }
    }
    let median = median_of(&mut background);
    let mut dev: Vec<f64> = background.iter().map(|v| (v - median).abs()).collect();
    let mad_sigma = 1.4826 * median_of(&mut dev);
    // When cues hang off the end of the audio, or the audio is digitally
    // silent between lines, most lags score exactly the same and the MAD
    // collapses; the plain deviation does not. Take the larger.
    let var = dev.iter().map(|d| d * d).sum::<f64>() / dev.len().max(1) as f64;
    let sigma = mad_sigma.max(var.sqrt()).max(1e-9);
    ScaleResult {
        scale,
        lag_ms,
        peak,
        median,
        sigma,
        second,
    }
}

fn median_of(v: &mut [f64]) -> f64 {
    if v.is_empty() {
        return 0.0;
    }
    let mid = v.len() / 2;
    *v.select_nth_unstable_by(mid, f64::total_cmp).1
}

/// The two scales describe nearly the same timeline (23.976 vs 24 fps is
/// 0.1 %), so one's peak is the other's shoulder, not a rival.
fn same_family(a: f64, b: f64) -> bool {
    (a / b - 1.0).abs() < 0.005
}

/// A lag (how far cues must move to sit on the energy onsets) as the
/// `offset_ms` of a verdict.
fn lag_to_offset(lag_ms: f64) -> i64 {
    (ONSET_BIAS_MS - lag_ms).round() as i64
}

/// Measure where `cues` best fit `activity`, with no judgement applied.
/// `None` when there are no usable cues or no audio.
pub fn measure(activity: &SpeechActivity, cues: &[Cue]) -> Option<Alignment> {
    let times = usable(cues);
    if times.is_empty() || activity.frames.is_empty() {
        return None;
    }
    let mut unity_spans = Vec::new();
    let scales = if times.len() < MIN_CUES_FOR_SCALE {
        &SCALES[..1]
    } else {
        &SCALES[..]
    };
    let results: Vec<ScaleResult> = scales
        .iter()
        .map(|&s| {
            let spans = template(&times, s);
            let r = search_scale(activity, &spans, s);
            if s == 1.0 {
                unity_spans = spans;
            }
            r
        })
        .collect();
    let best = results
        .iter()
        .max_by(|a, b| a.peak.total_cmp(&b.peak))
        .expect("SCALES is non-empty");
    let unity = &results[0];
    let rival = results
        .iter()
        .filter(|r| !same_family(r.scale, best.scale))
        .map(|r| r.peak)
        .fold(best.second, f64::max);
    let ratio = |num: f64, den: f64| {
        if den > 0.0 {
            (num / den) as f32
        } else {
            f32::INFINITY
        }
    };

    let bias = ONSET_BIAS_MS.round() as i64;
    let (local_lag, local_peak) = fine_peak(
        activity,
        &unity_spans,
        bias - LOCAL_WINDOW_MS,
        bias + LOCAL_WINDOW_MS,
    );
    let local_offset = lag_to_offset(local_lag);
    let in_place = (local_offset.abs() <= VERIFIED_RESIDUAL_MS).then(|| InPlace {
        offset_ms: local_offset,
        z: unity.z(local_peak),
    });

    Some(Alignment {
        scale: best.scale,
        offset_ms: lag_to_offset(best.lag_ms),
        z: best.z(best.peak),
        runner_up_ratio: ratio(best.peak, rival),
        scale_advantage: ratio(best.peak, unity.peak),
        in_place,
        cues: {
            let end = activity.duration_ms() as f64;
            times
                .iter()
                .filter(|(s, _)| (0.0..=end).contains(&(s * best.scale + best.lag_ms)))
                .count()
        },
    })
}

/// Map a `z` against its threshold to a `[0, 1]` confidence for display and
/// logs: 0.5 at the threshold, saturating far above it.
fn confidence(z: f32, threshold: f32) -> f32 {
    let x = (z / threshold).max(0.0);
    (x * x / (1.0 + x * x)).clamp(0.0, 1.0)
}

/// Check `cues` against `activity`: the verdict, and the cues to store
/// (re-timed when the verdict is `Shifted`, otherwise exactly as given).
///
/// * `Verified`: the cues sit on the speech within
///   [`VERIFIED_RESIDUAL_MS`], either as the confident global best fit or, for
///   tracks too sparse to win a search over every lag, by the single test "is
///   there an alignment peak right here".
/// * `Shifted`: a confident best fit elsewhere; cues are re-timed.
/// * `Rejected`: enough cues to expect a clear answer, and none.
/// * `Unchecked`: no audio, no speech, too few cues, or too few cues for a
///   missing peak to mean anything.
pub fn check(activity: &SpeechActivity, cues: &[Cue]) -> (SyncVerdict, Vec<Cue>) {
    let unchecked = |reason: &str| {
        (
            SyncVerdict::Unchecked {
                reason: reason.to_string(),
            },
            cues.to_vec(),
        )
    };
    if activity.frames.is_empty() {
        return unchecked("no_audio");
    }
    if activity.speech_ms() < MIN_SPEECH_MS {
        return unchecked("no_speech");
    }
    let Some(m) = measure(activity, cues).filter(|m| m.cues >= MIN_CUES) else {
        return unchecked("too_few_cues");
    };

    let unity = m.scale == 1.0;
    let confident = m.z >= Z_ACCEPT
        && m.runner_up_ratio >= RUNNER_UP_RATIO
        && (unity || m.scale_advantage >= SCALE_ADVANTAGE);
    if confident && unity && m.offset_ms.abs() <= VERIFIED_RESIDUAL_MS {
        return (
            SyncVerdict::Verified {
                offset_ms: m.offset_ms,
                confidence: confidence(m.z, Z_ACCEPT),
            },
            cues.to_vec(),
        );
    }
    if confident {
        return (
            SyncVerdict::Shifted {
                offset_ms: m.offset_ms,
                scale: m.scale,
                confidence: confidence(m.z, Z_ACCEPT),
            },
            vtt::retime(cues, m.offset_ms, m.scale),
        );
    }
    if let Some(p) = m.in_place.filter(|p| p.z >= Z_IN_PLACE) {
        return (
            SyncVerdict::Verified {
                offset_ms: p.offset_ms,
                confidence: confidence(p.z, Z_IN_PLACE),
            },
            cues.to_vec(),
        );
    }
    if m.cues < MIN_CUES_TO_REJECT {
        return unchecked("inconclusive");
    }
    let reason = if m.z < Z_ACCEPT {
        format!("no_alignment (z={:.1})", m.z)
    } else if m.runner_up_ratio < RUNNER_UP_RATIO {
        format!("ambiguous_alignment (ratio={:.2})", m.runner_up_ratio)
    } else {
        format!("ambiguous_scale (advantage={:.2})", m.scale_advantage)
    };
    (SyncVerdict::Rejected { reason }, cues.to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Lcg(u64);
    impl Lcg {
        fn unit(&mut self) -> f64 {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            ((self.0 >> 11) as f64) / ((1u64 << 53) as f64)
        }
        fn range(&mut self, lo: f64, hi: f64) -> f64 {
            lo + (hi - lo) * self.unit()
        }
    }

    /// A synthetic programme: bursts of "speech" separated by pauses, and the
    /// cues a subtitler would write for them (start on the burst, linger after).
    fn programme(seed: u64, minutes: u64) -> (SpeechActivity, Vec<Cue>) {
        let mut rng = Lcg(seed);
        let n = (minutes * 60 * 1000 / FRAME_MS) as usize;
        let mut frames: Vec<f32> = (0..n).map(|_| rng.range(0.0, 0.08) as f32).collect();
        let mut cues = Vec::new();
        let mut t = 8_000.0;
        loop {
            let dur = rng.range(800.0, 4_000.0);
            if t + dur + 2_000.0 > (n as u64 * FRAME_MS) as f64 {
                break;
            }
            let (a, b) = ((t / 10.0) as usize, ((t + dur) / 10.0) as usize);
            for f in &mut frames[a..b] {
                *f = rng.range(0.85, 1.0) as f32;
            }
            let gap = if rng.unit() < 0.1 {
                rng.range(5_000.0, 30_000.0)
            } else {
                rng.range(300.0, 3_000.0)
            };
            let linger = rng.range(200.0, 1_000.0).min(gap - 80.0);
            cues.push(Cue {
                start_ms: (a as u64) * 10,
                end_ms: (b as u64) * 10 + linger as u64,
                text: format!("line {}", cues.len()),
            });
            t += dur + gap;
        }
        (SpeechActivity::from_frames(frames), cues)
    }

    /// What a mistimed file holds: `bad = good * ratio + offset`.
    fn corrupt(cues: &[Cue], ratio: f64, offset_ms: i64) -> Vec<Cue> {
        cues.iter()
            .filter_map(|c| {
                let s = (c.start_ms as f64 * ratio).round() as i64 + offset_ms;
                let e = (c.end_ms as f64 * ratio).round() as i64 + offset_ms;
                (s >= 0).then(|| Cue {
                    start_ms: s as u64,
                    end_ms: e as u64,
                    text: c.text.clone(),
                })
            })
            .collect()
    }

    /// Largest start-time error of `got` against `truth`, matching by text.
    fn worst_error_ms(got: &[Cue], truth: &[Cue]) -> i64 {
        assert!(!got.is_empty());
        got.iter()
            .map(|g| {
                let t = truth.iter().find(|t| t.text == g.text).expect("same cue");
                (g.start_ms as i64 - t.start_ms as i64).abs()
            })
            .max()
            .unwrap()
    }

    #[test]
    fn a_track_already_on_the_speech_is_verified_and_left_untouched() {
        let (activity, cues) = programme(1, 20);
        let (verdict, stored) = check(&activity, &cues);
        match verdict {
            SyncVerdict::Verified {
                offset_ms,
                confidence,
            } => {
                assert!(offset_ms.abs() <= 80, "residual {offset_ms}");
                assert!(confidence > 0.5);
            }
            other => panic!("expected Verified, got {other:?}"),
        }
        assert_eq!(stored, cues);
    }

    #[test]
    fn a_small_residual_stays_verified_rather_than_being_nudged() {
        let (activity, cues) = programme(2, 20);
        for off in [-100, 100] {
            let bad = corrupt(&cues, 1.0, off);
            let (verdict, stored) = check(&activity, &bad);
            assert!(
                matches!(verdict, SyncVerdict::Verified { .. }),
                "{off}: {verdict:?}"
            );
            assert_eq!(stored, bad);
        }
    }

    #[test]
    fn constant_offsets_out_to_a_minute_are_corrected() {
        let (activity, cues) = programme(3, 20);
        for off in [
            -60_000, -30_000, -5_000, -2_000, -1_000, -500, 500, 1_000, 2_000, 5_000, 30_000,
            60_000,
        ] {
            let bad = corrupt(&cues, 1.0, off);
            let (verdict, stored) = check(&activity, &bad);
            match verdict {
                SyncVerdict::Shifted {
                    offset_ms, scale, ..
                } => {
                    assert_eq!(scale, 1.0, "{off}");
                    assert!((offset_ms - off).abs() <= 80, "{off}: measured {offset_ms}");
                }
                other => panic!("{off}: expected Shifted, got {other:?}"),
            }
            assert!(worst_error_ms(&stored, &cues) <= 80, "{off}");
        }
    }

    #[test]
    fn frame_rate_mismatches_with_an_offset_are_corrected() {
        let (activity, cues) = programme(4, 30);
        for (a, b) in [
            (23.976, 25.0),
            (25.0, 23.976),
            (23.976, 24.0),
            (24.0, 23.976),
            (24.0, 25.0),
            (25.0, 24.0),
        ] {
            for off in [0, 1_700, -12_000] {
                let ratio = a / b;
                let bad = corrupt(&cues, ratio, off);
                let (verdict, stored) = check(&activity, &bad);
                match verdict {
                    SyncVerdict::Shifted { scale, .. } => {
                        assert!(
                            (scale * ratio - 1.0).abs() < 1e-6,
                            "{a}->{b}: scale {scale}"
                        );
                    }
                    other => panic!("{a}->{b} {off}: expected Shifted, got {other:?}"),
                }
                assert!(
                    worst_error_ms(&stored, &cues) <= 100,
                    "{a}->{b} {off}: {}",
                    worst_error_ms(&stored, &cues)
                );
            }
        }
    }

    #[test]
    fn another_programmes_cues_are_rejected() {
        let (activity, _) = programme(5, 30);
        for seed in 6..12 {
            let (_, other) = programme(seed, 30);
            assert!(other.len() >= MIN_CUES_TO_REJECT);
            let (verdict, stored) = check(&activity, &other);
            assert!(
                matches!(verdict, SyncVerdict::Rejected { .. }),
                "seed {seed}: {verdict:?}"
            );
            assert_eq!(stored, other);
        }
    }

    #[test]
    fn a_sparse_track_in_place_is_verified_and_a_sparse_wrong_one_is_not_accepted() {
        let (activity, cues) = programme(12, 30);
        let sparse: Vec<Cue> = cues.iter().step_by(cues.len() / 20).cloned().collect();
        assert!(sparse.len() >= MIN_CUES && sparse.len() < 30);
        let (verdict, _) = check(&activity, &sparse);
        assert!(
            matches!(verdict, SyncVerdict::Verified { .. }),
            "{verdict:?}"
        );

        let (_, other) = programme(13, 30);
        let wrong: Vec<Cue> = other.iter().step_by(other.len() / 20).cloned().collect();
        let (verdict, _) = check(&activity, &wrong);
        assert_eq!(
            verdict,
            SyncVerdict::Unchecked {
                reason: "inconclusive".into()
            }
        );
    }

    #[test]
    fn a_sparse_track_is_never_given_a_frame_rate_correction() {
        let (activity, cues) = programme(16, 30);
        let sparse: Vec<Cue> = cues.iter().step_by(cues.len() / 20).cloned().collect();
        assert!(sparse.len() < MIN_CUES_FOR_SCALE);
        for off in [0, 2_000] {
            let m = measure(&activity, &corrupt(&sparse, 1.0, off)).unwrap();
            assert_eq!(m.scale, 1.0);
            assert_eq!(m.scale_advantage, 1.0);
        }
        // Timed for another frame rate, it is left undecided, not "fixed".
        let (verdict, _) = check(&activity, &corrupt(&sparse, 24.0 / 25.0, 0));
        assert!(
            matches!(verdict, SyncVerdict::Unchecked { .. }),
            "{verdict:?}"
        );
    }

    #[test]
    fn nothing_to_check_is_unchecked_not_rejected() {
        let (activity, cues) = programme(14, 10);
        let reason = |v: SyncVerdict| match v {
            SyncVerdict::Unchecked { reason } => reason,
            other => panic!("expected Unchecked, got {other:?}"),
        };
        assert_eq!(reason(check(&activity, &cues[..5]).0), "too_few_cues");
        assert_eq!(reason(check(&activity, &[]).0), "too_few_cues");
        let silent = SpeechActivity::from_frames(vec![0.0; 60_000]);
        assert_eq!(reason(check(&silent, &cues).0), "no_speech");
        let empty = SpeechActivity::from_frames(Vec::new());
        assert_eq!(reason(check(&empty, &cues).0), "no_audio");
        assert!(measure(&empty, &cues).is_none());
    }

    #[test]
    fn sound_description_cues_do_not_take_part() {
        assert!(is_sound_cue("[door slams]"));
        assert!(is_sound_cue("<i>(LAUGHTER)</i>"));
        assert!(is_sound_cue("\u{266A} la la \u{266A}"));
        assert!(!is_sound_cue("[whispering] Not here."));
        assert!(!is_sound_cue("Hello (again)."));

        let (activity, cues) = programme(15, 20);
        let mut sdh = cues.clone();
        // Sound cues parked in the pauses, where there is no speech.
        for pair in cues.windows(2) {
            if pair[1].start_ms - pair[0].end_ms > 4_000 {
                sdh.push(Cue {
                    start_ms: pair[0].end_ms + 500,
                    end_ms: pair[0].end_ms + 3_000,
                    text: "[wind howling]".into(),
                });
            }
        }
        sdh.sort_by_key(|c| c.start_ms);
        assert!(sdh.len() > cues.len());
        let m = measure(&activity, &sdh).unwrap();
        assert_eq!(m.cues, cues.len());
        assert!(matches!(
            check(&activity, &sdh).0,
            SyncVerdict::Verified { .. }
        ));
    }

    /// Noise bursts over a quiet floor, as 8 kHz PCM.
    fn pcm_bursts(seconds: usize, bursts: &[(usize, usize)]) -> Vec<i16> {
        let mut rng = Lcg(99);
        (0..seconds * 8000)
            .map(|i| {
                let ms = i / 8;
                let loud = bursts.iter().any(|&(a, b)| ms >= a && ms < b);
                let amp = if loud { 6000.0 } else { 20.0 };
                (rng.range(-1.0, 1.0) * amp) as i16
            })
            .collect()
    }

    #[test]
    fn pcm_becomes_activity_on_the_right_frames() {
        let bursts = [(1_000, 2_500), (4_000, 4_600), (7_000, 9_000)];
        let pcm = pcm_bursts(12, &bursts);
        let activity = SpeechActivity::from_pcm_s16le_mono(&pcm, 8000);
        assert_eq!(activity.frames().len(), 1200);
        assert_eq!(activity.duration_ms(), 12_000);
        for (i, &v) in activity.frames().iter().enumerate() {
            let ms = i * 10;
            // Away from the edges (smoothing) the decision is clean.
            let inside = bursts.iter().any(|&(a, b)| ms >= a + 50 && ms + 50 < b);
            let outside = bursts.iter().all(|&(a, b)| ms + 50 < a || ms >= b + 50);
            if inside {
                assert!(v > 0.9, "frame at {ms} ms: {v}");
            }
            if outside {
                assert!(v < 0.1, "frame at {ms} ms: {v}");
            }
        }
        assert!((4_050..=4_150).contains(&activity.speech_ms()));
    }

    #[test]
    fn other_sample_rates_give_the_same_frames() {
        let bursts = [(1_000, 2_500), (4_000, 4_600)];
        let pcm8 = pcm_bursts(6, &bursts);
        // Sample-and-hold to 16 kHz: same envelope.
        let pcm16: Vec<i16> = pcm8.iter().flat_map(|&s| [s, s]).collect();
        let a = SpeechActivity::from_pcm_s16le_mono(&pcm8, 8000);
        let b = SpeechActivity::from_pcm_s16le_mono(&pcm16, 16000);
        assert_eq!(a.frames().len(), b.frames().len());
        let differing = a
            .frames()
            .iter()
            .zip(b.frames())
            .filter(|(x, y)| (**x >= 0.5) != (**y >= 0.5))
            .count();
        assert!(differing <= 4, "{differing} frames differ");
    }

    #[test]
    fn streamed_bytes_split_anywhere_match_one_push() {
        let pcm = pcm_bursts(5, &[(500, 1_500), (3_000, 4_000)]);
        let bytes: Vec<u8> = pcm.iter().flat_map(|s| s.to_le_bytes()).collect();
        let whole = SpeechActivity::from_pcm_s16le_mono(&pcm, 8000);
        let mut b = ActivityBuilder::new(8000);
        assert!(b.is_empty());
        let mut rest = &bytes[..];
        let mut k = 1usize;
        while !rest.is_empty() {
            let take = (k * 7919 % 4001 + 1).min(rest.len());
            b.push_bytes(&rest[..take]);
            b.push_bytes(&[]);
            rest = &rest[take..];
            k += 1;
        }
        assert_eq!(b.finish().frames(), whole.frames());
    }

    #[test]
    fn a_loud_bed_does_not_hide_speech_and_silence_does_not_invent_it() {
        // Constant bed with bursts 10 dB above it: the bed is the floor.
        let mut rng = Lcg(7);
        let bursts = [(2_000usize, 4_000usize), (6_000, 8_000)];
        let pcm: Vec<i16> = (0..10 * 8000)
            .map(|i| {
                let ms = i / 8;
                let amp = if bursts.iter().any(|&(a, b)| ms >= a && ms < b) {
                    6000.0
                } else {
                    1900.0
                };
                (rng.range(-1.0, 1.0) * amp) as i16
            })
            .collect();
        let a = SpeechActivity::from_pcm_s16le_mono(&pcm, 8000);
        let mean = |lo: usize, hi: usize| a.frames()[lo..hi].iter().sum::<f32>() / (hi - lo) as f32;
        assert!(mean(220, 380) > mean(450, 580) + 0.3);
        // Pure digital silence is not speech.
        let quiet = SpeechActivity::from_pcm_s16le_mono(&vec![0i16; 80_000], 8000);
        assert_eq!(quiet.speech_ms(), 0);
    }

    #[cfg(feature = "requires-ffmpeg")]
    #[tokio::test]
    async fn decode_reads_a_real_file_on_the_container_clock() {
        // Video from 0, audio delayed 2 s: activity must be 2 s late too.
        let dir = tempfile::tempdir().unwrap();
        let bursts = [(1_000, 2_500), (4_000, 4_600), (7_000, 9_000)];
        let pcm = pcm_bursts(12, &bursts);
        let raw = dir.path().join("a.raw");
        std::fs::write(
            &raw,
            pcm.iter()
                .flat_map(|s| s.to_le_bytes())
                .collect::<Vec<u8>>(),
        )
        .unwrap();
        // MPEG-TS too, where ffmpeg would start the clock at the audio itself.
        // Set the delay on output. FFmpeg 9 ignores input -itsoffset for raw s16le.
        for (name, codec) in [("delayed.mkv", "flac"), ("delayed.ts", "ac3")] {
            let mkv = dir.path().join(name);
            let status = std::process::Command::new("ffmpeg")
                .args(["-v", "error", "-y", "-f", "lavfi", "-i"])
                .arg("color=c=black:s=64x64:r=5:d=14")
                .args(["-f", "s16le", "-ar", "8000", "-ac", "1", "-i"])
                .arg(&raw)
                .args([
                    "-map",
                    "0:v",
                    "-map",
                    "1:a",
                    "-c:v",
                    "mpeg4",
                    "-ar",
                    "48000",
                    "-c:a",
                    codec,
                    "-af",
                    "asetpts=PTS+2/TB",
                ])
                .arg(&mkv)
                .status()
                .unwrap();
            assert!(status.success());
            for index in [None, Some(1)] {
                let a = SpeechActivity::decode("ffmpeg", &mkv, index).await.unwrap();
                assert!((a.duration_ms() as i64 - 14_000).abs() <= 100);
                let f = a.frames();
                assert!(f[0..290].iter().all(|&v| v < 0.2), "padding is silent");
                assert!(
                    f[310..440].iter().all(|&v| v > 0.8),
                    "first burst at 3.0-4.5 s"
                );
                assert!(f[470..590].iter().all(|&v| v < 0.2));
            }
            assert!(matches!(
                SpeechActivity::decode("ffmpeg", &mkv, Some(7)).await,
                Err(SyncError::Decode(_))
            ));
            assert!(
                SpeechActivity::decode("ffmpeg", &dir.path().join("missing.mkv"), None)
                    .await
                    .is_err()
            );
        }
    }
}
