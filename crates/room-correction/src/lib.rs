//! Room correction from phone recordings of a looping test programme.
//!
//! [`period`] makes the sound the TV plays, [`analyze_capture`] turns one recording into
//! impulse responses, and [`solve()`] designs a safe `inputs x outputs` FIR matrix for all seats.
//! The contract (measuring, limits, the measure) is in this crate's README.

mod capture;
mod design;
mod dsp;
mod layout;
mod limits;
mod measure;
mod signal;
mod solve;
mod wav;

pub use capture::{Capture, Problem, Responses, SpeakerLevel, analyze_capture};
pub use layout::{Layout, UnknownLayout};
pub use measure::measure;
pub use signal::{period, period_samples, period_seconds, record_seconds};
pub use solve::{
    Curve, FilterMatrix, Measurement, Report, SeatReport, Solution, SolveError, solve,
};
pub use wav::{WavError, read_mono, write_period};

/// The only sample rate the crate reads, designs for and writes.
pub const SAMPLE_RATE: u32 = 48_000;

/// Fewest accepted recordings [`solve()`] works from.
pub const MIN_SPOTS: usize = 3;
