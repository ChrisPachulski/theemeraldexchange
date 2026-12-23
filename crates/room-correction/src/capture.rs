//! From one recording to one impulse response per speaker.

use serde::{Deserialize, Serialize};

use crate::{
    Layout, SAMPLE_RATE,
    design::{plays_from, third_octave},
    dsp::{Complex64, Transform, db, median, quantile, sample_at, step},
    signal::{SWEEP_HIGH_HZ, SWEEP_LOW_HZ, SWEEP_SAMPLES, Slot, schedule, sweep},
};

const RATE: usize = SAMPLE_RATE as usize;
/// Below this a peak is silence, whatever it holds.
const SILENCE: f32 = 1e-3;
/// A speaker below this signal-to-noise ratio was not heard well enough to correct.
const LOWEST_SNR_DB: f64 = 12.0;

/// A layout whose speakers all stop above this has no deep bass to even out. A single spot can
/// make a speaker look up to about a third of an octave off either way.
const NO_DEEP_BASS_HZ: f64 = 50.0;
/// The sweep starts at 15 Hz, and nothing below this is heard as bass.
const LOWEST_HZ: f64 = 20.0;
/// What a band needs over the noise before it counts as played.
const PLAYED_OVER_NOISE: f64 = 4.0;

const BLOCK: usize = 480;
/// How far a sweep may arrive from its expected block, for distance and clock drift.
const BLOCK_SLACK: usize = 3;
const FOUND_DB: f64 = 13.0;

const RESPONSE_SAMPLES: usize = RATE * 9 / 10;
/// Silence kept before the first arrival of any speaker.
pub(crate) const LEAD_SAMPLES: usize = RATE / 50;
const SEGMENT_BEFORE: usize = RATE / 4;
const SEGMENT_AFTER: usize = RATE * 7 / 10;
const SEGMENT_FFT: usize = 1 << 18;

/// Why a recording was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Problem {
    Clipped,
    TooQuiet,
    TooShort,
    NoTestSound,
    MissingSpeaker,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SpeakerLevel {
    pub channel: String,
    /// Bass signal-to-noise ratio.
    pub snr_db: f64,
    /// Lowest frequency the speaker plays, judged from this spot alone. None if noise may hide
    /// it, or if the recording was refused.
    pub low_hz: Option<f64>,
}

/// Impulse responses of every speaker at one spot, on one clock.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Responses {
    /// `[channel][sample]` at 48 kHz.
    pub impulses: Vec<Vec<f32>>,
}

/// What one recording holds. `responses` is there exactly when `accepted` is true.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Capture {
    pub accepted: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub problem: Option<Problem>,
    pub speakers: Vec<SpeakerLevel>,
    /// True when no speaker reaches deep bass, so that correction will hardly change the sound.
    /// Never set on a doubt, nor for a refused recording.
    pub little_to_gain: bool,
    #[serde(skip)]
    pub responses: Option<Responses>,
}

impl Capture {
    fn refused(problem: Problem, speakers: Vec<SpeakerLevel>) -> Self {
        Capture {
            accepted: false,
            problem: Some(problem),
            speakers,
            little_to_gain: false,
            responses: None,
        }
    }
}

