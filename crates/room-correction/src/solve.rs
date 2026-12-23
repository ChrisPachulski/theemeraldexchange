//! Designs the correction.

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::{
    Layout, MIN_SPOTS, Responses, SAMPLE_RATE,
    design::{BINS, Design, ROOM_BINS, Room, Strength, low_edges, played},
    dsp::{Complex64, Transform, db},
    limits,
    measure::{Smoother, bass_level, mean, per_seat, spectra, unevenness},
};

/// From free to cautious. Which one a room gets is decided at spots left out of the design.
const STRENGTHS: [Strength; 3] = [
    Strength {
        shared: true,
        own: 1.0,
        cross: 10.0,
        doubt: 0.3,
    },
    Strength {
        shared: true,
        own: 10.0,
        cross: 60.0,
        doubt: 0.6,
    },
    Strength {
        shared: false,
        own: 3.0,
        cross: 0.0,
        doubt: 0.3,
    },
];
const TRIAL_STEPS: usize = 80;
const FINAL_STEPS: usize = 300;
/// The README allows 1 dB; seats nearby need some of it.
const BASS_LEVEL_ROOM_DB: f64 = 0.6;
const LEVEL_ROUNDS: usize = 4;
/// Unevenness must fall at least this much at left-out spots; less could be chance.
const SMALLEST_GAIN: f64 = 0.1;

/// One accepted recording.
#[derive(Clone, Debug, PartialEq)]
pub struct Measurement {
    pub seat: u32,
    pub spot: u32,
    pub responses: Responses,
}

/// `inputs x outputs` FIR filters at 48 kHz: output `o` plays the sum over inputs `i` of
/// input `i` through `filter(i, o)`.
#[derive(Clone, Debug, PartialEq)]
pub struct FilterMatrix {
    pub inputs: usize,
    pub outputs: usize,
    pub taps: usize,
    /// How far the filters delay the sound.
    pub latency_samples: usize,
    /// `[input][output][tap]`, flattened.
    pub data: Vec<f32>,
}

impl FilterMatrix {
    /// Passes every channel through untouched.
    pub fn identity(channels: usize, taps: usize) -> Self {
        let mut data = vec![0.0; channels * channels * taps];
        for channel in 0..channels {
            data[(channel * channels + channel) * taps] = 1.0;
        }
        FilterMatrix {
            inputs: channels,
            outputs: channels,
            taps,
            latency_samples: 0,
            data,
        }
    }

    pub fn filter(&self, input: usize, output: usize) -> &[f32] {
        let at = (input * self.outputs + output) * self.taps;
        &self.data[at..at + self.taps]
    }

    pub fn rate(&self) -> u32 {
        SAMPLE_RATE
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SeatReport {
    pub seat: u32,
    pub before_db: f64,
    pub predicted_after_db: f64,
    pub measured_after_db: Option<f64>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Curve {
    pub hz: Vec<f64>,
    pub before_db: Vec<f64>,
    pub predicted_after_db: Vec<f64>,
}

/// The measured part of a README profile.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Report {
    pub layout: Layout,
    /// False when nothing beat the untouched sound at spots left out of the design.
    pub corrects: bool,
    pub seats: Vec<SeatReport>,
    pub curve: Curve,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Solution {
    /// The identity when `report.corrects` is false.
    pub filters: FilterMatrix,
    pub report: Report,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SolveError {
    TooFewSpots {
        got: usize,
    },
    /// A measurement does not have one usable response per channel of the layout.
    WrongShape {
        seat: u32,
        spot: u32,
    },
}

impl fmt::Display for SolveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SolveError::TooFewSpots { got } => {
                write!(
                    f,
                    "need recordings from at least {MIN_SPOTS} spots, got {got}"
                )
            }
            SolveError::WrongShape { seat, spot } => {
                write!(f, "seat {seat} spot {spot} does not fit the layout")
            }
        }
    }
}

impl std::error::Error for SolveError {}

/// How a strength does at spots its design never saw.
struct Trial {
    strength: Strength,
    /// Power at each spot, designed from all the others.
    powers: Vec<Vec<f64>>,
    after: Vec<f64>,
    /// Mean after over before when a whole seat is left out, if there are seats to spare.
    new_seat: Option<f64>,
}

impl Trial {
    fn ratio(&self, before: &[f64]) -> f64 {
        mean_ratio(&self.after, before)
    }

