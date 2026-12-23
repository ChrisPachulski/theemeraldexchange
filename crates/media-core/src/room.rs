//! Room correction as ffmpeg plays it: the FIR matrix a profile stores, its
//! wire form in the transcoder grant, and the filter graph that applies it.
//! Shared by media-core (test programme of a verify session) and the
//! transcoder (films), so both run the sound through the same graph.
//!
//! The graph convolves every non-silent input/output pair in ONE `afir`:
//! `pan` copies each source channel once per pair, `afir` filters pair `k`
//! with channel `k` of an impulse-response WAV, and `pan` sums the pairs into
//! the speakers.
//!
//! How loud `afir` plays is not the same everywhere:
//! - By default it rescales its impulse responses, and the option that turns
//!   this off differs between ffmpeg releases. Every response is therefore
//!   stored with an absolute sum of 1, which makes that rescaling a no-op, and
//!   its real gain is applied in the second `pan`.
//! - ffmpeg 5.1 also plays everything twice as loud, whatever the options. So
//!   the gain left over is measured, not assumed: [`FirProbe`] runs a short
//!   known signal through the very binary that will play the film, and the
//!   second `pan` divides the result out. A [`RoomMatrix`] has no graph; only a
//!   [`PlayableRoom`], which needs that measurement, does.
//!
//! `alimiter` runs on one or two channels at a time: in 5.1 (and before) it
//! returns garbage, wrong signs included, as soon as it limits three or more.

use std::fmt::Write as _;
use std::process::Stdio;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use room_correction::SAMPLE_RATE;
pub use room_correction::{FilterMatrix, Layout};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt as _;

use crate::capability::ClientCaps;
use crate::launch::{self, Tool};
use crate::models::AudioTrack;

/// Longest filter accepted from the database or the wire.
pub const MAX_TAPS: usize = 32_768;
/// Longest filter delay accepted: one second.
const MAX_LATENCY: usize = SAMPLE_RATE as usize;

/// `afir` in ffmpeg 5.1 returns noise for responses under 8 samples; shorter
/// ones are padded with silence to this.
const MIN_IMPULSE: usize = 64;

/// Limiter look-ahead. `alimiter` delays the sound by `attack` less one sample.
const LIMITER_ATTACK_MS: usize = 5;
const LIMITER_DELAY: usize = SAMPLE_RATE as usize * LIMITER_ATTACK_MS / 1000 - 1;
/// About -1 dBFS, which leaves AAC room to overshoot.
const LIMITER_CEILING: f32 = 0.891;

/// One input channel's contribution to one speaker.
#[derive(Clone, Debug, PartialEq)]
struct Pair {
    input: usize,
    output: usize,
    /// Absolute sum of the real filter; `taps` is divided by it.
    gain: f32,
    taps: Vec<f32>,
}

/// A profile's filters, ready to play. Equality is by content digest, so two
/// transcode plans compare equal only for the same filters.
#[derive(Clone, Debug)]
pub struct RoomMatrix {
    layout: Layout,
    taps: usize,
    latency: usize,
    pairs: Vec<Pair>,
    digest: String,
}

impl PartialEq for RoomMatrix {
    fn eq(&self, other: &Self) -> bool {
        self.digest == other.digest
    }
}

impl Eq for RoomMatrix {}

/// The matrix in the transcoder grant and in `room_profiles`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RoomWire {
    pub layout: Layout,
    pub taps: usize,
    pub latency_samples: usize,
    /// `[input, output]` of each stored filter; absent pairs are silent.
    pub pairs: Vec<[usize; 2]>,
    /// The filters in `pairs` order, little-endian f32, base64.
    pub filters: String,
}

impl RoomMatrix {
    /// `Err` when the shape does not fit the layout or a value is not finite.
    pub fn new(layout: Layout, matrix: &FilterMatrix) -> Result<Self, String> {
        let n = layout.channels();
        if matrix.inputs != n || matrix.outputs != n {
            return Err(format!(
                "{}x{} filters for layout {layout}",
                matrix.inputs, matrix.outputs
            ));
        }
        if matrix.data.len() != n * n * matrix.taps {
            return Err("filter data does not match its shape".into());
        }
        let pairs = (0..n)
            .flat_map(|i| (0..n).map(move |o| (i, o)))
            .map(|(i, o)| (i, o, matrix.filter(i, o).to_vec()))
            .collect();
        Self::build(layout, matrix.taps, matrix.latency_samples, pairs)
    }

