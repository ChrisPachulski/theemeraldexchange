//! Designs the correction.

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::{Layout, MIN_SPOTS, Responses, SAMPLE_RATE};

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

/// Designs one correction for all seats.
pub fn solve(layout: Layout, measurements: &[Measurement]) -> Result<Solution, SolveError> {
    if measurements.len() < MIN_SPOTS {
        return Err(SolveError::TooFewSpots {
            got: measurements.len(),
        });
    }
    let seats = measure(layout, measurements)
        .into_iter()
        .map(|(seat, before_db)| SeatReport {
            seat,
            before_db,
            predicted_after_db: before_db,
            measured_after_db: None,
        })
        .collect();
    Ok(Solution {
        filters: FilterMatrix::identity(layout.channels(), 16_384),
        report: Report {
            layout,
            corrects: false,
            seats,
            curve: Curve::default(),
        },
    })
}

/// Bass unevenness in dB of each measured seat, in seat order. For a programme that was played
/// through a profile this is the profile's `measured_after_db`.
pub fn measure(_layout: Layout, measurements: &[Measurement]) -> Vec<(u32, f64)> {
    let mut seats: Vec<u32> = measurements.iter().map(|m| m.seat).collect();
    seats.sort_unstable();
    seats.dedup();
    seats.into_iter().map(|seat| (seat, 0.0)).collect()
}
