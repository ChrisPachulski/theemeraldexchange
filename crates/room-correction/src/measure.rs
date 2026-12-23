//! Bass unevenness, as the README defines it.

use crate::{
    Layout, Responses,
    dsp::{Complex64, Transform, db},
};

pub(crate) const LOW_HZ: f64 = 30.0;
pub(crate) const HIGH_HZ: f64 = 300.0;
/// Bass level is the average from [`LOW_HZ`] to here, against [`HIGH_HZ`] to [`MID_HZ`].
pub(crate) const BASS_LEVEL_HZ: f64 = 120.0;
const MID_HZ: f64 = 2_000.0;
const POINTS_PER_OCTAVE: f64 = 24.0;
/// How far the target rises from 300 down to 30 Hz.
const RISE_DB: f64 = 3.0;

/// Power on 1 Hz bins to dB over target on a logarithmic grid, smoothed to 1/12 octave.
pub(crate) struct Smoother {
    pub hz: Vec<f64>,
    pub target_db: Vec<f64>,
    /// Per grid point, the first bin (in Hz) and the weights from there on; they sum to one.
    pub weights: Vec<(usize, Vec<f64>)>,
}

impl Smoother {
    pub fn new() -> Self {
        let points = ((HIGH_HZ / LOW_HZ).log2() * POINTS_PER_OCTAVE) as usize + 1;
        let hz: Vec<f64> = (0..points)
            .map(|n| LOW_HZ * 2.0_f64.powf(n as f64 / POINTS_PER_OCTAVE))
            .collect();
        let half = 2.0_f64.powf(1.0 / 24.0);
        let weights = hz
            .iter()
            .map(|hz| {
                let (low, high) = (hz / half, hz * half);
                let first = low.round() as usize;
                let weights: Vec<f64> = (first..=high.round() as usize)
                    .map(|bin| {
                        let bin = bin as f64;
                        (high.min(bin + 0.5) - low.max(bin - 0.5)).max(0.0) / (high - low)
                    })
                    .collect();
                (first, weights)
            })
            .collect();
        let target_db = hz.iter().map(|hz| target_db(*hz)).collect();
        Smoother {
            hz,
            target_db,
            weights,
        }
    }

    /// `power` starts at 0 Hz.
    pub fn smooth(&self, power: &[f64]) -> Vec<f64> {
        self.weights
            .iter()
            .map(|(first, weights)| {
                weights
                    .iter()
                    .zip(&power[*first..])
                    .map(|(weight, power)| weight * power)
                    .sum()
            })
            .collect()
    }

    pub fn over_target_db(&self, power: &[f64]) -> Vec<f64> {
        self.smooth(power)
            .iter()
            .zip(&self.target_db)
            .map(|(power, target)| db(*power) - target)
            .collect()
    }

    pub fn unevenness(&self, power: &[f64]) -> f64 {
        deviation(&self.over_target_db(power))
    }

    /// Unevenness over some of the grid points.
    pub fn unevenness_in(&self, power: &[f64], points: &std::ops::Range<usize>) -> f64 {
        deviation(&self.over_target_db(power)[points.clone()])
    }
}

/// Mean bass level over mean midrange level in dB, `power` being on 1 Hz bins beyond [`MID_HZ`].
pub(crate) fn bass_level(power: &[f64]) -> f64 {
    let level = |from: f64, to: f64| {
        let points = 60;
        let half = 2.0_f64.powf(1.0 / 24.0);
        (0..points)
            .map(|n| {
                let hz = from * (to / from).powf(f64::from(n) / f64::from(points - 1));
                db(mean(
                    &power[(hz / half).round() as usize..=(hz * half).round() as usize],
                ))
            })
            .sum::<f64>()
            / f64::from(points)
    };
    level(LOW_HZ, BASS_LEVEL_HZ) - level(HIGH_HZ, MID_HZ)
}

fn target_db(hz: f64) -> f64 {
    RISE_DB * (HIGH_HZ / hz).ln() / (HIGH_HZ / LOW_HZ).ln()
}

pub(crate) fn mean(values: &[f64]) -> f64 {
    values.iter().sum::<f64>() / values.len().max(1) as f64
}

fn deviation(values: &[f64]) -> f64 {
    let middle = mean(values);
    (values.iter().map(|x| (x - middle).powi(2)).sum::<f64>() / values.len() as f64).sqrt()
}

/// `[channel][Hz]` from 0 up to `bins - 1` Hz.
pub(crate) fn spectra(responses: &Responses, bins: usize) -> Vec<Vec<Complex64>> {
    let transform = Transform::new(crate::SAMPLE_RATE as usize);
    responses
        .impulses
        .iter()
        .map(|impulse| {
            let mut spectrum = transform.spectrum(impulse);
            spectrum.truncate(bins);
            spectrum
        })
        .collect()
}

/// Bass unevenness in dB at one spot, every channel playing the same sound.
pub(crate) fn unevenness(smoother: &Smoother, responses: &Responses) -> f64 {
    let mut sum = vec![Complex64::default(); HIGH_HZ as usize + 20];
    for channel in spectra(responses, sum.len()) {
        for (sum, x) in sum.iter_mut().zip(channel) {
            *sum += x;
        }
    }
    let power: Vec<f64> = sum.iter().map(|x| x.norm_sqr()).collect();
    smoother.unevenness(&power)
}

/// The mean of `values` for each seat, in seat order.
pub(crate) fn per_seat(values: impl Iterator<Item = (u32, f64)>) -> Vec<(u32, f64)> {
    let mut seats = std::collections::BTreeMap::<u32, Vec<f64>>::new();
    for (seat, value) in values {
        seats.entry(seat).or_default().push(value);
    }
    seats
        .into_iter()
        .map(|(seat, values)| (seat, mean(&values)))
        .collect()
}

/// Bass unevenness in dB of each measured seat, in seat order. For a programme that was played
/// through a profile this is the profile's `measured_after_db`.
pub fn measure(_layout: Layout, measurements: &[crate::Measurement]) -> Vec<(u32, f64)> {
    let smoother = Smoother::new();
    per_seat(
        measurements
            .iter()
            .map(|m| (m.seat, unevenness(&smoother, &m.responses))),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_target_itself_is_even_and_a_ripple_is_not() {
        let smoother = Smoother::new();
        let power = |ripple_db: f64| -> Vec<f64> {
            (0..320)
                .map(|hz| {
                    let hz = f64::from(hz).max(1.0);
                    let ripple = ripple_db * (hz.log2() * 2.0 * std::f64::consts::TAU).sin();
                    10.0_f64.powf((target_db(hz) + ripple) / 10.0)
                })
                .collect()
        };
        assert!(smoother.unevenness(&power(0.0)) < 0.05);
        let rippled = smoother.unevenness(&power(6.0));
        assert!((rippled - 6.0 / 2.0_f64.sqrt()).abs() < 0.3, "{rippled}");
    }
}