    /// Spots near a measured seat and seats that were not measured count alike.
    fn score(&self, before: &[f64]) -> f64 {
        let ratio = self.ratio(before);
        (ratio + self.new_seat.unwrap_or(ratio)) / 2.0
    }

    fn helps(&self, before: &[f64], seats: &[u32]) -> bool {
        let by_seat = |values: &[f64]| per_seat(seats.iter().copied().zip(values.iter().copied()));
        self.ratio(before) <= 1.0 - SMALLEST_GAIN
            && self.new_seat.is_none_or(|ratio| ratio < 1.0)
            && by_seat(&self.after)
                .iter()
                .zip(by_seat(before))
                .all(|((_, after), (_, before))| *after < before)
    }
}

fn mean_ratio(after: &[f64], before: &[f64]) -> f64 {
    mean(
        &after
            .iter()
            .zip(before)
            .map(|(a, b)| a / b)
            .collect::<Vec<_>>(),
    )
}

struct Bench {
    layout: Layout,
    smoother: Smoother,
    rooms: Vec<Room>,
    seats: Vec<u32>,
    before: Vec<f64>,
}

impl Bench {
    fn design(
        &self,
        keep: impl Fn(usize) -> bool,
        strength: Strength,
        raise_db: f64,
        steps: usize,
    ) -> Vec<f64> {
        let kept = || (0..self.rooms.len()).filter(|spot| keep(*spot));
        let rooms: Vec<Room> = kept().map(|spot| self.rooms[spot].clone()).collect();
        let seats: Vec<u32> = kept().map(|spot| self.seats[spot]).collect();
        let edges = low_edges(&rooms, self.layout.lfe());
        Design::new(
            self.layout,
            &rooms,
            &seats,
            &edges,
            strength,
            raise_db,
            &self.smoother,
        )
        .run(steps)
    }

    /// The filters for all spots, or `None` if they cannot keep the limits and the bass level.
    fn finish(&self, strength: Strength, edges: &[f64]) -> Option<FilterMatrix> {
        let mut raise_db = 0.0;
        for _ in 0..LEVEL_ROUNDS {
            let design = self.design(|_| true, strength, raise_db, FINAL_STEPS);
            let filters = limits::finish(&design, edges)?;
            let moved = self.bass_moved(&filters);
            if moved.abs() <= BASS_LEVEL_ROOM_DB {
                return Some(filters);
            }
            raise_db -= moved;
        }
        None
    }

    /// How far the filters move the bass level against the midrange, on the average of all spots.
    fn bass_moved(&self, filters: &FilterMatrix) -> f64 {
        let transform = Transform::new(SAMPLE_RATE as usize);
        let gains: Vec<Vec<Complex64>> = filters
            .data
            .chunks(filters.taps)
            .map(|filter| {
                let mut spectrum = transform.spectrum(filter);
                spectrum.truncate(ROOM_BINS);
                spectrum
            })
            .collect();
        let mut before = vec![0.0; ROOM_BINS];
        let mut after = vec![0.0; ROOM_BINS];
        for room in &self.rooms {
            for bin in 0..ROOM_BINS {
                for input in 0..filters.inputs {
                    before[bin] += room[input][bin].norm_sqr();
                    after[bin] += (0..filters.outputs)
                        .map(|o| room[o][bin] * gains[input * filters.outputs + o][bin])
                        .sum::<Complex64>()
                        .norm_sqr();
                }
            }
        }
        bass_level(&after) - bass_level(&before)
    }

    fn trial(&self, strength: Strength) -> Trial {
        let powers: Vec<Vec<f64>> = (0..self.rooms.len())
            .map(|out| {
                let taps = self.design(|spot| spot != out, strength, 0.0, TRIAL_STEPS);
                played(&self.rooms[out], Some(&taps))
            })
            .collect();
        let after = powers.iter().map(|p| self.smoother.unevenness(p)).collect();
        Trial {
            strength,
            powers,
            after,
            new_seat: self.leave_seats_out(strength),
        }
    }

