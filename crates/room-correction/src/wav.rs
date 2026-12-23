use std::{
    fmt,
    io::{Read, Seek, Write},
};

use crate::{Layout, SAMPLE_RATE, period};

#[derive(Debug)]
pub enum WavError {
    Wav(hound::Error),
    /// Not 48 kHz mono.
    Format {
        rate: u32,
        channels: u16,
    },
}

impl fmt::Display for WavError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            WavError::Wav(error) => write!(f, "{error}"),
            WavError::Format { rate, channels } => write!(
                f,
                "expected 48000 Hz mono, got {rate} Hz with {channels} channels"
            ),
        }
    }
}

impl std::error::Error for WavError {}

impl From<hound::Error> for WavError {
    fn from(error: hound::Error) -> Self {
        WavError::Wav(error)
    }
}

/// Reads a 48 kHz mono recording, integer or float, to samples in -1..=1.
pub fn read_mono(reader: impl Read) -> Result<Vec<f32>, WavError> {
    let mut wav = hound::WavReader::new(reader)?;
    let spec = wav.spec();
    if spec.sample_rate != SAMPLE_RATE || spec.channels != 1 {
        return Err(WavError::Format {
            rate: spec.sample_rate,
            channels: spec.channels,
        });
    }
    let samples: Result<Vec<f32>, _> = match spec.sample_format {
        hound::SampleFormat::Float => wav.samples::<f32>().collect(),
        hound::SampleFormat::Int => {
            let full_scale = (1_i64 << (spec.bits_per_sample - 1)) as f32;
            wav.samples::<i32>()
                .map(|s| s.map(|s| s as f32 / full_scale))
                .collect()
        }
    };
    Ok(samples?)
}

/// Writes one period of the test programme as 32-bit float WAV.
pub fn write_period(layout: Layout, writer: impl Write + Seek) -> Result<(), WavError> {
    let channels = period(layout);
    let spec = hound::WavSpec {
        channels: layout.channels() as u16,
        sample_rate: SAMPLE_RATE,
        bits_per_sample: 32,
        sample_format: hound::SampleFormat::Float,
    };
    let mut wav = hound::WavWriter::new(writer, spec)?;
    for n in 0..channels[0].len() {
        for channel in &channels {
            wav.write_sample(channel[n])?;
        }
    }
    wav.finalize()?;
    Ok(())
}
