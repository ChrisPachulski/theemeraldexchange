//! The written description: one line per gap, each with its proving frame.

use serde::{Deserialize, Serialize};

/// One described line.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Line {
    pub id: u32,
    /// When the voice starts.
    pub start_ms: u64,
    /// What the voice says.
    pub text: String,
    /// Film time of the frame that shows what the line says.
    pub frame_ms: Option<u64>,
    /// Stored picture of that frame, relative to the script.
    #[serde(default)]
    pub frame: Option<String>,
    /// Voiced clip, relative to the script; set by `tools/voice.py`.
    #[serde(default)]
    pub audio: Option<String>,
    /// Measured length of the voiced clip.
    #[serde(default)]
    pub audio_ms: Option<u64>,
}

/// A film's whole description.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Script {
    pub film: String,
    pub lines: Vec<Line>,
}

/// A name the film itself has given, and when.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Name {
    pub name: String,
    /// First moment the film says or shows the name. A line may use the name
    /// only from here on; before it, the viewer has not been told either.
    pub first_ms: u64,
    /// `dialogue`, `onscreen` or `credits`.
    pub source: String,
    /// The words heard or read that give the name.
    #[serde(default)]
    pub quote: String,
}

/// How many words the voice has to say.
pub fn word_count(text: &str) -> u32 {
    text.split_whitespace()
        .filter(|w| w.chars().any(char::is_alphanumeric))
        .count() as u32
}