    /// From stored parts: `filters` holds one filter per entry of `pairs`.
    pub fn from_parts(
        layout: Layout,
        taps: usize,
        latency: usize,
        pairs: &[[usize; 2]],
        filters: &[u8],
    ) -> Result<Self, String> {
        let n = layout.channels();
        if taps == 0 || taps > MAX_TAPS {
            return Err(format!("{taps} taps"));
        }
        if pairs.len() > n * n || filters.len() != pairs.len() * taps * 4 {
            return Err("filter data does not match its shape".into());
        }
        let mut seen = vec![false; n * n];
        for &[i, o] in pairs {
            if i >= n || o >= n || std::mem::replace(&mut seen[i * n + o], true) {
                return Err(format!("bad channel pair {i},{o}"));
            }
        }
        let pairs = pairs
            .iter()
            .zip(filters.chunks_exact(taps * 4))
            .map(|(&[i, o], raw)| {
                let taps = raw
                    .chunks_exact(4)
                    .map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]]))
                    .collect();
                (i, o, taps)
            })
            .collect();
        Self::build(layout, taps, latency, pairs)
    }

    fn build(
        layout: Layout,
        taps: usize,
        latency: usize,
        raw: Vec<(usize, usize, Vec<f32>)>,
    ) -> Result<Self, String> {
        if taps == 0 || taps > MAX_TAPS {
            return Err(format!("{taps} taps"));
        }
        if latency > MAX_LATENCY {
            return Err(format!("{latency} samples of latency"));
        }
        let mut hash = Sha256::new();
        hash.update(layout.as_str());
        hash.update((latency as u64).to_le_bytes());
        hash.update((taps as u64).to_le_bytes());
        let mut pairs = Vec::new();
        for (input, output, taps) in raw {
            if taps.iter().any(|t| !t.is_finite()) {
                return Err(format!("filter {input},{output} is not finite"));
            }
            let sum: f64 = taps.iter().map(|t| f64::from(t.abs())).sum();
            if sum == 0.0 {
                continue;
            }
            hash.update([input as u8, output as u8]);
            for t in &taps {
                hash.update(t.to_le_bytes());
            }
            pairs.push(Pair {
                input,
                output,
                gain: sum as f32,
                taps: taps.iter().map(|t| (f64::from(*t) / sum) as f32).collect(),
            });
        }
        if pairs.is_empty() {
            return Err("every filter is silent".into());
        }
        let digest = hash
            .finalize()
            .iter()
            .take(16)
            .fold(String::with_capacity(32), |mut s, b| {
                let _ = write!(s, "{b:02x}");
                s
            });
        Ok(RoomMatrix {
            layout,
            taps,
            latency,
            pairs,
            digest,
        })
    }

    pub fn from_wire(wire: &RoomWire) -> Result<Self, String> {
        let raw = BASE64
            .decode(&wire.filters)
            .map_err(|e| format!("filters: {e}"))?;
        Self::from_parts(
            wire.layout,
            wire.taps,
            wire.latency_samples,
            &wire.pairs,
            &raw,
        )
    }

    pub fn layout(&self) -> Layout {
        self.layout
    }

    /// Hex content hash; identifies these filters in plans and cache names.
    pub fn digest(&self) -> &str {
        &self.digest
    }

    /// The impulse responses as a 48 kHz float WAV, one channel per pair.
    pub fn impulse_wav(&self) -> Vec<u8> {
        let length = self.taps.max(MIN_IMPULSE);
        let mut samples = Vec::with_capacity(length * self.pairs.len());
        for t in 0..length {
            let at = |p: &Pair| p.taps.get(t).copied().unwrap_or(0.0);
            samples.extend(self.pairs.iter().map(at));
        }
        float_wav(self.pairs.len(), &samples)
    }
}

/// What one ffmpeg's `afir` multiplies the sound by. Comes from a
/// [`FirProbe`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FirGain(f32);

impl FirGain {
    /// `None` for a gain no correction can be built on.
    pub fn new(gain: f32) -> Option<FirGain> {
        (1.0 / 16.0..=16.0).contains(&gain).then_some(FirGain(gain))
    }
}

