//! Room correction as ffmpeg plays it: the FIR matrix a profile stores, its
//! wire form in the transcoder grant, and the filter graph that applies it.
//! Shared by media-core (test programme of a verify session) and the
//! transcoder (films), so both run the sound through the same graph.
//!
//! The graph convolves every non-silent input/output pair in ONE `afir`:
//! `pan` copies each source channel once per pair, `afir` filters pair `k`
//! with channel `k` of an impulse-response WAV, and a second `pan` sums the
//! pairs into the speakers.
//!
//! `afir` rescales its impulse responses by default, and the option that
//! turns this off differs between ffmpeg releases. Every response is therefore
//! stored with an absolute sum of 1, which makes that rescaling a no-op, and
//! its real gain is applied in the second `pan`.

use std::fmt::Write as _;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use room_correction::SAMPLE_RATE;
pub use room_correction::{FilterMatrix, Layout};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::capability::ClientCaps;
use crate::models::AudioTrack;

/// Longest filter accepted from the database or the wire.
pub const MAX_TAPS: usize = 32_768;
/// Longest filter delay accepted: one second.
const MAX_LATENCY: usize = SAMPLE_RATE as usize;

/// Limiter look-ahead. `alimiter` delays the sound by `attack` less one sample.
const LIMITER_ATTACK_MS: usize = 5;
const LIMITER_DELAY: usize = SAMPLE_RATE as usize * LIMITER_ATTACK_MS / 1000 - 1;
/// About -1 dBFS, which leaves AAC room to overshoot.
const LIMITER_CEILING: f32 = 0.891;

/// One input channel's contribution to one speaker.
#[derive(Clone, Debug, PartialEq)]
struct Pair {
    input: usize,
    output: usize,
    /// Absolute sum of the real filter; `taps` is divided by it.
    gain: f32,
    taps: Vec<f32>,
}

/// A profile's filters, ready to play. Equality is by content digest, so two
/// transcode plans compare equal only for the same filters.
#[derive(Clone, Debug)]
pub struct RoomMatrix {
    layout: Layout,
    taps: usize,
    latency: usize,
    pairs: Vec<Pair>,
    digest: String,
}

impl PartialEq for RoomMatrix {
    fn eq(&self, other: &Self) -> bool {
        self.digest == other.digest
    }
}

impl Eq for RoomMatrix {}

/// The matrix in the transcoder grant and in `room_profiles`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RoomWire {
    pub layout: Layout,
    pub taps: usize,
    pub latency_samples: usize,
    /// `[input, output]` of each stored filter; absent pairs are silent.
    pub pairs: Vec<[usize; 2]>,
    /// The filters in `pairs` order, little-endian f32, base64.
    pub filters: String,
}

impl RoomMatrix {
    /// `Err` when the shape does not fit the layout or a value is not finite.
    pub fn new(layout: Layout, matrix: &FilterMatrix) -> Result<Self, String> {
        let n = layout.channels();
        if matrix.inputs != n || matrix.outputs != n {
            return Err(format!(
                "{}x{} filters for layout {layout}",
                matrix.inputs, matrix.outputs
            ));
        }
        if matrix.data.len() != n * n * matrix.taps {
            return Err("filter data does not match its shape".into());
        }
        let pairs = (0..n)
            .flat_map(|i| (0..n).map(move |o| (i, o)))
            .map(|(i, o)| (i, o, matrix.filter(i, o).to_vec()))
            .collect();
        Self::build(layout, matrix.taps, matrix.latency_samples, pairs)
    }

