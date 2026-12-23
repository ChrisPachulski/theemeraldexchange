//! Turns a design into the final filters and holds them to the README's rules.

use std::f64::consts::PI;

use crate::{
    SAMPLE_RATE,
    design::{self, blend},
    dsp::{Complex64, Transform, step},
    measure::HIGH_HZ,
    solve::FilterMatrix,
};

pub(crate) const TAPS: usize = design::TAPS * RATIO + 2 * MARGIN;
const RATIO: usize = SAMPLE_RATE as usize / design::RATE;
/// The most the overall level is lowered to make room for boosts. Rarer peaks are left to the
/// limiter that must follow the filters.
const MOST_QUIETER_DB: f64 = 4.0;
/// Room for the crossover to ring on both sides.
const MARGIN: usize = 2_400;
pub(crate) const LATENCY: usize = design::CENTRE * RATIO + MARGIN;
const TAPER: usize = 480;
const FFT: usize = 1 << 16;
const BIN_HZ: f64 = SAMPLE_RATE as f64 / FFT as f64;

const MOST_GAIN_DB: f64 = 6.0;
const MOST_GAIN_BELOW_EDGE_DB: f64 = 0.1;
const MID_CHANGE_DB: f64 = 3.0;
const SHARED_END_HZ: f64 = 150.0;
/// What may leak between speakers above 150 Hz.
const LEAK_DB: f64 = -45.0;
/// How often a design may be pulled inside the limits before it is mixed with the original.
const PULLS: usize = 30;

fn gain(db: f64) -> f64 {
    10.0_f64.powf(db / 20.0)
}

/// The final filters, or `None` if the rules leave nothing of the design.
///
/// Gains are judged before the overall level is lowered: a viewer turns the volume back up.
pub(crate) fn finish(design: &[f64], edges: &[f64]) -> Option<FilterMatrix> {
    let speakers = edges.len();
    let transform = Transform::new(FFT);
    let mut taps = synthesise(design, speakers, &transform);
    let rules = Rules::new(edges);
    for _ in 0..PULLS {
        if rules.hold(&taps, &transform) {
            break;
        }
        rules.pull_inside(&mut taps, &transform);
    }
    // Mixing towards the untouched sound always leads inside the limits.
    let mut kept = 1.0;
    while !rules.hold(&taps, &transform) {
        kept -= 0.1;
        if kept < 0.35 {
            return None;
        }
        let keep = kept / (kept + 0.1);
        for (pair, filter) in taps.iter_mut().enumerate() {
            filter.iter_mut().for_each(|x| *x *= keep);
            if pair % (speakers + 1) == 0 {
                filter[LATENCY] += 1.0 - keep;
            }
        }
    }

    let level = 1.0
        / rules
            .programme_gain(&taps, &transform)
            .clamp(1.0, gain(MOST_QUIETER_DB));
    Some(FilterMatrix {
        inputs: speakers,
        outputs: speakers,
        taps: TAPS,
        latency_samples: LATENCY,
        data: taps.iter().flatten().map(|x| (x * level) as f32).collect(),
    })
}

fn synthesise(design: &[f64], speakers: usize, transform: &Transform) -> Vec<Vec<f64>> {
    design
        .chunks(design::TAPS)
        .enumerate()
        .map(|(pair, design)| {
            let own = pair % (speakers + 1) == 0;
            let mut sparse = vec![0.0; design.len() * RATIO];
            for (n, x) in design.iter().enumerate() {
                sparse[n * RATIO] = *x;
            }
            let mut spectrum = transform.spectrum(&sparse);
            spectrum.truncate(FFT / 2 + 1);
            for (bin, value) in spectrum.iter_mut().enumerate() {
                let turn = |samples: usize| {
                    Complex64::cis(-2.0 * PI * ((bin * samples) % FFT) as f64 / FFT as f64)
                };
                let share = blend(bin as f64 * BIN_HZ, own);
                let untouched = if own { 1.0 - share } else { 0.0 };
                *value = *value * share * turn(MARGIN) + turn(LATENCY) * untouched;
            }
            shorten(transform.signal(&spectrum))
        })
        .collect()
}