/// Measures the `afir` of one ffmpeg binary, once per process, when a corrected
/// sound is first asked for.
#[derive(Debug)]
pub struct FirProbe {
    ffmpeg_bin: String,
    /// `None` inside: ffmpeg ran, and its `afir` cannot be used.
    found: tokio::sync::OnceCell<Option<FirGain>>,
}

impl FirProbe {
    pub fn new(ffmpeg_bin: impl Into<String>) -> FirProbe {
        FirProbe {
            ffmpeg_bin: ffmpeg_bin.into(),
            found: tokio::sync::OnceCell::new(),
        }
    }

    /// A probe that has already answered, for tests without an ffmpeg.
    pub fn known(gain: FirGain) -> FirProbe {
        FirProbe {
            ffmpeg_bin: String::new(),
            found: tokio::sync::OnceCell::new_with(Some(Some(gain))),
        }
    }

    /// The gain, or `None` when correction is unavailable: play the original.
    /// A verdict is kept; an ffmpeg that could not be run is tried again.
    pub async fn gain(&self) -> Option<FirGain> {
        let found = self.found.get_or_try_init(|| async {
            let gain = measure_fir_gain(&self.ffmpeg_bin).await?;
            match &gain {
                Ok(gain) => tracing::info!(gain = gain.0, "measured ffmpeg's afir"),
                Err(e) => tracing::error!(
                    error = %e,
                    "room correction unavailable: this ffmpeg's afir is unusable"
                ),
            }
            Ok::<_, String>(gain.ok())
        });
        match found.await {
            Ok(gain) => *gain,
            Err(e) => {
                tracing::warn!(error = %e, "room correction unavailable: afir was not measured");
                None
            }
        }
    }
}

const PROBE_TIMEOUT: Duration = Duration::from_secs(3);
/// More than one `afir` block (8192 samples).
const PROBE_SAMPLES: usize = 12_288;
/// Allowed relative error, of the gain and of the shape. ffmpeg's is under 1e-6.
const PROBE_TOLERANCE: f64 = 1e-3;

/// One known signal and what `afir` should make of it. Interleaved as sent to
/// ffmpeg: the sound's channels, then the impulse response of each.
struct ProbeCase {
    channels: usize,
    taps: usize,
    input: Vec<f32>,
    /// Interleaved, at a gain of 1.
    want: Vec<f64>,
}

impl ProbeCase {
    fn new(channels: usize, taps: usize, response: impl Fn(usize, usize) -> f64) -> ProbeCase {
        const CLICKS: [(usize, f64); 3] = [(100, 0.5), (4000, -0.25), (9000, 0.125)];
        let mut input = vec![0.0; PROBE_SAMPLES * channels * 2];
        let mut want = vec![0.0; PROBE_SAMPLES * channels];
        for c in 0..channels {
            let raw: Vec<f64> = (0..taps).map(|t| response(c, t)).collect();
            let sum: f64 = raw.iter().map(|x| x.abs()).sum();
            for (t, x) in raw.iter().enumerate() {
                input[t * channels * 2 + channels + c] = (x / sum) as f32;
            }
            for (at, level) in CLICKS {
                let level = level / (c + 1) as f64;
                input[at * channels * 2 + c] = level as f32;
                for (t, x) in raw.iter().enumerate().take(PROBE_SAMPLES - at) {
                    want[(at + t) * channels + c] += level * x / sum;
                }
            }
        }
        ProbeCase {
            channels,
            taps,
            input,
            want,
        }
    }

    /// The gain of every channel, or why the output is not the input filtered.
    fn gains(&self, got: &[f32]) -> Result<Vec<f64>, String> {
        if got.len() != self.want.len() {
            return Err(format!("{} samples for {}", got.len(), self.want.len()));
        }
        (0..self.channels)
            .map(|c| {
                let pairs = || {
                    let got = got.iter().skip(c).step_by(self.channels);
                    let want = self.want.iter().skip(c).step_by(self.channels);
                    got.map(|g| f64::from(*g)).zip(want.copied())
                };
                let power: f64 = pairs().map(|(_, w)| w * w).sum();
                let gain = pairs().map(|(g, w)| g * w).sum::<f64>() / power;
                let error: f64 = pairs().map(|(g, w)| (g - gain * w).powi(2)).sum();
                let error = (error / power).sqrt() / gain.abs();
                // Written so that NaN fails.
                if error < PROBE_TOLERANCE {
                    Ok(gain)
                } else {
                    Err(format!("channel {c} is not the filtered input ({error})"))
                }
            })
            .collect()
    }
}