    /// From stored parts: `filters` holds one filter per entry of `pairs`.
    pub fn from_parts(
        layout: Layout,
        taps: usize,
        latency: usize,
        pairs: &[[usize; 2]],
        filters: &[u8],
    ) -> Result<Self, String> {
        let n = layout.channels();
        if taps == 0 || taps > MAX_TAPS {
            return Err(format!("{taps} taps"));
        }
        if pairs.len() > n * n || filters.len() != pairs.len() * taps * 4 {
            return Err("filter data does not match its shape".into());
        }
        let mut seen = vec![false; n * n];
        for &[i, o] in pairs {
            if i >= n || o >= n || std::mem::replace(&mut seen[i * n + o], true) {
                return Err(format!("bad channel pair {i},{o}"));
            }
        }
        let pairs = pairs
            .iter()
            .zip(filters.chunks_exact(taps * 4))
            .map(|(&[i, o], raw)| {
                let taps = raw
                    .chunks_exact(4)
                    .map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]]))
                    .collect();
                (i, o, taps)
            })
            .collect();
        Self::build(layout, taps, latency, pairs)
    }

    fn build(
        layout: Layout,
        taps: usize,
        latency: usize,
        raw: Vec<(usize, usize, Vec<f32>)>,
    ) -> Result<Self, String> {
        if taps == 0 || taps > MAX_TAPS {
            return Err(format!("{taps} taps"));
        }
        if latency > MAX_LATENCY {
            return Err(format!("{latency} samples of latency"));
        }
        let mut hash = Sha256::new();
        hash.update(layout.as_str());
        hash.update((latency as u64).to_le_bytes());
        hash.update((taps as u64).to_le_bytes());
        let mut pairs = Vec::new();
        for (input, output, taps) in raw {
            if taps.iter().any(|t| !t.is_finite()) {
                return Err(format!("filter {input},{output} is not finite"));
            }
            let sum: f64 = taps.iter().map(|t| f64::from(t.abs())).sum();
            if sum == 0.0 {
                continue;
            }
            hash.update([input as u8, output as u8]);
            for t in &taps {
                hash.update(t.to_le_bytes());
            }
            pairs.push(Pair {
                input,
                output,
                gain: sum as f32,
                taps: taps.iter().map(|t| (f64::from(*t) / sum) as f32).collect(),
            });
        }
        if pairs.is_empty() {
            return Err("every filter is silent".into());
        }
        let digest = hash
            .finalize()
            .iter()
            .take(16)
            .fold(String::with_capacity(32), |mut s, b| {
                let _ = write!(s, "{b:02x}");
                s
            });
        Ok(RoomMatrix {
            layout,
            taps,
            latency,
            pairs,
            digest,
        })
    }

    pub fn from_wire(wire: &RoomWire) -> Result<Self, String> {
        let raw = BASE64
            .decode(&wire.filters)
            .map_err(|e| format!("filters: {e}"))?;
        Self::from_parts(
            wire.layout,
            wire.taps,
            wire.latency_samples,
            &wire.pairs,
            &raw,
        )
    }

    pub fn layout(&self) -> Layout {
        self.layout
    }

    /// Hex content hash; identifies these filters in plans and cache names.
    pub fn digest(&self) -> &str {
        &self.digest
    }

    /// The impulse responses as a 48 kHz float WAV, one channel per pair.
    pub fn impulse_wav(&self) -> Vec<u8> {
        let mut samples = Vec::with_capacity(self.taps * self.pairs.len());
        for t in 0..self.taps {
            samples.extend(self.pairs.iter().map(|p| p.taps[t]));
        }
        float_wav(self.pairs.len(), &samples)
    }

    /// Filter graph from `source` (a stream of `source_channels` channels) and
    /// `impulses` (the [`impulse_wav`](Self::impulse_wav) stream) to `out`,
    /// both labels without brackets. The filters' delay is cut off the front,
    /// so sound and picture keep their offset.
    ///
    /// `tag` keeps the inner labels of several graphs in one command apart.
    pub fn graph(
        &self,
        source: &str,
        source_channels: i64,
        impulses: &str,
        out: &str,
        tag: usize,
    ) -> String {
        let used: Vec<(usize, &Pair, &str)> = self
            .pairs
            .iter()
            .enumerate()
            .filter_map(|(k, p)| {
                let name = self.layout.channel_names()[p.input];
                source_mix(self.layout, name, source_channels).map(|mix| (k, p, mix))
            })
            .collect();
        let names = self.layout.channel_names();
        let speakers: Vec<&str> = match self.layout {
            Layout::Stereo => names.to_vec(),
            // ffmpeg's `5.1`, the layout AAC encodes, calls the surrounds BL/BR.
            Layout::Surround51 => vec!["FL", "FR", "FC", "LFE", "BL", "BR"],
            Layout::Surround71 => names.to_vec(),
        };
        let delay = self.latency + LIMITER_DELAY;

        let mut g = String::new();
        let mut impulse_label = impulses.to_string();
        if used.len() < self.pairs.len() {
            // This source leaves some inputs silent: don't convolve them.
            impulse_label = format!("room{tag}i");
            let _ = write!(g, "[{impulses}]pan={}C", used.len());
            for (c, (k, _, _)) in used.iter().enumerate() {
                let _ = write!(g, "|c{c}=c{k}");
            }
            let _ = write!(g, "[{impulse_label}];");
        }
        // The pad gives the end of the track what the cut takes from the front.
        let _ = write!(
            g,
            "[{source}]aresample={SAMPLE_RATE},apad=pad_len={delay},pan={}C",
            used.len()
        );
        for (c, (_, _, mix)) in used.iter().enumerate() {
            let _ = write!(g, "|c{c}={mix}");
        }
        let _ = write!(g, "[room{tag}a];[room{tag}a][{impulse_label}]afir,pan=");
        g.push_str(match self.layout {
            Layout::Stereo => "stereo",
            Layout::Surround51 => "5.1",
            Layout::Surround71 => "7.1",
        });
        for (o, speaker) in speakers.iter().enumerate() {
            let sum: Vec<String> = used
                .iter()
                .enumerate()
                .filter(|(_, (_, p, _))| p.output == o)
                .map(|(c, (_, p, _))| format!("{:.9}*c{c}", p.gain))
                .collect();
            if sum.is_empty() {
                let _ = write!(g, "|{speaker}=0*c0");
            } else {
                let _ = write!(g, "|{speaker}={}", sum.join("+"));
            }
        }
        let _ = write!(
            g,
            ",alimiter=limit={LIMITER_CEILING}:attack={LIMITER_ATTACK_MS}:release=50:level=0,\
             atrim=start_sample={delay},asetpts=PTS-{delay}/SR/TB[{out}]"
        );
        g
    }
}

