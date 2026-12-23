//! What the tuner pretends to be: its identity, ports, channels and fault plan.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::fault::FaultPlan;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Channel {
    /// Virtual channel, e.g. "5.1".
    pub guide_number: String,
    pub guide_name: String,
    /// The recorded transport stream to loop. Only a `drm` entry may omit it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<PathBuf>,
    /// As lineup.json reports it: MPEG2, H264, HEVC.
    #[serde(default = "mpeg2")]
    pub video_codec: String,
    /// As lineup.json reports it: AC3, AAC, AC4.
    #[serde(default = "ac3")]
    pub audio_codec: String,
    #[serde(default)]
    pub hd: bool,
    /// A protected entry: listed with `DRM: 1`, and every tune answers 811.
    #[serde(default)]
    pub drm: bool,
    /// What status.json reports while tuned, Hz (made up when absent).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frequency: Option<u64>,
    /// Its programme number on `frequency`. Channels that have both are sent
    /// together by `/auto/ch<frequency>`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub program: Option<u16>,
}

fn mpeg2() -> String {
    "MPEG2".into()
}
fn ac3() -> String {
    "AC3".into()
}

impl Channel {
    pub fn new(guide_number: &str, guide_name: &str, file: impl Into<PathBuf>) -> Channel {
        Channel {
            guide_number: guide_number.into(),
            guide_name: guide_name.into(),
            file: Some(file.into()),
            video_codec: mpeg2(),
            audio_codec: ac3(),
            hd: true,
            drm: false,
            frequency: None,
            program: None,
        }
    }
}

/// What `/auto/ch<Hz>` does. Which of these a real device does is not known.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WholeFrequency {
    /// Every programme on the frequency.
    #[default]
    All,
    /// Only the first one, as `/auto/v` would send it.
    FirstOnly,
    /// 404.
    Refuse,
}

/// Where in the loop a new viewer starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Join {
    /// Like a broadcast: at wall clock modulo the file's duration, mid-GOP as it falls.
    #[default]
    Live,
    /// At the first packet of the file. For byte-for-byte repeatable tests only.
    FileStart,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Xtream {
    pub username: String,
    pub password: String,
}

impl Default for Xtream {
    fn default() -> Self {
        Xtream {
            username: "softtuner".into(),
            password: "softtuner".into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Config {
    /// Address every socket binds to.
    pub bind: String,
    /// discover/lineup/status and the Xtream paths. A real device uses 80. 0 picks a free port.
    pub http_port: u16,
    /// `/auto/v…` and `/tunerN/v…`. A real device uses 5004. 0 picks a free port.
    pub stream_port: u16,
    /// UDP discovery. A real device uses 65001. 0 picks a free port, null turns it off.
    /// Failing to bind is logged and otherwise ignored.
    pub discovery_port: Option<u16>,
    /// Host put in the URLs the tuner hands out. Default: the Host a request named.
    pub advertise_host: Option<String>,
    pub tuner_count: usize,
    /// Eight hex digits.
    pub device_id: String,
    pub friendly_name: String,
    pub model_number: String,
    /// How long a simulated channel scan takes.
    pub scan_seconds: f64,
    pub channels: Vec<Channel>,
    pub whole_frequency: WholeFrequency,
    pub faults: FaultPlan,
    pub xtream: Xtream,
    pub join: Join,
    /// The broadcast's time zero, Unix milliseconds. Default: the Unix epoch,
    /// so the loop position depends only on the wall clock.
    pub epoch_unix_ms: u64,
    /// Added to every PCR/PTS/DTS, seconds (e.g. to park a stream just below the 26.5 h wrap).
    pub timestamp_offset_seconds: f64,
    /// Ground-truth JSONL log (appended).
    pub log: Option<PathBuf>,
    /// On a `die` fault, exit the process instead of stopping the listeners. The binary sets it.
    #[serde(skip)]
    pub exit_on_die: bool,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            bind: "127.0.0.1".into(),
            http_port: 0,
            stream_port: 0,
            discovery_port: Some(65001),
            advertise_host: None,
            tuner_count: 2,
            device_id: "50F7C0DE".into(),
            friendly_name: "softtuner (software test tuner)".into(),
            model_number: "SOFTTUNER".into(),
            scan_seconds: 10.0,
            channels: Vec::new(),
            whole_frequency: WholeFrequency::default(),
            faults: FaultPlan::default(),
            xtream: Xtream::default(),
            join: Join::Live,
            epoch_unix_ms: 0,
            timestamp_offset_seconds: 0.0,
            log: None,
            exit_on_die: false,
        }
    }
}

impl Config {
    pub fn device_id_u32(&self) -> Result<u32, String> {
        (self.device_id.len() == 8)
            .then(|| u32::from_str_radix(&self.device_id, 16).ok())
            .flatten()
            .ok_or_else(|| format!("device_id {:?} is not eight hex digits", self.device_id))
    }

    pub fn validate(&self) -> Result<(), String> {
        self.device_id_u32()?;
        if self.tuner_count == 0 || self.tuner_count > 16 {
            return Err("tuner_count must be 1..=16".into());
        }
        if !self.scan_seconds.is_finite() || self.scan_seconds < 0.0 {
            return Err("scan_seconds must be zero or more".into());
        }
        for (i, c) in self.channels.iter().enumerate() {
            if c.guide_number.is_empty()
                || !c
                    .guide_number
                    .chars()
                    .all(|ch| ch.is_ascii_digit() || ch == '.')
            {
                return Err(format!(
                    "channel {i}: guide_number {:?} is not like \"5.1\"",
                    c.guide_number
                ));
            }
            if self.channels[..i]
                .iter()
                .any(|o| o.guide_number == c.guide_number)
            {
                return Err(format!(
                    "channel {i}: guide_number {} is listed twice",
                    c.guide_number
                ));
            }
            if c.file.is_none() && !c.drm {
                return Err(format!("channel {}: needs a `file`", c.guide_number));
            }
            if let Some(n) = c.program {
                let twice = self.channels[..i]
                    .iter()
                    .any(|o| o.frequency == c.frequency && o.program == c.program);
                if c.frequency.is_none() || !(1..=100).contains(&n) || twice {
                    return Err(format!(
                        "channel {}: `program` needs a `frequency` and a number from 1 to 100 of its own there",
                        c.guide_number
                    ));
                }
            }
        }
        self.faults.validate()?;
        for (i, f) in self.faults.faults.iter().enumerate() {
            if let Some(c) = &f.channel
                && !self.channels.iter().any(|ch| ch.guide_number == *c)
            {
                return Err(format!("fault {i}: no channel {c}"));
            }
        }
        Ok(())
    }

    /// Parse a JSON config; relative channel files and the log resolve against `dir`.
    pub fn from_json(text: &str, dir: &std::path::Path) -> Result<Config, String> {
        let mut cfg: Config = serde_json::from_str(text).map_err(|e| format!("config: {e}"))?;
        for c in &mut cfg.channels {
            if let Some(f) = &mut c.file
                && f.is_relative()
            {
                *f = dir.join(&*f);
            }
        }
        Ok(cfg)
    }
}