/// Two channel counts, lengths and shapes: a gain that depends on any of them
/// cannot be divided out.
fn probe_cases() -> [ProbeCase; 2] {
    let decay = |c: usize, t: usize| {
        let sign = if (t * (c + 3)) % 7 < 3 { -1.0 } else { 1.0 };
        sign * (-(t as f64) / (40.0 + 30.0 * c as f64)).exp()
    };
    let hum = |c: usize, t: usize| (t as f64 * 0.01 * (c + 1) as f64).cos() * 0.9 + 0.1;
    [ProbeCase::new(2, 512, decay), ProbeCase::new(3, 3000, hum)]
}

fn agreed_gain(gains: &[f64]) -> Result<FirGain, String> {
    let first = *gains.first().ok_or("no gain")?;
    if gains
        .iter()
        .any(|g| (g / first - 1.0).abs() > PROBE_TOLERANCE)
    {
        return Err(format!("the gain is not constant: {gains:?}"));
    }
    FirGain::new(first as f32).ok_or_else(|| format!("a gain of {first}"))
}

/// Outer `Err`: ffmpeg did not run. Inner `Err`: it did, and is unusable.
async fn measure_fir_gain(ffmpeg_bin: &str) -> Result<Result<FirGain, String>, String> {
    let [a, b] = tokio::task::spawn_blocking(probe_cases)
        .await
        .map_err(|e| e.to_string())?;
    let (got_a, got_b) = tokio::try_join!(run_probe(ffmpeg_bin, &a), run_probe(ffmpeg_bin, &b))?;
    let judge = || {
        let mut gains = a.gains(&got_a?)?;
        gains.extend(b.gains(&got_b?)?);
        agreed_gain(&gains)
    };
    Ok(judge())
}

/// Raw samples in on stdin, raw samples out: no file is opened.
pub(crate) fn probe_args(channels: usize, taps: usize) -> Vec<String> {
    let n = channels;
    let pick = |from: usize| -> String { (0..n).map(|c| format!("|c{c}=c{}", from + c)).collect() };
    let graph = format!(
        "[0:a:0]asplit=2[a][b];[a]pan={n}C{}[sound];\
         [b]pan={n}C{},atrim=end_sample={taps}[impulses];[sound][impulses]afir",
        pick(0),
        pick(n),
    );
    let (rate, inputs) = (SAMPLE_RATE.to_string(), (n * 2).to_string());
    ["-hide_banner", "-v", "error", "-f", "f32le", "-ar", &rate]
        .into_iter()
        .chain(["-ac", &inputs, "-i", "pipe:0", "-filter_complex", &graph])
        .chain(["-c:a", "pcm_f32le", "-f", "f32le", "pipe:1"])
        .map(String::from)
        .collect()
}

async fn run_probe(ffmpeg_bin: &str, case: &ProbeCase) -> Result<Result<Vec<f32>, String>, String> {
    let args = probe_args(case.channels, case.taps);
    let mut child = launch::command(Tool::Ffmpeg, ffmpeg_bin, &args)
        .map_err(|e| format!("{ffmpeg_bin}: {e}"))?
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| format!("{ffmpeg_bin}: {e}"))?;
    let mut stdin = child.stdin.take().ok_or("no stdin")?;
    let input: Vec<u8> = case.input.iter().flat_map(|s| s.to_le_bytes()).collect();
    let feed = async move {
        // An ffmpeg that stops reading says why by itself.
        let _ = stdin.write_all(&input).await;
    };
    let both = async { tokio::join!(feed, child.wait_with_output()).1 };
    let out = tokio::time::timeout(PROBE_TIMEOUT, both)
        .await
        .map_err(|_| "timed out".to_string())?
        .map_err(|e| e.to_string())?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Ok(Err(format!("ffmpeg {}: {}", out.status, stderr.trim())));
    }
    Ok(Ok(out
        .stdout
        .chunks_exact(4)
        .map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]]))
        .collect()))
}

/// A profile's filters with the measured gain of the ffmpeg that will play
/// them. Equality is that of the filters.
#[derive(Clone, Debug)]
pub struct PlayableRoom {
    matrix: RoomMatrix,
    fir_gain: FirGain,
}

impl PartialEq for PlayableRoom {
    fn eq(&self, other: &Self) -> bool {
        self.matrix == other.matrix
    }
}