/// What a source with `channels` channels feeds into profile input `name`, as
/// a `pan` expression, or `None` when it has nothing for that input. `pan`
/// ignores named channels the source lacks, so `SL+BL` finds the surrounds of
/// both `5.1` and `5.1(side)`. Fold-down gains are those of ffmpeg's `-ac 2`,
/// so the corrected sound has the balance of the original.
fn source_mix(layout: Layout, name: &str, channels: i64) -> Option<&'static str> {
    if layout == Layout::Stereo {
        return Some(match (name, channels) {
            (_, 1) => "0.707107*FC",
            (_, 2) if name == "FL" => "FL",
            (_, 2) => "FR",
            ("FL", _) => "FL+0.707107*FC+0.707107*SL+0.707107*BL+0.5*BC+FLC",
            _ => "FR+0.707107*FC+0.707107*SR+0.707107*BR+0.5*BC+FRC",
        });
    }
    let surrounds = channels > 3;
    match name {
        "FL" if channels > 1 => Some("FL+FLC"),
        "FR" if channels > 1 => Some("FR+FRC"),
        "FC" if channels != 2 => Some("FC"),
        "LFE" if channels > 2 => Some("LFE"),
        _ if !surrounds => None,
        // Both pairs into one: sides at full level, backs 3 dB down.
        "SL" if layout == Layout::Surround51 && channels > 7 => Some("SL+0.707107*BL"),
        "SR" if layout == Layout::Surround51 && channels > 7 => Some("SR+0.707107*BR"),
        "SL" if layout == Layout::Surround51 => Some("SL+BL+0.707107*BC"),
        "SR" if layout == Layout::Surround51 => Some("SR+BR+0.707107*BC"),
        // A 5.1 film's one surround pair belongs in the side speakers of a 7.1
        // room, whatever its codec calls it.
        "SL" if channels < 8 => Some("SL+BL"),
        "SR" if channels < 8 => Some("SR+BR"),
        "SL" => Some("SL"),
        "SR" => Some("SR"),
        "BL" if channels > 7 => Some("BL"),
        "BR" if channels > 7 => Some("BR"),
        "BL" if channels == 7 => Some("0.707107*BC"),
        "BR" if channels == 7 => Some("0.707107*BC"),
        _ => None,
    }
}

/// A 48 kHz float WAV from interleaved samples.
pub fn float_wav(channels: usize, samples: &[f32]) -> Vec<u8> {
    let data = samples.len() * 4;
    let mut w = Vec::with_capacity(58 + data);
    let frame = (channels * 4) as u16;
    w.extend(b"RIFF");
    w.extend((50 + data as u32).to_le_bytes());
    w.extend(b"WAVEfmt ");
    w.extend(18u32.to_le_bytes());
    w.extend(3u16.to_le_bytes());
    w.extend((channels as u16).to_le_bytes());
    w.extend(SAMPLE_RATE.to_le_bytes());
    w.extend((SAMPLE_RATE * u32::from(frame)).to_le_bytes());
    w.extend(frame.to_le_bytes());
    w.extend(32u16.to_le_bytes());
    w.extend(0u16.to_le_bytes());
    w.extend(b"fact");
    w.extend(4u32.to_le_bytes());
    w.extend(((samples.len() / channels) as u32).to_le_bytes());
    w.extend(b"data");
    w.extend((data as u32).to_le_bytes());
    for s in samples {
        w.extend(s.to_le_bytes());
    }
    w
}

/// AAC bitrate for a corrected track in this layout (kbps).
pub fn aac_kbps(layout: Layout) -> u32 {
    match layout {
        Layout::Stereo => 256,
        Layout::Surround51 => 512,
        Layout::Surround71 => 640,
    }
}