/// Finds the sweeps in a 48 kHz mono recording that may start anywhere in the programme.
pub fn analyze_capture(layout: Layout, recording: &[f32]) -> Capture {
    let (slots, period) = schedule(layout);
    if recording.len() < period {
        return Capture::refused(Problem::TooShort, Vec::new());
    }
    let peak = recording.iter().fold(0.0_f32, |peak, x| peak.max(x.abs()));
    if !peak.is_finite() || peak < SILENCE {
        return Capture::refused(Problem::TooQuiet, Vec::new());
    }
    if is_clipped(recording, peak) {
        return Capture::refused(Problem::Clipped, Vec::new());
    }

    let sweep = sweep();
    let pulses = compress(recording, &sweep);
    let Some(start) = find_start(&pulses, &slots, period) else {
        return Capture::refused(Problem::NoTestSound, Vec::new());
    };
    let heard = occurrences(&slots, period, start, recording.len());
    if (0..layout.channels()).any(|channel| !heard.iter().any(|slot| slot.0 == channel)) {
        return Capture::refused(Problem::TooShort, Vec::new());
    }
    let pace = clock_ratio(&pulses, &heard, start);

    let extractor = Extractor::new(&sweep);
    let mut lags: Vec<Vec<f64>> = vec![Vec::new(); layout.channels()];
    let mut counts = vec![0.0; layout.channels()];
    for &(channel, at) in &heard {
        let lag = extractor.deconvolve(recording, start as f64 + at as f64 * pace, pace);
        counts[channel] += 1.0;
        if lags[channel].is_empty() {
            lags[channel] = lag;
        } else {
            for (sum, x) in lags[channel].iter_mut().zip(lag) {
                *sum += x;
            }
        }
    }
    for (lag, count) in lags.iter_mut().zip(&counts) {
        lag.iter_mut().for_each(|x| *x /= count);
    }

    let snr: Vec<f64> = lags.iter().map(|lag| extractor.snr_db(lag)).collect();
    let mut speakers: Vec<SpeakerLevel> = layout
        .channel_names()
        .iter()
        .zip(&snr)
        .map(|(name, snr)| SpeakerLevel {
            channel: (*name).to_owned(),
            snr_db: (snr * 10.0).round() / 10.0,
            low_hz: None,
        })
        .collect();
    let faint = snr.iter().filter(|snr| **snr < LOWEST_SNR_DB).count();
    if faint > 0 {
        let problem = if 2 * faint > snr.len() {
            Problem::TooQuiet
        } else {
            Problem::MissingSpeaker
        };
        return Capture::refused(problem, speakers);
    }

    let onset = lags
        .iter()
        .enumerate()
        .filter(|(channel, _)| Some(*channel) != layout.lfe())
        .map(|(_, lag)| onset(lag))
        .min()
        .unwrap_or(0);
    let impulses: Vec<Vec<f32>> = lags.iter().map(|lag| cut(lag, onset)).collect();
    for (channel, speaker) in speakers.iter_mut().enumerate() {
        let is_lfe = Some(channel) == layout.lfe();
        speaker.low_hz = low_hz(&impulses[channel], &lags[channel], is_lfe);
    }
    Capture {
        accepted: true,
        problem: None,
        little_to_gain: speakers
            .iter()
            .all(|speaker| speaker.low_hz.is_some_and(|hz| hz >= NO_DEEP_BASS_HZ)),
        speakers,
        responses: Some(Responses { impulses }),
    }
}

/// True when the tops of many waves are flat. One loud wave that happens to be normalised to
/// full scale stays below the limit.
fn is_clipped(recording: &[f32], peak: f32) -> bool {
    if peak < 0.5 {
        return false;
    }
    let mut flat = 0;
    let mut run = 0;
    for x in recording.iter().map(|x| x.abs()).chain([0.0]) {
        if x >= peak * 0.9999 {
            run += 1;
        } else {
            if run >= 3 {
                flat += run;
            }
            run = 0;
        }
    }
    flat > 100
}

/// Correlates with the sweep, so that each sweep becomes a pulse where it starts.
fn compress(recording: &[f32], sweep: &[f32]) -> Vec<f64> {
    let transform = Transform::new((recording.len() + sweep.len()).next_power_of_two());
    let reference = transform.spectrum(sweep);
    let mut spectrum = transform.spectrum(recording);
    let bin_hz = RATE as f64 / transform.size() as f64;
    for (bin, value) in spectrum
        .iter_mut()
        .enumerate()
        .take(transform.size() / 2 + 1)
    {
        *value *= reference[bin].conj() * step(bin as f64 * bin_hz, 20.0, 40.0);
    }
    let mut pulses = transform.signal(&spectrum);
    pulses.truncate(recording.len());
    pulses
}

/// Where in the recording the programme's period starts, possibly before the recording itself.
fn find_start(pulses: &[f64], slots: &[Slot], period: usize) -> Option<i64> {
    let energy: Vec<f64> = pulses
        .chunks(BLOCK)
        .map(|block| block.iter().map(|x| x * x).sum())
        .collect();
    let floor = median(&energy).max(1e-30);
    let near: Vec<f64> = (0..energy.len())
        .map(|b| {
            let window = b.saturating_sub(BLOCK_SLACK)..(b + BLOCK_SLACK + 1).min(energy.len());
            db(energy[window].iter().copied().fold(0.0, f64::max) / floor)
        })
        .collect();

    let level = |start: i64, slot: &Slot| {
        let mut best: Option<f64> = None;
        let mut at = start + slot.start as i64 / BLOCK as i64;
        while at < near.len() as i64 {
            if let Some(x) = usize::try_from(at).ok().and_then(|at| near.get(at)) {
                best = Some(best.map_or(*x, |y| y.max(*x)));
            }
            at += (period / BLOCK) as i64;
        }
        best.unwrap_or(0.0)
    };
    let blocks = (period / BLOCK) as i64;
    let (score, start) = (-blocks..0)
        .map(|start| {
            let score: f64 = slots.iter().map(|slot| level(start, slot)).sum();
            (score, start)
        })
        .max_by(|a, b| a.0.total_cmp(&b.0))?;
    let found = slots
        .iter()
        .filter(|slot| level(start, slot) > FOUND_DB)
        .count();
    if 2 * found < slots.len() || score < FOUND_DB * slots.len() as f64 / 2.0 {
        return None;
    }

    // Settle on the block where the pulses begin rather than anywhere within the slack.
    let exact = |start: i64| -> f64 {
        slots
            .iter()
            .flat_map(|slot| {
                let at = start + slot.start as i64 / BLOCK as i64;
                [at, at + blocks]
            })
            .filter_map(|at| energy.get(usize::try_from(at).ok()?))
            .map(|energy| db(energy / floor).max(0.0))
            .sum()
    };
    let slack = BLOCK_SLACK as i64;
    let start = (start - slack..=start + slack).max_by(|a, b| exact(*a).total_cmp(&exact(*b)))?;
    Some(start * BLOCK as i64)
}

