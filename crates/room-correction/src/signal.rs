//! The test programme: one period of sweeps, one speaker at a time.

use std::f64::consts::{PI, TAU};

use crate::{Layout, SAMPLE_RATE};

pub(crate) const SWEEP_SAMPLES: usize = 4 * SAMPLE_RATE as usize;
pub(crate) const SWEEP_LOW_HZ: f64 = 15.0;
pub(crate) const SWEEP_HIGH_HZ: f64 = 20_000.0;

const AMPLITUDE: f64 = 0.5;
const FADE_IN_SAMPLES: usize = 4_800;
const FADE_OUT_SAMPLES: usize = 480;
const GAP_STEP_SAMPLES: usize = 3_840;
/// Shuffled so that a missing speaker cannot make one start look like another.
const GAP_ORDER: [usize; 9] = [0, 5, 2, 7, 1, 6, 3, 8, 4];

/// One sweep of the period: which channel plays it and where it starts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Slot {
    pub channel: usize,
    pub start: usize,
}

/// Every channel once in order, then the first channel again; and the period in samples.
pub(crate) fn schedule(layout: Layout) -> (Vec<Slot>, usize) {
    // A recording of 1.25 periods holds every sweep whole, wherever it starts, only if a sweep
    // and its decay fit in a quarter period. With three sweeps that takes longer gaps.
    let shortest_gap = match layout {
        Layout::Stereo => 110_400,
        _ => 43_200,
    };
    let mut at = 0;
    let mut slots = Vec::new();
    for (index, channel) in (0..layout.channels()).chain([0]).enumerate() {
        slots.push(Slot { channel, start: at });
        at += SWEEP_SAMPLES + shortest_gap + GAP_ORDER[index] * GAP_STEP_SAMPLES;
    }
    (slots, at)
}

/// The logarithmic sweep every speaker plays.
pub(crate) fn sweep() -> Vec<f32> {
    let rate = f64::from(SAMPLE_RATE);
    let growth = (SWEEP_HIGH_HZ / SWEEP_LOW_HZ).ln();
    let seconds = SWEEP_SAMPLES as f64 / rate;
    let ramp = |n: usize, len: usize| {
        let x = (n as f64 / len as f64).min(1.0);
        0.5 - 0.5 * (PI * x).cos()
    };
    (0..SWEEP_SAMPLES)
        .map(|n| {
            let t = n as f64 / rate / seconds;
            let phase = TAU * SWEEP_LOW_HZ * seconds / growth * ((t * growth).exp() - 1.0);
            let fade = ramp(n, FADE_IN_SAMPLES) * ramp(SWEEP_SAMPLES - 1 - n, FADE_OUT_SAMPLES);
            (AMPLITUDE * fade * phase.sin()) as f32
        })
        .collect()
}

/// Length of one period in samples.
pub fn period_samples(layout: Layout) -> usize {
    schedule(layout).1
}

pub fn period_seconds(layout: Layout) -> f64 {
    period_samples(layout) as f64 / f64::from(SAMPLE_RATE)
}

/// How long to record at each spot: 1.25 periods and a second to spare.
pub fn record_seconds(layout: Layout) -> f64 {
    (1.25 * period_seconds(layout) + 1.0).ceil()
}

/// One period of the test programme, one vector per channel, meant to be played in a loop.
pub fn period(layout: Layout) -> Vec<Vec<f32>> {
    let (slots, samples) = schedule(layout);
    let sweep = sweep();
    let mut channels = vec![vec![0.0; samples]; layout.channels()];
    for slot in slots {
        channels[slot.channel][slot.start..slot.start + SWEEP_SAMPLES].copy_from_slice(&sweep);
    }
    channels
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_quarter_period_holds_a_sweep_and_its_decay() {
        for layout in Layout::ALL {
            assert!(period_samples(layout) / 4 >= SWEEP_SAMPLES + SAMPLE_RATE as usize * 6 / 10);
        }
    }

    #[test]
    fn gaps_differ_by_far_more_than_any_arrival_spread() {
        for layout in Layout::ALL {
            let (slots, samples) = schedule(layout);
            let mut gaps: Vec<usize> = slots
                .iter()
                .enumerate()
                .map(|(i, slot)| slots.get(i + 1).map_or(samples, |next| next.start) - slot.start)
                .collect();
            gaps.sort_unstable();
            assert!(
                gaps.windows(2)
                    .all(|pair| pair[1] - pair[0] >= GAP_STEP_SAMPLES)
            );
        }
    }

    #[test]
    fn plays_one_speaker_at_a_time_and_the_first_one_twice() {
        for layout in Layout::ALL {
            let channels = period(layout);
            assert_eq!(channels.len(), layout.channels());
            assert_eq!(schedule(layout).0.last().unwrap().channel, 0);
            for n in 0..period_samples(layout) {
                assert!(channels.iter().filter(|c| c[n] != 0.0).count() <= 1);
            }
        }
    }
}