impl Eq for PlayableRoom {}

impl std::ops::Deref for PlayableRoom {
    type Target = RoomMatrix;

    fn deref(&self) -> &RoomMatrix {
        &self.matrix
    }
}

impl PlayableRoom {
    pub fn new(matrix: RoomMatrix, fir_gain: FirGain) -> PlayableRoom {
        PlayableRoom { matrix, fir_gain }
    }

    /// Filter graph from `source` (a stream of `source_channels` channels) and
    /// `impulses` (the [`impulse_wav`](Self::impulse_wav) stream) to `out`,
    /// both labels without brackets. The filters' delay is cut off the front,
    /// so sound and picture keep their offset. `first_pts=0` fills the time
    /// before a track that starts late with silence, as every plain AAC
    /// re-encode does: hls.js dies when audio first turns up in a later segment.
    ///
    /// `tag` keeps the inner labels of several graphs in one command apart.
    pub fn graph(
        &self,
        source: &str,
        source_channels: i64,
        impulses: &str,
        out: &str,
        tag: usize,
    ) -> String {
        let RoomMatrix {
            layout,
            pairs,
            latency,
            ..
        } = &self.matrix;
        let names = layout.channel_names();
        let used: Vec<(usize, &Pair, &str)> = pairs
            .iter()
            .enumerate()
            .filter_map(|(k, p)| {
                source_mix(*layout, names[p.input], source_channels).map(|mix| (k, p, mix))
            })
            .collect();
        let delay = latency + LIMITER_DELAY;

        let mut g = String::new();
        let mut impulse_label = impulses.to_string();
        if used.len() < pairs.len() {
            // This source leaves some inputs silent: don't convolve them.
            impulse_label = format!("room{tag}i");
            let _ = write!(g, "[{impulses}]pan={}C", used.len());
            for (c, (k, _, _)) in used.iter().enumerate() {
                let _ = write!(g, "|c{c}=c{k}");
            }
            let _ = write!(g, "[{impulse_label}];");
        }
        // The pad gives the end of the track what the cut takes from the front.
        let _ = write!(
            g,
            "[{source}]aresample={SAMPLE_RATE}:first_pts=0,apad=pad_len={delay},pan={}C",
            used.len()
        );
        for (c, (_, _, mix)) in used.iter().enumerate() {
            let _ = write!(g, "|c{c}={mix}");
        }
        let _ = write!(g, "[room{tag}a];[room{tag}a][{impulse_label}]afir");

        let sum = |output: usize| -> String {
            let parts: Vec<String> = used
                .iter()
                .enumerate()
                .filter(|(_, (_, p, _))| p.output == output)
                .map(|(c, (_, p, _))| format!("{:.9}*c{c}", p.gain / self.fir_gain.0))
                .collect();
            if parts.is_empty() {
                "0*c0".into()
            } else {
                parts.join("+")
            }
        };
        let limiter = format!(
            "alimiter=limit={LIMITER_CEILING}:attack={LIMITER_ATTACK_MS}:release=50:level=0"
        );
        // Left and right share a limiter, so limiting does not move the image.
        let groups: &[&[usize]] = match layout {
            Layout::Stereo => &[&[0, 1]],
            Layout::Surround51 => &[&[0, 1], &[2], &[3], &[4, 5]],
            Layout::Surround71 => &[&[0, 1], &[2], &[3], &[4, 5], &[6, 7]],
        };
        let speakers = |group: &[usize]| match group {
            [l, r] => format!("pan=stereo|FL={}|FR={},{limiter}", sum(*l), sum(*r)),
            [c, ..] => format!("pan=mono|FC={},{limiter}", sum(*c)),
            [] => String::new(),
        };
        if let [all] = groups {
            let _ = write!(g, ",{}", speakers(all));
        } else {
            let _ = write!(g, ",asplit={}", groups.len());
            for n in 0..groups.len() {
                let _ = write!(g, "[room{tag}s{n}]");
            }
            for (n, group) in groups.iter().enumerate() {
                let _ = write!(g, ";[room{tag}s{n}]{}[room{tag}l{n}]", speakers(group));
            }
            g.push(';');
            for n in 0..groups.len() {
                let _ = write!(g, "[room{tag}l{n}]");
            }
            let _ = write!(
                g,
                "join=inputs={}:channel_layout={layout}:map=",
                groups.len()
            );
            for (n, group) in groups.iter().enumerate() {
                for (c, &output) in group.iter().enumerate() {
                    // ffmpeg's `5.1`, the layout AAC encodes, calls the
                    // surrounds BL and BR.
                    let speaker = match (layout, names[output]) {
                        (Layout::Surround51, "SL") => "BL",
                        (Layout::Surround51, "SR") => "BR",
                        (_, name) => name,
                    };
                    let bar = if output == 0 { "" } else { "|" };
                    let _ = write!(g, "{bar}{n}.{c}-{speaker}");
                }
            }
        }
        let _ = write!(
            g,
            ",atrim=start_sample={delay},asetpts=PTS-{delay}/SR/TB[{out}]"
        );
        g
    }
}

