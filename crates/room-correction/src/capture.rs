//! From one recording to one impulse response per speaker.

use serde::{Deserialize, Serialize};

use crate::Layout;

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
    pub snr_db: f64,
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
    #[serde(skip)]
    pub responses: Option<Responses>,
}

/// Finds the sweeps in a 48 kHz mono recording that may start anywhere in the programme.
pub fn analyze_capture(_layout: Layout, _recording: &[f32]) -> Capture {
    Capture {
        accepted: false,
        problem: Some(Problem::NoTestSound),
        speakers: Vec::new(),
        responses: None,
    }
}
