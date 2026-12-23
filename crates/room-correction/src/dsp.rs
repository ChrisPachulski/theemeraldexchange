//! Small numeric helpers shared by the analysis and the design.

use std::{f64::consts::PI, sync::Arc};

pub(crate) use rustfft::num_complex::Complex64;
use rustfft::{Fft, FftPlanner};

/// Forward and unscaled inverse transform of one size.
#[derive(Clone)]
pub(crate) struct Transform {
    size: usize,
    forward: Arc<dyn Fft<f64>>,
    inverse: Arc<dyn Fft<f64>>,
}

impl Transform {
    pub fn new(size: usize) -> Self {
        let mut planner = FftPlanner::new();
        Transform {
            size,
            forward: planner.plan_fft_forward(size),
            inverse: planner.plan_fft_inverse(size),
        }
    }

    pub fn size(&self) -> usize {
        self.size
    }

    /// Spectrum of a real signal, zero-padded to the transform size.
    pub fn spectrum<T: Copy + Into<f64>>(&self, signal: &[T]) -> Vec<Complex64> {
        let mut buffer = vec![Complex64::default(); self.size];
        for (slot, sample) in buffer.iter_mut().zip(signal) {
            slot.re = (*sample).into();
        }
        self.forward.process(&mut buffer);
        buffer
    }

    /// Real signal of a spectrum given on the bins `0..=size/2`; the rest follows by symmetry.
    pub fn signal(&self, half: &[Complex64]) -> Vec<f64> {
        let mut buffer = vec![Complex64::default(); self.size];
        for (bin, value) in half.iter().enumerate().take(self.size / 2 + 1) {
            buffer[bin] = *value;
            if bin > 0 && bin < self.size - bin {
                buffer[self.size - bin] = value.conj();
            }
        }
        self.inverse.process(&mut buffer);
        let scale = 1.0 / self.size as f64;
        buffer.iter().map(|value| value.re * scale).collect()
    }

    pub fn inverse_in_place(&self, buffer: &mut [Complex64]) {
        self.inverse.process(buffer);
    }

    pub fn forward_in_place(&self, buffer: &mut [Complex64]) {
        self.forward.process(buffer);
    }
}

/// Raised-cosine step from 0 at `from` to 1 at `to`.
pub(crate) fn step(x: f64, from: f64, to: f64) -> f64 {
    let t = ((x - from) / (to - from)).clamp(0.0, 1.0);
    0.5 - 0.5 * (PI * t).cos()
}

pub(crate) fn db(power: f64) -> f64 {
    10.0 * power.max(1e-30).log10()
}

pub(crate) fn median(values: &[f64]) -> f64 {
    quantile(values, 0.5)
}

pub(crate) fn quantile(values: &[f64], q: f64) -> f64 {
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    let index = ((sorted.len().max(1) - 1) as f64 * q).round() as usize;
    sorted.get(index).copied().unwrap_or(0.0)
}

/// Band-limited value of `signal` at a fractional position; zero outside it.
pub(crate) fn sample_at(signal: &[f32], position: f64) -> f64 {
    const HALF: i64 = 16;
    let base = position.floor();
    let fraction = position - base;
    let base = base as i64;
    let sine = (PI * fraction).sin();
    (1 - HALF..=HALF)
        .filter_map(|k| {
            let sample = f64::from(*signal.get(usize::try_from(base + k).ok()?)?);
            let x = fraction - k as f64;
            let kernel = if x.abs() < 1e-9 {
                1.0
            } else {
                // sin(pi (fraction - k)) alternates in sign with k.
                let sine = if k % 2 == 0 { sine } else { -sine };
                sine / (PI * x)
            };
            Some(sample * kernel * (0.5 + 0.5 * (PI * x / (HALF as f64 + 1.0)).cos()))
        })
        .sum()
}