/// Every sweep the recording holds whole, as `(channel, samples after the start)`.
fn occurrences(slots: &[Slot], period: usize, start: i64, len: usize) -> Vec<(usize, usize)> {
    let tail = SWEEP_SAMPLES + SEGMENT_AFTER / 4;
    (0..)
        .map(|lap| lap * period)
        .take_while(|lap| start + (*lap as i64) < len as i64)
        .flat_map(|lap| {
            slots
                .iter()
                .map(move |slot| (slot.channel, lap + slot.start))
        })
        .filter(|(_, at)| {
            let from = start + *at as i64;
            from >= 0 && from + tail as i64 <= len as i64
        })
        .collect()
}

/// Phone samples per TV sample, from the spacing of sweeps the same speaker played twice.
fn clock_ratio(pulses: &[f64], heard: &[(usize, usize)], start: i64) -> f64 {
    const WINDOW: usize = 1 << 14;
    let transform = Transform::new(WINDOW);
    let window = |at: usize| {
        let from = start + at as i64 - (WINDOW / 4) as i64;
        let samples: Vec<f64> = (0..WINDOW as i64 / 2)
            .map(|n| {
                usize::try_from(from + n)
                    .ok()
                    .and_then(|n| pulses.get(n).copied())
                    .unwrap_or(0.0)
            })
            .collect();
        transform.spectrum(&samples)
    };
    let mut weighted = 0.0;
    let mut weights = 0.0;
    for (i, first) in heard.iter().enumerate() {
        for second in heard[i + 1..].iter().filter(|second| second.0 == first.0) {
            let (a, b) = (window(first.1), window(second.1));
            let cross: Vec<Complex64> = a.iter().zip(&b).map(|(a, b)| a.conj() * b).collect();
            let correlation = transform.signal(&cross);
            let at = |lag: i64| correlation[lag.rem_euclid(WINDOW as i64) as usize];
            let reach = WINDOW as i64 / 8;
            let Some(best) = (-reach..=reach).max_by(|a, b| at(*a).total_cmp(&at(*b))) else {
                continue;
            };
            let (before, peak, after) = (at(best - 1), at(best), at(best + 1));
            let bend = before - 2.0 * peak + after;
            let offset = if bend < 0.0 {
                0.5 * (before - after) / bend
            } else {
                0.0
            };
            let span = (second.1 - first.1) as f64;
            let ratio = (best as f64 + offset) / span;
            weighted += ratio * span * span;
            weights += span * span;
        }
    }
    let drift = if weights > 0.0 {
        weighted / weights
    } else {
        0.0
    };
    // Real clocks are within a few hundred parts per million; more means a false match.
    if drift.abs() < 1e-3 { 1.0 + drift } else { 1.0 }
}

struct Extractor {
    transform: Transform,
    inverse: Vec<Complex64>,
}

impl Extractor {
    fn new(sweep: &[f32]) -> Self {
        let transform = Transform::new(SEGMENT_FFT);
        let reference = transform.spectrum(sweep);
        let bin_hz = RATE as f64 / SEGMENT_FFT as f64;
        let inverse = reference[..=SEGMENT_FFT / 2]
            .iter()
            .enumerate()
            .map(|(bin, value)| {
                let hz = bin as f64 * bin_hz;
                let band = step(hz, SWEEP_LOW_HZ, SWEEP_LOW_HZ * 1.4)
                    * (1.0 - step(hz, SWEEP_HIGH_HZ * 0.85, SWEEP_HIGH_HZ));
                if band > 0.0 {
                    value.conj() / value.norm_sqr() * band
                } else {
                    Complex64::default()
                }
            })
            .collect();
        Extractor { transform, inverse }
    }