/// Can this track be corrected at all? Needs a known, mappable channel count.
pub fn track_fits(track: &AudioTrack) -> bool {
    track.channels.is_some_and(|c| (1..=8).contains(&c))
}

/// Can this client play every speaker of the profile? A profile's speakers
/// are designed together, so one with more channels than the client accepts
/// does not fit: dropping or folding its outputs would undo the design.
/// Browsers take two (surround AAC freezes Chrome and Firefox) unless they
/// probed more; AVPlayer takes all.
pub fn client_fits(layout: Layout, caps: &ClientCaps) -> bool {
    caps.native_hls || layout.channels() as i64 <= caps.aac_max_channels.max(2)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn delta(layout: Layout) -> RoomMatrix {
        let mut m = FilterMatrix::identity(layout.channels(), 4);
        m.latency_samples = 1;
        RoomMatrix::new(layout, &m).unwrap()
    }

    fn wire(m: &FilterMatrix, layout: Layout) -> RoomWire {
        let n = layout.channels();
        RoomWire {
            layout,
            taps: m.taps,
            latency_samples: m.latency_samples,
            pairs: (0..n).flat_map(|i| (0..n).map(move |o| [i, o])).collect(),
            filters: BASE64.encode(
                m.data
                    .iter()
                    .flat_map(|f| f.to_le_bytes())
                    .collect::<Vec<u8>>(),
            ),
        }
    }

    #[test]
    fn stereo_graph_snapshot() {
        assert_eq!(
            delta(Layout::Stereo).graph("0:a:1", 6, "1:a:0", "out", 0),
            "[0:a:1]aresample=48000,apad=pad_len=240,pan=2C\
             |c0=FL+0.707107*FC+0.707107*SL+0.707107*BL+0.5*BC+FLC\
             |c1=FR+0.707107*FC+0.707107*SR+0.707107*BR+0.5*BC+FRC[room0a];\
             [room0a][1:a:0]afir,pan=stereo|FL=1.000000000*c0|FR=1.000000000*c1,\
             alimiter=limit=0.891:attack=5:release=50:level=0,\
             atrim=start_sample=240,asetpts=PTS-240/SR/TB[out]"
        );
    }

    #[test]
    fn a_stereo_track_in_a_surround_room_skips_the_silent_inputs() {
        let g = delta(Layout::Surround51).graph("0:a:0", 2, "1:a:0", "o", 3);
        assert!(g.starts_with("[1:a:0]pan=2C|c0=c0|c1=c1[room3i];"), "{g}");
        assert!(g.contains("|FC=0*c0|LFE=0*c0|"), "{g}");
    }

    #[test]
    fn the_wire_form_carries_the_same_filters_and_rejects_bad_ones() {
        let m = FilterMatrix::identity(2, 8);
        let w = wire(&m, Layout::Stereo);
        assert_eq!(
            RoomMatrix::from_wire(&w).unwrap(),
            RoomMatrix::new(Layout::Stereo, &m).unwrap()
        );
        let mut louder = m.clone();
        louder.data[0] = 0.5;
        assert_ne!(
            RoomMatrix::new(Layout::Stereo, &louder).unwrap(),
            RoomMatrix::new(Layout::Stereo, &m).unwrap()
        );

        let bad = |f: fn(&mut RoomWire)| {
            let mut b = w.clone();
            f(&mut b);
            RoomMatrix::from_wire(&b).is_err()
        };
        assert!(bad(|b| b.pairs[0] = [9, 0]), "channel out of range");
        assert!(bad(|b| b.pairs[0] = [0, 1]), "the same pair twice");
        assert!(bad(|b| b.taps = usize::MAX), "absurd length");
        assert!(bad(|b| b.latency_samples = usize::MAX), "absurd delay");
        assert!(bad(|b| b.filters.clear()), "no data");
        let mut nan = m.clone();
        nan.data[0] = f32::NAN;
        assert!(RoomMatrix::from_wire(&wire(&nan, Layout::Stereo)).is_err());
        let mut silent = m;
        silent.data.fill(0.0);
        assert!(RoomMatrix::new(Layout::Stereo, &silent).is_err());
    }

    #[test]
    fn surround_rooms_need_a_client_that_takes_every_speaker() {
        let caps = |native_hls, aac_max_channels| ClientCaps {
            native_hls,
            aac_max_channels,
            ..ClientCaps::default()
        };
        assert!(client_fits(Layout::Stereo, &caps(false, 2)));
        assert!(!client_fits(Layout::Surround51, &caps(false, 2)));
        assert!(client_fits(Layout::Surround51, &caps(false, 6)));
        assert!(client_fits(Layout::Surround71, &caps(true, 2)));
    }
}
