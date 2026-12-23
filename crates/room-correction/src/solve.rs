//! Designs the correction.

use std::{fmt, ops::Range};

use serde::{Deserialize, Serialize};

use crate::{
    Layout, MIN_SPOTS, Responses, SAMPLE_RATE,
    design::{BINS, Design, Edge, ROOM_BINS, Room, Settings, low_edges, playable, played},
    dsp::{Complex64, Transform, db},
    limits,
    measure::{Smoother, bass_level, mean, per_seat, spectra},
};

/// From free to cautious. Which one a room gets is decided at spots left out of the design.
const SETTINGS: [Settings; 2] = [
    Settings {
        alone: 0.3,
        hold: 0.1,
        doubt: 0.03,
        early: 0.3,
        differing_db: 6.0,
    },
    Settings {
        alone: 0.3,
        hold: 2.0,
        doubt: 0.3,
        early: 0.3,
        differing_db: 6.0,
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

/// Unevenness of every spot, over 30 to 300 Hz and over the part the speakers can play.
struct Judged {
    whole: Vec<f64>,
    playable: Vec<f64>,
}

/// How a settings does at spots its design never saw.
struct Trial {
    settings: Settings,
    /// Power at each spot, designed from all the others.
    powers: Vec<Vec<f64>>,
    after: Judged,
    /// Mean after over before in the playable part when a whole seat is left out, if there are
    /// seats to spare.
    new_seat: Option<f64>,
}

impl Trial {
    /// Spots near a measured seat and seats that were not measured count alike.
    fn score(&self, before: &Judged) -> f64 {
        let ratio = mean_ratio(&self.after.playable, &before.playable);
        (ratio + self.new_seat.unwrap_or(ratio)) / 2.0
    }

    fn helps(&self, before: &Judged, seats: &[u32]) -> bool {
        self.new_seat.is_none_or(|ratio| ratio < 1.0) && improves(&self.after, before, seats)
    }
}

/// The README's measure alone can be won by tilting the sound towards bass that no speaker
/// plays, so every seat must gain in the playable part as well.
fn improves(after: &Judged, before: &Judged, seats: &[u32]) -> bool {
    let by_seat = |values: &[f64]| per_seat(seats.iter().copied().zip(values.iter().copied()));
    mean_ratio(&after.playable, &before.playable) <= 1.0 - SMALLEST_GAIN
        && [
            (&after.playable, &before.playable),
            (&after.whole, &before.whole),
        ]
        .into_iter()
        .all(|(after, before)| {
            by_seat(after)
                .iter()
                .zip(by_seat(before))
                .all(|((_, after), (_, before))| *after < before)
        })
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
    /// The part of the grid the speakers can play.
    playable: Range<usize>,
    before: Judged,
}

fn judge(smoother: &Smoother, playable: &Range<usize>, powers: &[Vec<f64>]) -> Judged {
    Judged {
        whole: powers.iter().map(|p| smoother.unevenness(p)).collect(),
        playable: powers
            .iter()
            .map(|p| smoother.unevenness_in(p, playable))
            .collect(),
    }
}

impl Bench {
    fn design(
        &self,
        keep: impl Fn(usize) -> bool,
        settings: Settings,
        raise_db: f64,
        steps: usize,
    ) -> Vec<f64> {
        let kept = || (0..self.rooms.len()).filter(|spot| keep(*spot));
        let rooms: Vec<Room> = kept().map(|spot| self.rooms[spot].clone()).collect();
        let edges = low_edges(&rooms, self.layout.lfe());
        Design::new(
            self.layout,
            &rooms,
            &edges,
            settings,
            raise_db,
            &self.smoother,
        )
        .run(steps)
    }

    /// The filters for all spots, or `None` if they cannot keep the limits and the bass level.
    fn finish(&self, settings: Settings, edges: &[Edge]) -> Option<FilterMatrix> {
        let boost: Vec<f64> = edges.iter().map(|edge| edge.boost_hz).collect();
        let mut raise_db = 0.0;
        for _ in 0..LEVEL_ROUNDS {
            let design = self.design(|_| true, settings, raise_db, FINAL_STEPS);
            let filters = limits::finish(&design, &boost)?;
            let moved = self.bass_moved(&filters);
            if moved.abs() <= BASS_LEVEL_ROOM_DB {
                return Some(filters);
            }
            raise_db -= moved;
        }
        None
    }

    /// How far the filters move the bass level against the midrange, averaged over all spots.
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
        let sum = |values: &mut dyn Iterator<Item = Complex64>| -> f64 {
            values.sum::<Complex64>().norm_sqr()
        };
        let moved: Vec<f64> = self
            .rooms
            .iter()
            .map(|room| {
                let before: Vec<f64> = (0..ROOM_BINS)
                    .map(|bin| sum(&mut room.iter().map(|x| x[bin])))
                    .collect();
                let after: Vec<f64> = (0..ROOM_BINS)
                    .map(|bin| {
                        sum(&mut gains
                            .iter()
                            .enumerate()
                            .map(|(pair, gain)| gain[bin] * room[pair % filters.outputs][bin]))
                    })
                    .collect();
                bass_level(&after) - bass_level(&before)
            })
            .collect();
        mean(&moved)
    }

    fn trial(&self, settings: Settings) -> Trial {
        let powers: Vec<Vec<f64>> = (0..self.rooms.len())
            .map(|out| {
                let taps = self.design(|spot| spot != out, settings, 0.0, TRIAL_STEPS);
                played(&self.rooms[out], Some(&taps))
            })
            .collect();
        let after = judge(&self.smoother, &self.playable, &powers);
        Trial {
            settings,
            powers,
            after,
            new_seat: self.leave_seats_out(settings),
        }
    }

    fn leave_seats_out(&self, settings: Settings) -> Option<f64> {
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
                    self.design(|spot| self.seats[spot] != *seat, settings, 0.0, TRIAL_STEPS);
                (0..self.rooms.len())
                    .filter(|spot| self.seats[*spot] == *seat)
                    .map(|spot| {
                        let power = played(&self.rooms[spot], Some(&taps));
                        self.smoother.unevenness_in(&power, &self.playable)
                            / self.before.playable[spot]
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
    let rooms: Vec<Room> = measurements
        .iter()
        .map(|m| spectra(&m.responses, ROOM_BINS))
        .collect();
    let edges = low_edges(&rooms, layout.lfe());
    let playable = playable(&edges, &smoother);
    let untouched: Vec<Vec<f64>> = rooms.iter().map(|room| played(room, None)).collect();
    let bench = Bench {
        layout,
        seats: measurements.iter().map(|m| m.seat).collect(),
        before: judge(&smoother, &playable, &untouched),
        playable,
        rooms,
        smoother,
    };

    let mut trials: Vec<Trial> = SETTINGS
        .into_iter()
        .map(|settings| bench.trial(settings))
        .collect();
    trials.sort_by(|a, b| a.score(&bench.before).total_cmp(&b.score(&bench.before)));

    trials.retain(|trial| trial.helps(&bench.before, &bench.seats));
    let best = trials.into_iter().find_map(|trial| {
        let filters = bench.finish(trial.settings, &edges)?;
        Some((trial, filters))
    });
    let (filters, after, powers) = match best {
        Some((trial, filters)) => (Some(filters), trial.after.whole, Some(trial.powers)),
        None => (None, bench.before.whole.clone(), None),
    };
    let before = per_seat(
        bench
            .seats
            .iter()
            .copied()
            .zip(bench.before.whole.iter().copied()),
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_better_headline_cannot_pay_for_a_worse_playable_band() {
        let judged = |whole: f64, playable: [f64; 3]| Judged {
            whole: vec![whole; 3],
            playable: playable.to_vec(),
        };
        let before = judged(18.0, [4.5; 3]);
        assert!(!improves(&judged(14.0, [7.7; 3]), &before, &[1, 2, 3]));
        // One seat that loses is enough, and so is a loss on the README's measure.
        assert!(!improves(
            &judged(14.0, [2.0, 2.0, 4.6]),
            &before,
            &[1, 2, 3]
        ));
        assert!(!improves(&judged(18.1, [2.0; 3]), &before, &[1, 2, 3]));
        assert!(improves(&judged(17.9, [2.0; 3]), &before, &[1, 2, 3]));
    }

    #[test]
    fn a_design_is_not_judged_below_what_the_speakers_play() {
        let smoother = Smoother::new();
        let playable = playable(
            &[60.0, 75.0].map(|plays_hz| Edge {
                plays_hz,
                boost_hz: 90.0,
            }),
            &smoother,
        );
        assert!((60.0..62.0).contains(&smoother.hz[playable.start]));
        assert_eq!(playable.end, smoother.hz.len());
    }
}
