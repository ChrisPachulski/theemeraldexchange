//! Minimal 16-bit PCM WAV reading and writing for the description timeline.

use std::io;
use std::path::Path;

/// Decoded 16-bit PCM audio, mixed down to one channel.
#[derive(Debug, Clone, PartialEq)]
pub struct Pcm {
    pub rate: u32,
    pub samples: Vec<i16>,
}

impl Pcm {
    pub fn len_ms(&self) -> u64 {
        self.samples.len() as u64 * 1_000 / self.rate.max(1) as u64
    }
}

fn bad(msg: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.to_string())
}

/// Parse a RIFF/WAVE file holding 16-bit PCM.
pub fn parse(bytes: &[u8]) -> io::Result<Pcm> {
    if bytes.len() < 12 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return Err(bad("not a WAV file"));
    }
    let (mut rate, mut channels, mut bits, mut format) = (0u32, 0u16, 0u16, 0u16);
    let mut pos = 12;
    while pos + 8 <= bytes.len() {
        let id = &bytes[pos..pos + 4];
        let len = u32::from_le_bytes(bytes[pos + 4..pos + 8].try_into().unwrap()) as usize;
        let body_end = (pos + 8 + len).min(bytes.len());
        let body = &bytes[pos + 8..body_end];
        if id == b"fmt " && body.len() >= 16 {
            format = u16::from_le_bytes([body[0], body[1]]);
            channels = u16::from_le_bytes([body[2], body[3]]);
            rate = u32::from_le_bytes([body[4], body[5], body[6], body[7]]);
            bits = u16::from_le_bytes([body[14], body[15]]);
        } else if id == b"data" {
            if format != 1 || bits != 16 || channels == 0 || rate == 0 {
                return Err(bad("only 16-bit PCM WAV is supported"));
            }
            let ch = channels as usize;
            let samples = body
                .chunks_exact(2 * ch)
                .map(|frame| {
                    let sum: i32 = frame
                        .chunks_exact(2)
                        .map(|s| i16::from_le_bytes([s[0], s[1]]) as i32)
                        .sum();
                    (sum / ch as i32) as i16
                })
                .collect();
            return Ok(Pcm { rate, samples });
        }
        pos = body_end + (len & 1);
    }
    Err(bad("no data chunk"))
}

pub fn read(path: &Path) -> io::Result<Pcm> {
    parse(&std::fs::read(path)?)
}

/// Encode as a mono 16-bit PCM WAV file.
pub fn encode(pcm: &Pcm) -> Vec<u8> {
    let data_len = (pcm.samples.len() * 2) as u32;
    let mut out = Vec::with_capacity(44 + data_len as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data_len).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&pcm.rate.to_le_bytes());
    out.extend_from_slice(&(pcm.rate * 2).to_le_bytes());
    out.extend_from_slice(&2u16.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
    for s in &pcm.samples {
        out.extend_from_slice(&s.to_le_bytes());
    }
    out
}

/// Lay clips on one silent timeline of `duration_ms`. Each clip starts at its
/// own offset; clips must share `rate`. Anything past the end is cut.
pub fn timeline(rate: u32, duration_ms: u64, clips: &[(u64, &Pcm)]) -> io::Result<Pcm> {
    let total = (duration_ms as u128 * rate as u128 / 1_000) as usize;
    let mut samples = vec![0i16; total];
    for (start_ms, clip) in clips {
        if clip.rate != rate {
            return Err(bad("clips have different sample rates"));
        }
        let at = (*start_ms as u128 * rate as u128 / 1_000) as usize;
        for (i, s) in clip.samples.iter().enumerate() {
            match samples.get_mut(at + i) {
                Some(slot) => *slot = slot.saturating_add(*s),
                None => break,
            }
        }
    }
    Ok(Pcm { rate, samples })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_and_length() {
        let pcm = Pcm {
            rate: 22_050,
            samples: (0..22_050).map(|i| (i % 300) as i16).collect(),
        };
        let back = parse(&encode(&pcm)).unwrap();
        assert_eq!(back, pcm);
        assert_eq!(back.len_ms(), 1_000);
    }

    #[test]
    fn stereo_is_mixed_down_and_junk_is_refused() {
        let mut bytes = encode(&Pcm {
            rate: 8_000,
            samples: vec![100, 300, -50, 50],
        });
        bytes[22] = 2; // two channels: the four samples become two frames
        bytes[32] = 4;
        assert_eq!(parse(&bytes).unwrap().samples, vec![200, 0]);
        assert!(parse(b"RIFFxxxxWAVE").is_err());
        assert!(parse(b"nope").is_err());
    }

    #[test]
    fn timeline_places_clips_at_their_start() {
        let clip = Pcm {
            rate: 1_000,
            samples: vec![7; 100],
        };
        let t = timeline(1_000, 1_000, &[(200, &clip), (950, &clip)]).unwrap();
        assert_eq!(t.samples.len(), 1_000);
        assert_eq!(t.samples[199], 0);
        assert_eq!(t.samples[200], 7);
        assert_eq!(t.samples[299], 7);
        assert_eq!(t.samples[300], 0);
        assert_eq!(t.samples[999], 7); // cut at the end, no panic
        let other = Pcm {
            rate: 2_000,
            samples: vec![1],
        };
        assert!(timeline(1_000, 1_000, &[(0, &other)]).is_err());
    }
}