fn shorten(mut filter: Vec<f64>) -> Vec<f64> {
    filter.truncate(TAPS);
    for n in 0..TAPER {
        let fade = step(n as f64, 0.0, TAPER as f64);
        filter[n] *= fade;
        filter[TAPS - 1 - n] *= fade;
    }
    filter
}

struct Rules {
    speakers: usize,
    /// `[output][bin]`
    most: Vec<Vec<f64>>,
}

impl Rules {
    fn new(edges: &[f64]) -> Self {
        let most = edges
            .iter()
            .map(|edge| {
                (0..=FFT / 2)
                    .map(|bin| {
                        gain(if bin as f64 * BIN_HZ < *edge {
                            MOST_GAIN_BELOW_EDGE_DB
                        } else {
                            MOST_GAIN_DB
                        })
                    })
                    .collect()
            })
            .collect();
        Rules {
            speakers: edges.len(),
            most,
        }
    }

    fn spectra(&self, taps: &[Vec<f64>], transform: &Transform) -> Vec<Vec<Complex64>> {
        taps.iter()
            .map(|filter| {
                let mut spectrum = transform.spectrum(filter);
                spectrum.truncate(FFT / 2 + 1);
                spectrum
            })
            .collect()
    }

    /// Gain into a speaker when every input carries the same sound.
    fn total(&self, spectra: &[Vec<Complex64>], output: usize, bin: usize) -> f64 {
        (0..self.speakers)
            .map(|input| spectra[input * self.speakers + output][bin].norm())
            .sum()
    }

    /// How much louder a bass-heavy programme gets, shared by all inputs, in the speaker where it
    /// gains most.
    fn programme_gain(&self, taps: &[Vec<f64>], transform: &Transform) -> f64 {
        let spectra = self.spectra(taps, transform);
        let bins = (20.0 / BIN_HZ) as usize..(16_000.0 / BIN_HZ) as usize;
        // Pink, with the bass 6 dB up.
        let weight = |bin: usize| {
            let hz = bin as f64 * BIN_HZ;
            (1.0 + 3.0 * (1.0 - step(hz, 80.0, 200.0))) / hz
        };
        let whole: f64 = bins.clone().map(weight).sum();
        (0..self.speakers)
            .map(|output| {
                let power: f64 = bins
                    .clone()
                    .map(|bin| weight(bin) * self.total(&spectra, output, bin).powi(2))
                    .sum();
                (power / whole).sqrt()
            })
            .fold(0.0, f64::max)
    }

    fn hold(&self, taps: &[Vec<f64>], transform: &Transform) -> bool {
        let spectra = self.spectra(taps, transform);
        let mid = gain(-MID_CHANGE_DB)..=gain(MID_CHANGE_DB);
        (0..=FFT / 2).all(|bin| {
            let hz = bin as f64 * BIN_HZ;
            (0..self.speakers).all(|output| {
                let into = |input: usize| spectra[input * self.speakers + output][bin].norm();
                self.total(&spectra, output, bin) <= self.most[output][bin]
                    && (hz < HIGH_HZ || mid.contains(&into(output)))
                    && (hz < SHARED_END_HZ
                        || (0..self.speakers).all(|i| i == output || into(i) <= gain(LEAK_DB)))
            })
        })
    }

