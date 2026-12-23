use std::{fmt, str::FromStr};

use serde::{Deserialize, Serialize};

/// Speaker layout. Channels are in the order FFmpeg uses for the same layout name.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Layout {
    #[serde(rename = "2.0")]
    Stereo,
    #[serde(rename = "5.1")]
    Surround51,
    #[serde(rename = "7.1")]
    Surround71,
}

impl Layout {
    pub const ALL: [Layout; 3] = [Layout::Stereo, Layout::Surround51, Layout::Surround71];

    pub fn channel_names(self) -> &'static [&'static str] {
        match self {
            Layout::Stereo => &["FL", "FR"],
            Layout::Surround51 => &["FL", "FR", "FC", "LFE", "SL", "SR"],
            Layout::Surround71 => &["FL", "FR", "FC", "LFE", "BL", "BR", "SL", "SR"],
        }
    }

    pub fn channels(self) -> usize {
        self.channel_names().len()
    }

    /// Index of the low-frequency effects channel, if the layout has one.
    pub fn lfe(self) -> Option<usize> {
        self.channel_names().iter().position(|name| *name == "LFE")
    }

    /// Left and right channels that belong together.
    pub(crate) fn pairs(self) -> &'static [(usize, usize)] {
        match self {
            Layout::Stereo => &[(0, 1)],
            Layout::Surround51 => &[(0, 1), (4, 5)],
            Layout::Surround71 => &[(0, 1), (4, 5), (6, 7)],
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Layout::Stereo => "2.0",
            Layout::Surround51 => "5.1",
            Layout::Surround71 => "7.1",
        }
    }
}

impl fmt::Display for Layout {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnknownLayout(pub String);

impl fmt::Display for UnknownLayout {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "unknown layout {:?}, expected 2.0, 5.1 or 7.1", self.0)
    }
}

impl std::error::Error for UnknownLayout {}

impl FromStr for Layout {
    type Err = UnknownLayout;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Layout::ALL
            .into_iter()
            .find(|layout| layout.as_str() == s)
            .ok_or_else(|| UnknownLayout(s.to_owned()))
    }
}