    fn leave_seats_out(&self, strength: Strength) -> Option<f64> {
        let mut seats = self.seats.clone();
        seats.sort_unstable();
        seats.dedup();
        if seats.len() < 3 || seats.len() == self.seats.len() {
            return None;
        }
        let ratios: Vec<f64> = seats
            .iter()
            .flat_map(|seat| {
                let taps =
                    self.design(|spot| self.seats[spot] != *seat, strength, 0.0, TRIAL_STEPS);
                (0..self.rooms.len())
                    .filter(|spot| self.seats[*spot] == *seat)
                    .map(|spot| {
                        let power = played(&self.rooms[spot], Some(&taps));
                        self.smoother.unevenness(&power) / self.before[spot]
                    })
                    .collect::<Vec<_>>()
            })
            .collect();
        Some(mean(&ratios))
    }

    /// Average over spots, in dB over the target and the untouched sound's mean level.
    fn curve(&self, after: Option<&[Vec<f64>]>) -> Curve {
        let average = |powers: &[Vec<f64>]| -> Vec<f64> {
            let sum: Vec<f64> = (0..BINS)
                .map(|bin| powers.iter().map(|power| power[bin]).sum::<f64>())
                .collect();
            self.smoother.smooth(&sum).iter().map(|x| db(*x)).collect()
        };
        let untouched: Vec<Vec<f64>> = self.rooms.iter().map(|room| played(room, None)).collect();
        let before = average(&untouched);
        let level = mean(&before);
        let round = |values: Vec<f64>| -> Vec<f64> {
            values
                .iter()
                .map(|x| ((x - level) * 100.0).round() / 100.0)
                .collect()
        };
        Curve {
            hz: self
                .smoother
                .hz
                .iter()
                .map(|hz| (hz * 100.0).round() / 100.0)
                .collect(),
            predicted_after_db: round(after.map_or_else(|| before.clone(), average)),
            before_db: round(before),
        }
    }
}

/// Designs one correction for all seats.
pub fn solve(layout: Layout, measurements: &[Measurement]) -> Result<Solution, SolveError> {
    if measurements.len() < MIN_SPOTS {
        return Err(SolveError::TooFewSpots {
            got: measurements.len(),
        });
    }
    if let Some(m) = measurements.iter().find(|m| !fits(layout, m)) {
        return Err(SolveError::WrongShape {
            seat: m.seat,
            spot: m.spot,
        });
    }
    let smoother = Smoother::new();
    let bench = Bench {
        layout,
        rooms: measurements
            .iter()
            .map(|m| spectra(&m.responses, ROOM_BINS))
            .collect(),
        seats: measurements.iter().map(|m| m.seat).collect(),
        before: measurements
            .iter()
            .map(|m| unevenness(&smoother, &m.responses))
            .collect(),
        smoother,
    };

    let mut trials: Vec<Trial> = STRENGTHS
        .into_iter()
        .map(|strength| bench.trial(strength))
        .collect();
    trials.sort_by(|a, b| a.score(&bench.before).total_cmp(&b.score(&bench.before)));

    let edges = low_edges(&bench.rooms, layout.lfe());
    trials.retain(|trial| trial.helps(&bench.before, &bench.seats));
    let best = trials.into_iter().find_map(|trial| {
        let filters = bench.finish(trial.strength, &edges)?;
        Some((trial, filters))
    });
    let (filters, after, powers) = match best {
        Some((trial, filters)) => (Some(filters), trial.after, Some(trial.powers)),
        None => (None, bench.before.clone(), None),
    };
    let before = per_seat(
        bench
            .seats
            .iter()
            .copied()
            .zip(bench.before.iter().copied()),
    );
    let after = per_seat(bench.seats.iter().copied().zip(after));
    Ok(Solution {
        report: Report {
            layout,
            corrects: filters.is_some(),
            seats: before
                .into_iter()
                .zip(after)
                .map(|((seat, before_db), (_, predicted_after_db))| SeatReport {
                    seat,
                    before_db,
                    predicted_after_db,
                    measured_after_db: None,
                })
                .collect(),
            curve: bench.curve(powers.as_deref()),
        },
        filters: filters.unwrap_or_else(|| FilterMatrix::identity(layout.channels(), limits::TAPS)),
    })
}

fn fits(layout: Layout, measurement: &Measurement) -> bool {
    let impulses = &measurement.responses.impulses;
    impulses.len() == layout.channels()
        && impulses.iter().all(|impulse| {
            impulse.len() <= SAMPLE_RATE as usize
                && impulse.iter().all(|x| x.is_finite())
                && impulse.iter().any(|x| *x != 0.0)
        })
}