/// What a source with `channels` channels feeds into profile input `name`, as
/// a `pan` expression, or `None` when it has nothing for that input. `pan`
/// ignores named channels the source lacks, so `SL+BL` finds the surrounds of
/// both `5.1` and `5.1(side)`. Fold-down gains are those of ffmpeg's `-ac 2`,
/// so the corrected sound has the balance of the original.
fn source_mix(layout: Layout, name: &str, channels: i64) -> Option<&'static str> {
    if layout == Layout::Stereo {
        return Some(match (name, channels) {
            (_, 1) => "0.707107*FC",
            (_, 2) if name == "FL" => "FL",
            (_, 2) => "FR",
            ("FL", _) => "FL+0.707107*FC+0.707107*SL+0.707107*BL+0.5*BC+FLC",
            _ => "FR+0.707107*FC+0.707107*SR+0.707107*BR+0.5*BC+FRC",
        });
    }
    let surrounds = channels > 3;
    match name {
        "FL" if channels > 1 => Some("FL+FLC"),
        "FR" if channels > 1 => Some("FR+FRC"),
        "FC" if channels != 2 => Some("FC"),
        "LFE" if channels > 2 => Some("LFE"),
        _ if !surrounds => None,
        // Both pairs into one: sides at full level, backs 3 dB down.
        "SL" if layout == Layout::Surround51 && channels > 7 => Some("SL+0.707107*BL"),
        "SR" if layout == Layout::Surround51 && channels > 7 => Some("SR+0.707107*BR"),
        "SL" if layout == Layout::Surround51 => Some("SL+BL+0.707107*BC"),
        "SR" if layout == Layout::Surround51 => Some("SR+BR+0.707107*BC"),
        // A 5.1 film's one surround pair belongs in the side speakers of a 7.1
        // room, whatever its codec calls it.
        "SL" if channels < 8 => Some("SL+BL"),
        "SR" if channels < 8 => Some("SR+BR"),
        "SL" => Some("SL"),
        "SR" => Some("SR"),
        "BL" if channels > 7 => Some("BL"),
        "BR" if channels > 7 => Some("BR"),
        "BL" if channels == 7 => Some("0.707107*BC"),
        "BR" if channels == 7 => Some("0.707107*BC"),
        _ => None,
    }
}

/// A 48 kHz float WAV from interleaved samples.
pub fn float_wav(channels: usize, samples: &[f32]) -> Vec<u8> {
    let data = samples.len() * 4;
    let mut w = Vec::with_capacity(58 + data);
    let frame = (channels * 4) as u16;
    w.extend(b"RIFF");
    w.extend((50 + data as u32).to_le_bytes());
    w.extend(b"WAVEfmt ");
    w.extend(18u32.to_le_bytes());
    w.extend(3u16.to_le_bytes());
    w.extend((channels as u16).to_le_bytes());
    w.extend(SAMPLE_RATE.to_le_bytes());
    w.extend((SAMPLE_RATE * u32::from(frame)).to_le_bytes());
    w.extend(frame.to_le_bytes());
    w.extend(32u16.to_le_bytes());
    w.extend(0u16.to_le_bytes());
    w.extend(b"fact");
    w.extend(4u32.to_le_bytes());
    w.extend(((samples.len() / channels) as u32).to_le_bytes());
    w.extend(b"data");
    w.extend((data as u32).to_le_bytes());
    for s in samples {
        w.extend(s.to_le_bytes());
    }
    w
}

/// AAC bitrate for a corrected track in this layout (kbps).
pub fn aac_kbps(layout: Layout) -> u32 {
    match layout {
        Layout::Stereo => 256,
        Layout::Surround51 => 512,
        Layout::Surround71 => 640,
    }
}