    /// Impulse response with lag 0 at `position`, negative lags wrapped to the end.
    fn deconvolve(&self, recording: &[f32], position: f64, pace: f64) -> Vec<f64> {
        let samples = SEGMENT_BEFORE + SWEEP_SAMPLES + SEGMENT_AFTER;
        let mut segment = vec![Complex64::default(); SEGMENT_FFT];
        for n in 0..samples {
            let edge = n.min(samples - 1 - n) as f64;
            let lag = n as f64 - SEGMENT_BEFORE as f64;
            let sample = sample_at(recording, position + lag * pace) * step(edge, 0.0, 2_400.0);
            segment[(n + SEGMENT_FFT - SEGMENT_BEFORE) % SEGMENT_FFT].re = sample;
        }
        self.transform.forward_in_place(&mut segment);
        for (value, inverse) in segment.iter_mut().zip(&self.inverse) {
            *value *= inverse;
        }
        self.transform.signal(&segment[..=SEGMENT_FFT / 2])
    }

    /// Upper quartile over third octaves from 30 to 300 Hz, so that a subwoofer and a small
    /// speaker are each judged where they play.
    fn snr_db(&self, lag: &[f64]) -> f64 {
        let transform = Transform::new(1 << 16);
        let noises = noise_lags().map(|lags| transform.spectrum(&lag[lags]));
        let signal = transform.spectrum(&lag[..RESPONSE_SAMPLES]);
        let bin_hz = RATE as f64 / transform.size() as f64;
        let bands: Vec<f64> = (0..10)
            .map(|band| {
                let low = 30.0 * 2.0_f64.powf(f64::from(band) / 3.0);
                let bins = (low / bin_hz) as usize..(low * 1.26 / bin_hz) as usize;
                let power = |spectrum: &[Complex64]| -> f64 {
                    spectrum[bins.clone()].iter().map(|x| x.norm_sqr()).sum()
                };
                let noise = noises.iter().map(|noise| power(noise)).sum::<f64>() / 2.0;
                let noise = noise.max(1e-30);
                db((power(&signal) - noise).max(1e-6 * noise) / noise)
            })
            .collect();
        quantile(&bands, 0.75).min(120.0)
    }
}

/// In the bass the sweep passes early, which leaves these lags holding noise only.
fn noise_lags() -> [std::ops::Range<usize>; 2] {
    [0, 1].map(|n| {
        let from = RATE + n * RESPONSE_SAMPLES;
        from..from + RESPONSE_SAMPLES
    })
}

/// Lowest frequency a speaker plays, unless noise could be what is heard there.
fn low_hz(impulse: &[f32], lag: &[f64], is_lfe: bool) -> Option<f64> {
    let transform = Transform::new(RATE);
    let power = |spectrum: Vec<Complex64>| -> Vec<f64> {
        spectrum[..=RATE / 2].iter().map(|x| x.norm_sqr()).collect()
    };
    let heard = power(transform.spectrum(impulse));
    let hz = plays_from(&heard, is_lfe)?.max(LOWEST_HZ);
    let noise = noise_lags().map(|lags| third_octave(&power(transform.spectrum(&lag[lags])), hz));
    let sure = third_octave(&heard, hz) >= PLAYED_OVER_NOISE * (noise[0] + noise[1]) / 2.0;
    sure.then(|| hz.round())
}

/// First arrival, as a lag that may be negative.
fn onset(lag: &[f64]) -> i64 {
    let reach = RATE as i64 / 10;
    let at = |n: i64| lag[n.rem_euclid(lag.len() as i64) as usize].abs();
    let peak = (-reach..2 * reach).map(at).fold(0.0, f64::max);
    (-reach..2 * reach)
        .find(|n| at(*n) >= 0.3 * peak)
        .unwrap_or(0)
}

/// The response from just before the first arrival of any speaker, with its end faded out.
fn cut(lag: &[f64], onset: i64) -> Vec<f32> {
    (0..RESPONSE_SAMPLES)
        .map(|n| {
            let from = n as i64 + onset - LEAD_SAMPLES as i64;
            let fade = step(n as f64, 0.0, LEAD_SAMPLES as f64 / 2.0)
                * (1.0
                    - step(
                        n as f64,
                        RESPONSE_SAMPLES as f64 * 0.75,
                        RESPONSE_SAMPLES as f64,
                    ));
            (lag[from.rem_euclid(lag.len() as i64) as usize] * fade) as f32
        })
        .collect()
}