    /// Corrects each frequency on its own, with a little to spare because cutting the filters
    /// back to length disturbs it again.
    fn pull_inside(&self, taps: &mut [Vec<f64>], transform: &Transform) {
        const SPARE: f64 = 0.985;
        let mut spectra = self.spectra(taps, transform);
        for bin in 0..=FFT / 2 {
            let hz = bin as f64 * BIN_HZ;
            for output in 0..self.speakers {
                if hz >= HIGH_HZ {
                    let own = &mut spectra[output * self.speakers + output][bin];
                    let size = own.norm().max(1e-9);
                    let (least, most) = (gain(-MID_CHANGE_DB) / SPARE, gain(MID_CHANGE_DB) * SPARE);
                    *own *= size.clamp(least, most) / size;
                }
                let factor = self.most[output][bin] * SPARE / self.total(&spectra, output, bin);
                for input in 0..self.speakers {
                    let value = &mut spectra[input * self.speakers + output][bin];
                    if input != output {
                        *value *= 1.0 - step(hz, SHARED_END_HZ - 10.0, SHARED_END_HZ);
                    }
                    if factor < 1.0 {
                        *value *= factor;
                    }
                }
            }
        }
        for (filter, spectrum) in taps.iter_mut().zip(&spectra) {
            *filter = shorten(transform.signal(spectrum));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    /// Any design at all, however wild, must come out inside the rules or not at all.
    fn check(filters: &FilterMatrix, edges: &[f64]) {
        let transform = Transform::new(FFT);
        let speakers = edges.len();
        let spectra: Vec<Vec<f64>> = (0..speakers * speakers)
            .map(|pair| {
                transform.spectrum(filters.filter(pair / speakers, pair % speakers))[..=FFT / 2]
                    .iter()
                    .map(|x| x.norm())
                    .collect()
            })
            .collect();
        for output in 0..speakers {
            let own = &spectra[output * speakers + output];
            // Far above the correction the filter is the overall level alone.
            let level = own[(5_000.0 / BIN_HZ) as usize];
            let quieter_db = -20.0 * level.log10();
            assert!(
                (-0.05..=4.05).contains(&quieter_db),
                "{quieter_db} dB quieter"
            );
            for bin in 0..=FFT / 2 {
                let hz = bin as f64 * BIN_HZ;
                let total = (0..speakers)
                    .map(|input| spectra[input * speakers + output][bin])
                    .sum::<f64>()
                    / level;
                assert!(20.0 * total.log10() <= 6.05, "{hz} Hz");
                if hz < edges[output] {
                    assert!(20.0 * total.log10() <= 0.15, "{hz} Hz is below the edge");
                }
                if hz >= 300.0 {
                    assert!((20.0 * (own[bin] / level).log10()).abs() <= 3.05, "{hz} Hz");
                }
                if hz >= 150.0 {
                    for input in (0..speakers).filter(|input| *input != output) {
                        assert!(spectra[input * speakers + output][bin] / level < 0.01);
                    }
                }
            }
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(24))]
        #[test]
        fn no_design_gets_past_the_limits(
            size in 0.0..3.0_f64,
            noise in proptest::collection::vec(-1.0..1.0_f64, 4 * design::TAPS),
            decay in 5.0..200.0_f64,
            edges in proptest::collection::vec(20.0..120.0_f64, 2),
        ) {
            let mut taps: Vec<f64> = noise
                .iter()
                .enumerate()
                .map(|(n, x)| size * x * 0.1 * (-((n % design::TAPS) as f64) / decay).exp())
                .collect();
            taps[design::CENTRE] += 1.0;
            taps[3 * design::TAPS + design::CENTRE] += 1.0;
            if let Some(filters) = finish(&taps, &edges) {
                check(&filters, &edges);
            }
        }
    }

    #[test]
    fn an_empty_design_is_a_plain_delay() {
        let mut taps = vec![0.0; 4 * design::TAPS];
        taps[design::CENTRE] = 1.0;
        taps[3 * design::TAPS + design::CENTRE] = 1.0;
        let filters = finish(&taps, &[40.0, 40.0]).unwrap();
        check(&filters, &[40.0, 40.0]);
        let own = filters.filter(1, 1);
        assert!(own[filters.latency_samples] > 0.95);
    }
}