/// Can this track be corrected at all? Needs a known, mappable channel count.
pub fn track_fits(track: &AudioTrack) -> bool {
    track.channels.is_some_and(|c| (1..=8).contains(&c))
}

/// Can this client play every speaker of the profile? A profile's speakers
/// are designed together, so one with more channels than the client accepts
/// does not fit: dropping or folding its outputs would undo the design.
/// Browsers take two (surround AAC freezes Chrome and Firefox) unless they
/// probed more; AVPlayer takes all.
pub fn client_fits(layout: Layout, caps: &ClientCaps) -> bool {
    caps.native_hls || layout.channels() as i64 <= caps.aac_max_channels.max(2)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn delta(layout: Layout, fir_gain: f32) -> PlayableRoom {
        let mut m = FilterMatrix::identity(layout.channels(), 4);
        m.latency_samples = 1;
        let matrix = RoomMatrix::new(layout, &m).unwrap();
        PlayableRoom::new(matrix, FirGain::new(fir_gain).unwrap())
    }

    fn wire(m: &FilterMatrix, layout: Layout) -> RoomWire {
        let n = layout.channels();
        RoomWire {
            layout,
            taps: m.taps,
            latency_samples: m.latency_samples,
            pairs: (0..n).flat_map(|i| (0..n).map(move |o| [i, o])).collect(),
            filters: BASE64.encode(
                m.data
                    .iter()
                    .flat_map(|f| f.to_le_bytes())
                    .collect::<Vec<u8>>(),
            ),
        }
    }

    #[test]
    fn stereo_graph_snapshot() {
        assert_eq!(
            delta(Layout::Stereo, 1.0).graph("0:a:1", 6, "1:a:0", "out", 0),
            "[0:a:1]aresample=48000:first_pts=0,apad=pad_len=240,pan=2C\
             |c0=FL+0.707107*FC+0.707107*SL+0.707107*BL+0.5*BC+FLC\
             |c1=FR+0.707107*FC+0.707107*SR+0.707107*BR+0.5*BC+FRC[room0a];\
             [room0a][1:a:0]afir,pan=stereo|FL=1.000000000*c0|FR=1.000000000*c1,\
             alimiter=limit=0.891:attack=5:release=50:level=0,\
             atrim=start_sample=240,asetpts=PTS-240/SR/TB[out]"
        );
    }

    #[test]
    fn a_stereo_track_in_a_surround_room_skips_the_silent_inputs() {
        let g = delta(Layout::Surround51, 2.0).graph("0:a:0", 2, "1:a:0", "o", 3);
        assert!(g.starts_with("[1:a:0]pan=2C|c0=c0|c1=c1[room3i];"), "{g}");
        assert_eq!(
            g.split_once("afir,").unwrap().1,
            "asplit=4[room3s0][room3s1][room3s2][room3s3];\
             [room3s0]pan=stereo|FL=0.500000000*c0|FR=0.500000000*c1,\
             alimiter=limit=0.891:attack=5:release=50:level=0[room3l0];\
             [room3s1]pan=mono|FC=0*c0,\
             alimiter=limit=0.891:attack=5:release=50:level=0[room3l1];\
             [room3s2]pan=mono|FC=0*c0,\
             alimiter=limit=0.891:attack=5:release=50:level=0[room3l2];\
             [room3s3]pan=stereo|FL=0*c0|FR=0*c0,\
             alimiter=limit=0.891:attack=5:release=50:level=0[room3l3];\
             [room3l0][room3l1][room3l2][room3l3]join=inputs=4:channel_layout=5.1:\
             map=0.0-FL|0.1-FR|1.0-FC|2.0-LFE|3.0-BL|3.1-BR,\
             atrim=start_sample=240,asetpts=PTS-240/SR/TB[o]",
            "and a gain of 2 is divided out"
        );
    }

    #[test]
    fn the_wire_form_carries_the_same_filters_and_rejects_bad_ones() {
        let m = FilterMatrix::identity(2, 8);
        let w = wire(&m, Layout::Stereo);
        assert_eq!(
            RoomMatrix::from_wire(&w).unwrap(),
            RoomMatrix::new(Layout::Stereo, &m).unwrap()
        );
        let mut louder = m.clone();
        louder.data[0] = 0.5;
        assert_ne!(
            RoomMatrix::new(Layout::Stereo, &louder).unwrap(),
            RoomMatrix::new(Layout::Stereo, &m).unwrap()
        );

        let bad = |f: fn(&mut RoomWire)| {
            let mut b = w.clone();
            f(&mut b);
            RoomMatrix::from_wire(&b).is_err()
        };
        assert!(bad(|b| b.pairs[0] = [9, 0]), "channel out of range");
        assert!(bad(|b| b.pairs[0] = [0, 1]), "the same pair twice");
        assert!(bad(|b| b.taps = usize::MAX), "absurd length");
        assert!(bad(|b| b.latency_samples = usize::MAX), "absurd delay");
        assert!(bad(|b| b.filters.clear()), "no data");
        let mut nan = m.clone();
        nan.data[0] = f32::NAN;
        assert!(RoomMatrix::from_wire(&wire(&nan, Layout::Stereo)).is_err());
        let mut silent = m;
        silent.data.fill(0.0);
        assert!(RoomMatrix::new(Layout::Stereo, &silent).is_err());
    }

    #[test]
    fn surround_rooms_need_a_client_that_takes_every_speaker() {
        let caps = |native_hls, aac_max_channels| ClientCaps {
            native_hls,
            aac_max_channels,
            ..ClientCaps::default()
        };
        assert!(client_fits(Layout::Stereo, &caps(false, 2)));
        assert!(!client_fits(Layout::Surround51, &caps(false, 2)));
        assert!(client_fits(Layout::Surround51, &caps(false, 6)));
        assert!(client_fits(Layout::Surround71, &caps(true, 2)));
    }

    /// `case` played by an `afir` with this gain per channel.
    fn played(case: &ProbeCase, gain: impl Fn(usize) -> f64) -> Vec<f32> {
        let sample = |(n, w): (usize, &f64)| (gain(n % case.channels) * w) as f32;
        case.want.iter().enumerate().map(sample).collect()
    }

    fn verdict(play: impl Fn(&ProbeCase) -> Vec<f32>) -> Result<FirGain, String> {
        let mut gains = Vec::new();
        for case in probe_cases() {
            gains.extend(case.gains(&play(&case))?);
        }
        agreed_gain(&gains)
    }

    #[test]
    fn a_constant_gain_is_found_and_anything_else_refused() {
        for gain in [1.0, 2.0, 0.5] {
            let found = verdict(|case| played(case, |_| gain)).unwrap();
            assert!((f64::from(found.0) - gain).abs() < 1e-5, "{found:?}");
        }
        type Play = fn(&ProbeCase) -> Vec<f32>;
        let nonsense: [(&str, Play); 9] = [
            ("one channel louder", |c| {
                played(c, |c| if c == 1 { 2.0 } else { 1.0 })
            }),
            ("another shape louder", |c| {
                played(c, |_| if c.taps == 512 { 2.0 } else { 1.0 })
            }),
            ("silence", |c| vec![0.0; c.want.len()]),
            ("upside down", |c| played(c, |_| -1.0)),
            ("far too quiet", |c| played(c, |_| 1e-4)),
            ("not finite", |c| vec![f32::NAN; c.want.len()]),
            ("too short", |c| played(c, |_| 1.0)[..100].to_vec()),
            ("late", |c| {
                let mut x = played(c, |_| 1.0);
                x.rotate_right(c.channels);
                x
            }),
            ("noisy", |c| {
                let mut x = played(c, |_| 1.0);
                x.iter_mut().step_by(5).for_each(|s| *s += 0.001);
                x
            }),
        ];
        for (what, play) in nonsense {
            assert!(verdict(play).is_err(), "{what}");
        }
    }

    #[tokio::test]
    async fn an_ffmpeg_that_cannot_be_measured_means_no_correction() {
        assert_eq!(FirProbe::new("/nonexistent/ffmpeg").gain().await, None);
        // Runs, reads nothing, answers nothing.
        assert_eq!(FirProbe::new("true").gain().await, None);
        let two = FirGain::new(2.0).unwrap();
        assert_eq!(FirProbe::known(two).gain().await, Some(two));
    }

    #[test]
    fn short_responses_are_padded_for_ffmpeg_5_1() {
        let wav = delta(Layout::Stereo, 1.0).impulse_wav();
        assert_eq!(wav.len(), 58 + 2 * MIN_IMPULSE * 4);
    }
}
