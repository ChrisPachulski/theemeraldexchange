//! Skip-marker detection: the pure part. Given audio fingerprints of the
//! episodes of a show, find each episode's intro, credits and recap span.
//! `marker_pass` decodes the files and writes the markers; the `marker-eval`
//! binary runs the same code against a directory of files.
//!
//! The idea: an intro is the stretch of an episode's opening that most of its
//! season also has, wherever it sits in each episode (cold opens differ in
//! length, so the offset differs per pair). The credits are the same at the
//! closing end. A recap is audio at the very start of an episode that was
//! heard somewhere in the episodes just before it.
//!
//! The fingerprint is `dup_gate`'s hash (mono 5512 Hz PCM, the sign of the
//! change in energy between neighbouring bands, Haitsma and Kalker), run on
//! two interleaved 93 ms grids, so there is one word per 46 ms and two copies
//! of a recording are never more than a quarter hop out of step. A word keeps
//! the 16 independent bits of the gate's 32. Per file it keeps
//! * the head region, from 0 to min(35 % of the runtime, 12 min), every word;
//! * the tail region, the last min(30 %, 10 min), every word;
//! * the silent stretches of both, for edge snapping and so that digital
//!   silence (which hashes the same everywhere) is never evidence;
//! * with the recap pass on, every 4th word (one per 186 ms) of the whole
//!   file. Neighbouring words come from frames that mostly overlap, so a
//!   quarter of them keeps nearly all the information.
//!
//! Pairwise: for two regions, every relative shift is scored on every 8th
//! word; the best few shifts are then scored on every word and cut into
//! shared runs by maximum-sum segments of `(5 - differing bits)` per word, so
//! a run's edges fall where the bit error rate jumps from "same recording"
//! to the 50 % of unrelated audio.
//!
//! Consensus: an episode is compared with the rest of its season (and, in a
//! short season, the nearest episodes of neighbouring seasons). A stretch
//! counts when at least two partners share it; its edges are the median of
//! the partners' run edges, snapped to a silence within a second. Intros that
//! change mid-season need no special case: an episode simply agrees with the
//! partners that have its version. Partners that share far more than an
//! intro can be (a whole first segment of a two-segment cartoon, a duplicate
//! file) do not vote.
//!
//! Staying quiet is the default. A marker is reported only when the span has
//! a plausible length (intro 5-150 s, credits 10 s-10 min, recap 10 s-4 min),
//! is not cut off by the edge of the fingerprinted region, and its confidence
//! (partners agreeing, their bit error rate, how tightly their edges agree)
//! clears the threshold. Every other case carries a reason.

use std::collections::HashMap;
use std::sync::Arc;

use crate::dup_gate::{FRAME, HOP, SAMPLE_RATE, SILENCE_RMS, WordHasher};

/// Version of the fingerprint recipe and of the judging rules. Bumping it
/// re-fingerprints and re-judges every file once.
pub const FINGERPRINT_RULE: i64 = 1;
/// Head region length as (cap in ms, fraction of the runtime): the smaller.
pub const HEAD_PLAN: (u64, f64) = (12 * 60_000, 0.35);
/// Tail region length, same shape.
pub const TAIL_PLAN: (u64, f64) = (10 * 60_000, 0.30);
/// Files shorter than this are not judged.
pub const MIN_DURATION_MS: u64 = 180_000;
/// The whole-file fingerprint keeps one word in this many.
pub const BODY_STRIDE: usize = 4;

/// Plausible lengths, in ms.
pub const INTRO_MS: (u64, u64) = (5_000, 150_000);
pub const CREDITS_MS: (u64, u64) = (10_000, 600_000);
pub const RECAP_MS: (u64, u64) = (10_000, 240_000);
/// Confidence a span needs to be reported, unless the caller overrides it.
pub const DEFAULT_MIN_CONFIDENCE: f32 = 0.6;

/// A word scores `SCORE_T - differing bits`: positive for the same recording
/// (a re-encode differs in 0 to 4 of 16 bits), about -3 for unrelated audio.
const SCORE_T: i32 = 5;
/// Coarse search: every this many words of the first region.
const COARSE_STEP: usize = 8;
/// Running coarse score a shift needs to be looked at closely (six clean
/// samples in a row, or a dozen noisy ones).
const COARSE_MIN: i32 = 20;
/// Shifts looked at closely per pair.
const MAX_SHIFTS: usize = 8;
/// A shared run needs this many words (4 s), this score, and a bit error
/// rate no higher than `MAX_RUN_BER`.
const MIN_RUN_WORDS: usize = 86;
const MIN_RUN_SCORE: i32 = 120;
const MAX_RUN_BER: f32 = 0.30;
/// A partner must cover this much of a stretch to count as supporting it.
const SUPPORT_OVERLAP: f64 = 0.6;
/// Partners that must share a stretch, whatever the season size.
const MIN_SUPPORTERS: usize = 2;
/// Most partners one episode is compared with.
pub const MAX_PARTNERS: usize = 24;
/// A season with fewer other episodes than this borrows the nearest episodes
/// of neighbouring seasons up to this many partners.
pub(crate) const SMALL_SEASON_PARTNERS: usize = 6;
/// A silence this close to an edge takes the edge.
const SNAP_MS: u64 = 1_000;
/// Credits: a shared stretch that ends within this of the file's end runs to
/// the end; one that ends further away, up to `POST_CREDITS_MAX_MS`, is
/// followed by a post-credits scene and ends where it ends.
const END_SLACK_MS: u64 = 15_000;
const POST_CREDITS_MAX_MS: u64 = 90_000;
/// Credits: shared stretches closer together than this are one sequence.
const CREDITS_CHAIN_GAP_MS: u64 = 20_000;
/// Recap: episodes looked back at.
pub const RECAP_LOOKBACK: usize = 3;
/// Recap: a replayed clip needs this many kept words (3 s) and this score.
const CLIP_MIN_SAMPLES: usize = 16;
const CLIP_SCORE_T: i32 = 5;
const CLIP_MIN_SCORE: i32 = 28;
/// Recap: clips further apart than this are not one recap.
const RECAP_GAP_MS: u64 = 20_000;
/// Recap: a last clip shorter than this, after a gap longer than that, does
/// not extend the recap.
const RECAP_LONE_CLIP_MS: u64 = 6_000;
const RECAP_LONE_GAP_MS: u64 = 3_000;
/// Recap: the first clip must start within this of the file's start; within
/// `RECAP_LEAD_MS` the recap is taken to start at 0 (a "previously on" card).
const RECAP_LATEST_START_MS: u64 = 30_000;
const RECAP_LEAD_MS: u64 = 15_000;
/// Recap: the end of each earlier episode that is not searched (its "next
/// time" preview shows scenes of the episode being judged): this much, or 5 %
/// of its runtime when that is less.
const RECAP_SKIP_END_MS: u64 = 90_000;
/// Recap with no intro to anchor it: only this much of the head is searched.
const RECAP_UNANCHORED_MS: u64 = 300_000;

/// Samples between two words of a region: half of `dup_gate`'s hop. Two
/// hashers run interleaved, each on its own 512-sample grid, so two copies
/// of one recording are never more than a quarter hop (23 ms) out of step,
/// where one grid leaves up to half a hop and with it most of the bit errors
/// between two clean copies.
pub const FINE_HOP: usize = HOP / 2;

/// Milliseconds from a region's start to the start of word `index`.
pub fn hop_ms(index: usize) -> u64 {
    (index * FINE_HOP) as u64 * 1000 / SAMPLE_RATE as u64
}

/// Words in `ms` of audio.
pub fn words_in(ms: u64) -> usize {
    (ms * SAMPLE_RATE as u64 / (1000 * FINE_HOP as u64)) as usize
}

/// Where a shared run that begins at word `index` begins in the audio, and
/// where one whose last word is `index` ends. A word compares two
/// Hann-weighted frames one hop apart, so it already agrees when the shared
/// audio starts a quarter frame into its first frame, and still agrees until
/// three quarters through its second.
fn run_start_ms(index: f64) -> u64 {
    let sample = index * FINE_HOP as f64 + FRAME as f64 / 4.0 - FINE_HOP as f64 / 2.0;
    (sample.max(0.0) * 1000.0 / SAMPLE_RATE as f64) as u64
}

fn run_end_ms(index: f64) -> u64 {
    let sample = index * FINE_HOP as f64 + HOP as f64 + FRAME as f64 * 0.75 + FINE_HOP as f64 / 2.0;
    (sample.max(0.0) * 1000.0 / SAMPLE_RATE as f64) as u64
}

/// How long the head and tail regions of a file are; `None` when it is too
/// short to judge.
pub fn region_plan(duration_ms: u64) -> Option<(u64, u64)> {
    if duration_ms < MIN_DURATION_MS {
        return None;
    }
    let part = |plan: (u64, f64)| plan.0.min((duration_ms as f64 * plan.1) as u64);
    Some((part(HEAD_PLAN), part(TAIL_PLAN)))
}

/// One fingerprinted stretch of a file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Region {
    /// Where the region starts in the file.
    pub start_ms: u64,
    /// One 16-bit word per [`FINE_HOP`].
    pub words: Vec<u16>,
    /// Silent stretches as `(first word, words)`, ascending.
    pub silence: Vec<(u32, u32)>,
    /// `silence` as one flag per word.
    silent: Vec<bool>,
}

impl Region {
    pub fn new(start_ms: u64, words: Vec<u16>, silence: Vec<(u32, u32)>) -> Self {
        let mut silent = vec![false; words.len()];
        for &(start, len) in &silence {
            let start = (start as usize).min(words.len());
            let end = (start + len as usize).min(words.len());
            silent[start..end].fill(true);
        }
        Region {
            start_ms,
            words,
            silence,
            silent,
        }
    }

    /// From the words and the loudness at the centre of each (RMS, full
    /// scale 1.0), as [`FineStream`] gives them. A word is silent under the
    /// floor: -50 dBFS, or 32 dB under the region's median when that is
    /// higher (a lossy codec's "silence" is not zero). Stretches under 0.2 s
    /// are not kept.
    pub fn from_levels(start_ms: u64, words: Vec<u16>, levels: &[f32]) -> Self {
        let mut sorted: Vec<f32> = levels.to_vec();
        sorted.sort_by(|a, b| a.total_cmp(b));
        let median = sorted.get(sorted.len() / 2).copied().unwrap_or(0.0);
        let floor = (SILENCE_RMS as f32).max(median * 0.025);
        let mut silence = Vec::new();
        let mut run: Option<usize> = None;
        for i in 0..=words.len() {
            let silent = i < words.len() && levels.get(i).is_none_or(|l| *l < floor);
            match (silent, run) {
                (true, None) => run = Some(i),
                (false, Some(start)) => {
                    if i - start >= 4 {
                        silence.push((start as u32, (i - start) as u32));
                    }
                    run = None;
                }
                _ => {}
            }
        }
        Region::new(start_ms, words, silence)
    }

    pub fn len_ms(&self) -> u64 {
        hop_ms(self.words.len())
    }

    /// The silent stretches in file time, as `(start_ms, end_ms)`: from the
    /// start of the first word's centre hop to the end of the last one's.
    fn silence_ms(&self) -> impl Iterator<Item = (u64, u64)> + '_ {
        let ms = |samples: usize| samples as u64 * 1000 / SAMPLE_RATE as u64;
        self.silence.iter().map(move |&(start, len)| {
            let (start, len) = (start as usize, len as usize);
            (
                self.start_ms + ms(start * FINE_HOP + LEVEL_AT),
                self.start_ms + ms((start + len - 1) * FINE_HOP + LEVEL_AT + HOP),
            )
        })
    }
}

/// Everything kept of one file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EpisodeFp {
    pub duration_ms: u64,
    pub head: Region,
    pub tail: Region,
    /// Every [`BODY_STRIDE`]th word of the whole file; `None` when the file
    /// was decoded with the recap pass off.
    pub body: Option<Vec<u16>>,
}

impl EpisodeFp {
    /// Bytes this fingerprint takes when stored.
    pub fn stored_bytes(&self) -> usize {
        2 * (self.head.words.len() + self.tail.words.len())
            + 8 * (self.head.silence.len() + self.tail.silence.len())
            + 2 * self.body.as_ref().map_or(0, Vec::len)
    }
}

/// Little-endian blob of 16-bit words, and back.
pub fn words_to_blob(words: &[u16]) -> Vec<u8> {
    words.iter().flat_map(|w| w.to_le_bytes()).collect()
}

pub fn words_from_blob(blob: &[u8]) -> Vec<u16> {
    blob.chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .collect()
}

/// A word spans its first frame, a hop, and so 2560 samples; its loudness is
/// measured over the hop at the centre of that.
const LEVEL_AT: usize = FRAME / 2;

/// Every other bit of one of `dup_gate`'s 32-bit words: the 16 differences
/// between band pairs that share no band, which are the independent half.
fn squeeze(word: u32) -> u16 {
    let mut out = 0u16;
    for bit in 0..16 {
        out |= (((word >> (2 * bit)) & 1) as u16) << bit;
    }
    out
}

/// Joins s16le bytes that arrive in arbitrary pieces into samples.
#[derive(Default)]
struct PcmBytes {
    odd: Option<u8>,
}

impl PcmBytes {
    fn samples(&mut self, mut bytes: &[u8]) -> Vec<i16> {
        let mut out = Vec::with_capacity(bytes.len() / 2 + 1);
        if let (Some(low), Some(&high)) = (self.odd, bytes.first()) {
            out.push(i16::from_le_bytes([low, high]));
            self.odd = None;
            bytes = &bytes[1..];
        }
        let pairs = bytes.chunks_exact(2);
        if let [last] = pairs.remainder() {
            self.odd = Some(*last);
        }
        out.extend(pairs.map(|c| i16::from_le_bytes([c[0], c[1]])));
        out
    }
}

/// Turns a stream of PCM samples into words, in constant memory. Two of
/// `dup_gate`'s hashers take alternate frames, so each hashes its own
/// 512-sample grid exactly as the duplicate gate does.
pub struct FineStream {
    hashers: [WordHasher; 2],
    pending: Vec<i16>,
    /// Index of the next frame; frame `f` starts at sample `f * FINE_HOP`.
    frame: u64,
    /// Loudness of the last frame of each grid.
    levels: [f32; 2],
    fine: bool,
}

impl Default for FineStream {
    fn default() -> Self {
        Self::new()
    }
}

impl FineStream {
    pub fn new() -> Self {
        FineStream {
            hashers: [WordHasher::new(), WordHasher::new()],
            pending: Vec::with_capacity(FRAME + 64 * 1024),
            frame: 0,
            levels: [0.0; 2],
            fine: true,
        }
    }

    /// From here on only the even grid is hashed (every other word): what
    /// the thinned whole-file fingerprint needs, at half the work.
    pub fn coarse(&mut self) {
        self.fine = false;
    }

    /// Feed the next samples; `out` gets each finished word as
    /// `(index, word, loudness)`.
    pub fn feed(&mut self, samples: &[i16], mut out: impl FnMut(u64, u16, f32)) {
        self.pending.extend_from_slice(samples);
        let mut at = 0;
        while self.pending.len() - at >= FRAME {
            let grid = (self.frame % 2) as usize;
            if self.fine || grid == 0 {
                let frame = &self.pending[at..at + FRAME];
                let word = self.hashers[grid].push_frame(frame.iter().copied());
                if let Some(word) = word {
                    out(self.frame - 2, squeeze(word), self.levels[grid]);
                }
                let energy: f64 = frame[LEVEL_AT..LEVEL_AT + HOP]
                    .iter()
                    .map(|&s| (s as f64 / 32768.0).powi(2))
                    .sum();
                self.levels[grid] = (energy / HOP as f64).sqrt() as f32;
            }
            self.frame += 1;
            at += FINE_HOP;
        }
        self.pending.drain(..at);
    }
}

/// Collects one whole-file decode into an [`EpisodeFp`]: the head word by
/// word up to its cap, every [`BODY_STRIDE`]th word of the whole file, and
/// the last minutes of PCM (at most 10 min, 6.6 MB), hashed at the end, when
/// it is known where the file ends.
pub struct FullCollector {
    bytes: PcmBytes,
    stream: FineStream,
    samples: u64,
    head_cap: usize,
    tail_keep: usize,
    head: (Vec<u16>, Vec<f32>),
    tail_pcm: Vec<i16>,
    body: Option<Vec<u16>>,
}

impl FullCollector {
    /// For a file the library says is `duration_ms` long.
    pub fn new(duration_ms: u64, with_body: bool) -> Option<Self> {
        let (head_ms, tail_ms) = region_plan(duration_ms)?;
        Some(FullCollector {
            bytes: PcmBytes::default(),
            stream: FineStream::new(),
            samples: 0,
            head_cap: words_in(head_ms),
            tail_keep: (tail_ms * SAMPLE_RATE as u64 / 1000) as usize,
            head: (Vec::new(), Vec::new()),
            tail_pcm: Vec::new(),
            body: with_body.then(Vec::new),
        })
    }

    pub fn feed(&mut self, bytes: &[u8]) {
        let samples = self.bytes.samples(bytes);
        self.samples += samples.len() as u64;
        let head_full = self.head.0.len() >= self.head_cap;
        if !head_full || self.body.is_some() {
            if head_full {
                self.stream.coarse();
            }
            let FullCollector {
                stream,
                head_cap,
                head,
                body,
                ..
            } = self;
            stream.feed(&samples, |index, word, level| {
                if head.0.len() < *head_cap && index as usize == head.0.len() {
                    head.0.push(word);
                    head.1.push(level);
                }
                if let Some(body) = body
                    && index.is_multiple_of(BODY_STRIDE as u64)
                {
                    body.push(word);
                }
            });
        }
        self.tail_pcm.extend_from_slice(&samples);
        if self.tail_pcm.len() > 2 * self.tail_keep.max(64 * 1024) {
            let drop = self.tail_pcm.len() - self.tail_keep;
            self.tail_pcm.drain(..drop);
        }
    }

    pub fn finish(self) -> Result<EpisodeFp, String> {
        let duration_ms = self.samples * 1000 / SAMPLE_RATE as u64;
        if duration_ms < MIN_DURATION_MS {
            return Err(format!("too short: {duration_ms} ms of audio decoded"));
        }
        let pcm = &self.tail_pcm[self.tail_pcm.len().saturating_sub(self.tail_keep)..];
        let tail_start_ms = (self.samples - pcm.len() as u64) * 1000 / SAMPLE_RATE as u64;
        let mut tail = RegionCollector::default();
        tail.stream.feed(pcm, |_, word, level| {
            tail.words.push(word);
            tail.levels.push(level);
        });
        Ok(EpisodeFp {
            duration_ms,
            head: Region::from_levels(0, self.head.0, &self.head.1),
            tail: Region::from_levels(tail_start_ms, tail.words, &tail.levels),
            body: self.body,
        })
    }
}

/// Collects one seeked region decode.
#[derive(Default)]
pub struct RegionCollector {
    bytes: PcmBytes,
    stream: FineStream,
    samples: u64,
    /// Most words kept; 0 for no cap.
    cap: usize,
    words: Vec<u16>,
    levels: Vec<f32>,
}

impl RegionCollector {
    /// A collector that keeps the first `ms` of what it is fed (the decode
    /// runs a little past it, so the last words have their whole frames).
    pub fn first(ms: u64) -> Self {
        RegionCollector {
            cap: words_in(ms),
            ..Self::default()
        }
    }

    pub fn feed(&mut self, bytes: &[u8]) {
        let samples = self.bytes.samples(bytes);
        self.samples += samples.len() as u64;
        let RegionCollector {
            stream,
            cap,
            words,
            levels,
            ..
        } = self;
        stream.feed(&samples, |_, word, level| {
            if *cap == 0 || words.len() < *cap {
                words.push(word);
                levels.push(level);
            }
        });
    }

    /// The region, and how many ms of audio it was decoded from.
    pub fn finish(self, start_ms: u64) -> (Region, u64) {
        (
            Region::from_levels(start_ms, self.words, &self.levels),
            self.samples * 1000 / SAMPLE_RATE as u64,
        )
    }
}

/// A stretch two regions share: words `start..end` of the first line up with
/// words `start + shift..` of the second.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Run {
    pub start: usize,
    pub end: usize,
    pub shift: i64,
    pub ber: f32,
}

impl Run {
    fn len(&self) -> usize {
        self.end - self.start
    }

    /// The same run seen from the second region.
    fn mirrored(&self) -> Run {
        Run {
            start: (self.start as i64 + self.shift) as usize,
            end: (self.end as i64 + self.shift) as usize,
            shift: -self.shift,
            ber: self.ber,
        }
    }
}

/// Every stretch regions `a` and `b` share, at any relative shift.
pub fn find_runs(a: &Region, b: &Region) -> Vec<Run> {
    let (na, nb) = (a.words.len() as i64, b.words.len() as i64);
    let min = MIN_RUN_WORDS as i64;
    if na < min || nb < min {
        return Vec::new();
    }
    // Coarse: the best running score of every shift, on every 8th word of
    // `a`. Both sides are gathered first (`b` once per residue of the shift)
    // so the loop over one shift walks two plain slices. A silent word is
    // `None` and scores nothing.
    let step = COARSE_STEP as i64;
    let gather = |region: &Region, from: usize| -> Vec<Option<u16>> {
        (from..region.words.len())
            .step_by(COARSE_STEP)
            .map(|i| (!region.silent[i]).then_some(region.words[i]))
            .collect()
    };
    let a_thin = gather(a, 0);
    let b_thin: Vec<Vec<Option<u16>>> = (0..COARSE_STEP).map(|r| gather(b, r)).collect();
    let mut peaks: Vec<(i32, i64)> = Vec::new();
    for shift in -(na - min)..=(nb - min) {
        // a[8k] lines up with b[8k + shift] = b_thin[r][k + q].
        let (r, q) = (shift.rem_euclid(step) as usize, shift.div_euclid(step));
        let other = &b_thin[r];
        let from = (-q).max(0);
        let to = (a_thin.len() as i64).min(other.len() as i64 - q);
        if to <= from {
            continue;
        }
        let ours = &a_thin[from as usize..to as usize];
        let theirs = &other[(from + q) as usize..(to + q) as usize];
        let (mut score, mut best) = (0i32, 0i32);
        for (x, y) in ours.iter().zip(theirs) {
            if let (Some(x), Some(y)) = (x, y) {
                score = (score + SCORE_T - (x ^ y).count_ones() as i32).max(0);
                best = best.max(score);
            }
        }
        if best >= COARSE_MIN {
            peaks.push((best, shift));
        }
    }
    // Neighbouring shifts see the same run: keep the best of each group.
    let mut groups: Vec<(i32, i64)> = Vec::new();
    let mut last_shift = i64::MIN;
    for (score, shift) in peaks {
        match groups.last_mut() {
            Some(group) if shift - last_shift <= 2 => {
                if score > group.0 {
                    *group = (score, shift);
                }
            }
            _ => groups.push((score, shift)),
        }
        last_shift = shift;
    }
    groups.sort_by_key(|g| std::cmp::Reverse(g.0));
    groups.truncate(MAX_SHIFTS);

    let mut runs: Vec<Run> = Vec::new();
    for (_, centre) in groups {
        let best = (centre - 1..=centre + 1)
            .map(|shift| runs_at(a, b, shift))
            .max_by_key(|(score, _)| *score);
        if let Some((_, found)) = best {
            runs.extend(found);
        }
    }
    runs.sort_by_key(|r| (r.start, r.end));
    runs
}

/// The shared runs at one shift, and their total score.
fn runs_at(a: &Region, b: &Region, shift: i64) -> (i32, Vec<Run>) {
    let lo = (-shift).max(0) as usize;
    let hi = (a.words.len() as i64).min(b.words.len() as i64 - shift);
    if hi <= lo as i64 {
        return (0, Vec::new());
    }
    let hi = hi as usize;
    // (score, differing bits) per word; a silent word is neutral.
    let cells: Vec<(i32, u32)> = (lo..hi)
        .map(|i| {
            let j = (i as i64 + shift) as usize;
            if a.silent[i] || b.silent[j] {
                (0, u32::MAX)
            } else {
                let errors = (a.words[i] ^ b.words[j]).count_ones();
                (SCORE_T - errors as i32, errors)
            }
        })
        .collect();
    let mut total = 0;
    let mut runs = Vec::new();
    let mut todo = vec![(0usize, cells.len())];
    while let Some((from, to)) = todo.pop() {
        let Some((score, start, end)) = best_segment(&cells[from..to]) else {
            continue;
        };
        if score < MIN_RUN_SCORE {
            continue;
        }
        let (start, end) = (from + start, from + end);
        todo.push((from, start));
        todo.push((end, to));
        let (voiced, errors) = cells[start..end]
            .iter()
            .filter(|c| c.1 != u32::MAX)
            .fold((0u32, 0u32), |(n, e), c| (n + 1, e + c.1));
        let ber = errors as f32 / (voiced.max(1) * 16) as f32;
        if end - start >= MIN_RUN_WORDS
            && voiced as usize >= MIN_RUN_WORDS / 2
            && ber <= MAX_RUN_BER
        {
            total += score;
            runs.push(Run {
                start: lo + start,
                end: lo + end,
                shift,
                ber,
            });
        }
    }
    (total, runs)
}

/// The maximum-sum stretch of `cells` as `(sum, start, end)`, trimmed so it
/// starts and ends on a positive word; `None` when nothing is positive.
fn best_segment(cells: &[(i32, u32)]) -> Option<(i32, usize, usize)> {
    let mut best: Option<(i32, usize, usize)> = None;
    let (mut sum, mut start) = (0i32, 0usize);
    for (i, &(score, _)) in cells.iter().enumerate() {
        if sum <= 0 {
            sum = 0;
            start = i;
        }
        sum += score;
        if score > 0 && best.is_none_or(|(b, _, _)| sum > b) {
            best = Some((sum, start, i + 1));
        }
    }
    best
}

/// What the detector concluded about one marker of one episode.
#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    Detected(Span),
    /// Nothing reported, why, and the best span there was (if any).
    Quiet {
        reason: &'static str,
        best: Option<Span>,
    },
}

impl Outcome {
    fn quiet(reason: &'static str) -> Outcome {
        Outcome::Quiet { reason, best: None }
    }

    pub fn span(&self) -> Option<&Span> {
        match self {
            Outcome::Detected(span) => Some(span),
            Outcome::Quiet { .. } => None,
        }
    }

    pub fn reason(&self) -> Option<&'static str> {
        match self {
            Outcome::Detected(_) => None,
            Outcome::Quiet { reason, .. } => Some(reason),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Span {
    pub start_ms: u64,
    pub end_ms: u64,
    pub confidence: f32,
    /// Episodes that share the span, and episodes compared.
    pub supporters: usize,
    pub partners: usize,
}

/// A stretch of one region that enough partners share.
#[derive(Debug, Clone, Copy)]
struct Stretch {
    /// Median run edges of the supporters, in words (end exclusive).
    start: f64,
    end: f64,
    supporters: usize,
    ber: f32,
    /// Worse median absolute deviation of the two edges, in words.
    spread: f64,
}

fn median(values: &mut [f64]) -> f64 {
    values.sort_by(|a, b| a.total_cmp(b));
    let n = values.len();
    if n == 0 {
        0.0
    } else if n % 2 == 1 {
        values[n / 2]
    } else {
        (values[n / 2 - 1] + values[n / 2]) / 2.0
    }
}

fn mad(values: &[f64], centre: f64) -> f64 {
    let mut deviations: Vec<f64> = values.iter().map(|v| (v - centre).abs()).collect();
    median(&mut deviations)
}

/// The stretches of a region of `len` words that at least `quorum` partners
/// share. `runs[p]` are the runs shared with partner `p`; a run longer than
/// `max_words` is more than the marker can be and does not vote. The second
/// value says whether such an over-long run was seen.
fn stretches(
    len: usize,
    runs: &[Arc<Vec<Run>>],
    max_words: usize,
    quorum: usize,
) -> (Vec<Stretch>, bool) {
    let mut over_long = false;
    let voting: Vec<Vec<Run>> = runs
        .iter()
        .map(|partner| {
            partner
                .iter()
                .filter(|run| {
                    let ok = run.len() <= max_words;
                    over_long |= !ok;
                    ok
                })
                .copied()
                .collect()
        })
        .collect();
    let mut support = vec![0u16; len + 1];
    for partner in &voting {
        let mut covered = vec![false; len];
        for run in partner {
            covered[run.start.min(len)..run.end.min(len)].fill(true);
        }
        for (count, hit) in support.iter_mut().zip(&covered) {
            *count += *hit as u16;
        }
    }
    let mut found = Vec::new();
    let mut open: Option<usize> = None;
    for (i, &count) in support.iter().enumerate() {
        let inside = count as usize >= quorum;
        match (inside, open) {
            (true, None) => open = Some(i),
            (false, Some(start)) => {
                open = None;
                let mut starts = Vec::new();
                let mut ends = Vec::new();
                let mut bers = Vec::new();
                for partner in &voting {
                    let overlap = |run: &Run| run.end.min(i).saturating_sub(run.start.max(start));
                    if let Some(run) = partner.iter().max_by_key(|run| overlap(run))
                        && overlap(run) as f64 >= SUPPORT_OVERLAP * (i - start) as f64
                    {
                        starts.push(run.start as f64);
                        ends.push(run.end as f64);
                        bers.push(run.ber as f64);
                    }
                }
                if starts.len() < quorum.max(MIN_SUPPORTERS) {
                    continue;
                }
                let (s, e) = (median(&mut starts), median(&mut ends));
                found.push(Stretch {
                    start: s,
                    end: e,
                    supporters: starts.len(),
                    ber: median(&mut bers) as f32,
                    spread: mad(&starts, s).max(mad(&ends, e)),
                });
            }
            _ => {}
        }
    }
    (found, over_long)
}

/// How sure a stretch is: how many partners share it (two is thin, five is
/// plenty; a small share of a large season counts for less), how clean the
/// match is, and how tightly the partners' edges agree.
fn confidence(stretch: &Stretch, partners: usize) -> f32 {
    let n = stretch.supporters as f32;
    let count = 1.0 - 0.3 * 0.5f32.powf(n - 2.0);
    let share = (n / partners.max(1) as f32 / 0.4).min(1.0);
    let support = count * (0.6 + 0.4 * share);
    let clean = ((0.32 - stretch.ber) / 0.14).clamp(0.0, 1.0);
    let tight =
        (1.0 - hop_ms(1000) as f32 * stretch.spread as f32 / 1000.0 / 2000.0).clamp(0.0, 1.0);
    support * (0.5 * clean + 0.5 * tight)
}

/// Move a start edge to the end of a silence that ends within [`SNAP_MS`] of
/// it (the audio's onset).
fn snap_start(ms: u64, region: &Region) -> u64 {
    region
        .silence_ms()
        .map(|(_, end)| end)
        .filter(|end| end.abs_diff(ms) <= SNAP_MS)
        .min_by_key(|end| end.abs_diff(ms))
        .unwrap_or(ms)
}

/// Move an end edge to the start of a silence that starts within
/// [`SNAP_MS`] of it.
fn snap_end(ms: u64, region: &Region) -> u64 {
    region
        .silence_ms()
        .map(|(start, _)| start)
        .filter(|start| start.abs_diff(ms) <= SNAP_MS)
        .min_by_key(|start| start.abs_diff(ms))
        .unwrap_or(ms)
}

/// Fewest partners that must share a stretch: two, and in a long season an
/// eighth of it (three of 24).
fn quorum(same_season: usize) -> usize {
    MIN_SUPPORTERS.max((same_season as f64 * 0.12).ceil() as usize)
}

fn gate(span: Span, min_confidence: f32) -> Outcome {
    if span.confidence >= min_confidence {
        Outcome::Detected(span)
    } else {
        Outcome::Quiet {
            reason: "low_confidence",
            best: Some(span),
        }
    }
}

/// The intro of an episode from the runs its head shares with each partner.
/// `same_season` is how many of the partners are from its own season.
pub fn detect_intro(
    fp: &EpisodeFp,
    runs: &[Arc<Vec<Run>>],
    same_season: usize,
    min_confidence: f32,
) -> Outcome {
    let head = &fp.head;
    if runs.len() < MIN_SUPPORTERS {
        return Outcome::quiet("too_few_partners");
    }
    let max_words = words_in(INTRO_MS.1 * 11 / 10);
    let (found, over_long) = stretches(head.words.len(), runs, max_words, quorum(same_season));
    let whole_file = head.len_ms() + 2_000 >= fp.duration_ms;
    let mut reason = if over_long {
        "shared_run_too_long"
    } else {
        "no_shared_audio"
    };
    let mut best: Option<(f64, Stretch, u64, u64)> = None;
    for stretch in found {
        let start_ms = snap_start(head.start_ms + run_start_ms(stretch.start), head);
        let end_ms = snap_end(head.start_ms + run_end_ms(stretch.end - 1.0), head);
        let len = end_ms.saturating_sub(start_ms);
        if len < INTRO_MS.0 {
            reason = "too_short";
        } else if len > INTRO_MS.1 {
            reason = "shared_run_too_long";
        } else if !whole_file && stretch.end as usize + 2 >= head.words.len() {
            reason = "runs_past_window";
        } else {
            let weight = len as f64 * stretch.supporters as f64;
            if best.as_ref().is_none_or(|b| weight > b.0) {
                best = Some((weight, stretch, start_ms, end_ms));
            }
        }
    }
    let Some((_, stretch, start_ms, end_ms)) = best else {
        return Outcome::quiet(reason);
    };
    gate(
        Span {
            start_ms,
            end_ms,
            confidence: confidence(&stretch, runs.len()),
            supporters: stretch.supporters,
            partners: runs.len(),
        },
        min_confidence,
    )
}

/// The credits of an episode from the runs its tail shares with each partner:
/// from the start of the closing sequence to the end of the file, or to the
/// start of a post-credits scene.
pub fn detect_credits(
    fp: &EpisodeFp,
    runs: &[Arc<Vec<Run>>],
    same_season: usize,
    min_confidence: f32,
) -> Outcome {
    let tail = &fp.tail;
    if runs.len() < MIN_SUPPORTERS {
        return Outcome::quiet("too_few_partners");
    }
    let max_words = words_in(CREDITS_MS.1 * 11 / 10);
    let (mut found, over_long) = stretches(tail.words.len(), runs, max_words, quorum(same_season));
    if found.is_empty() {
        return Outcome::quiet(if over_long {
            "shared_run_too_long"
        } else {
            "no_shared_audio"
        });
    }
    found.sort_by(|a, b| a.start.total_cmp(&b.start));
    let ms_of = |s: &Stretch| {
        (
            tail.start_ms + run_start_ms(s.start),
            tail.start_ms + run_end_ms(s.end - 1.0),
        )
    };
    let last = found.len() - 1;
    let last_end = ms_of(&found[last]).1.min(fp.duration_ms);
    if fp.duration_ms - last_end > POST_CREDITS_MAX_MS {
        return Outcome::quiet("shared_audio_not_at_end");
    }
    // Walk back over stretches that belong to the same closing sequence.
    let mut first = last;
    while first > 0 && ms_of(&found[first]).0 <= ms_of(&found[first - 1]).1 + CREDITS_CHAIN_GAP_MS {
        first -= 1;
    }
    let opening = found[first];
    let whole_file = tail.start_ms <= 2_000;
    if !whole_file && opening.start < 2.0 {
        return Outcome::quiet("starts_before_window");
    }
    let start_ms = snap_start(ms_of(&opening).0, tail);
    let end_ms = if fp.duration_ms - last_end <= END_SLACK_MS {
        fp.duration_ms
    } else {
        snap_end(last_end, tail)
    };
    let len = end_ms.saturating_sub(start_ms);
    if len < CREDITS_MS.0 {
        return Outcome::quiet("too_short");
    }
    if len > CREDITS_MS.1 {
        return Outcome::quiet("shared_run_too_long");
    }
    gate(
        Span {
            start_ms,
            end_ms,
            confidence: confidence(&opening, runs.len()),
            supporters: opening.supporters,
            partners: runs.len(),
        },
        min_confidence,
    )
}

/// A stretch of the head that replays an earlier episode.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Clip {
    /// Head words, end exclusive.
    start: usize,
    end: usize,
    /// Which earlier episode, and the word of it the clip starts at.
    source: usize,
    source_word: usize,
    score: i32,
}

/// Clips of `head.words[..limit]` found in a thinned whole-file fingerprint.
fn find_clips(head: &Region, limit: usize, body: &[u16], source: usize) -> Vec<Clip> {
    let stride = BODY_STRIDE as i64;
    let limit = limit.min(head.words.len());
    let n = body.len() as i64;
    // The head thinned like the body, once per residue of the offset, so one
    // offset walks two plain slices. A silent word is `None`.
    let thin: Vec<Vec<Option<u16>>> = (0..BODY_STRIDE)
        .map(|r| {
            (r..limit)
                .step_by(BODY_STRIDE)
                .map(|i| (!head.silent[i]).then_some(head.words[i]))
                .collect()
        })
        .collect();
    let mut clips = Vec::new();
    // `offset`: the head word that lines up with body sample 0, so body
    // sample k lines up with head word offset + 4k = thin[r][k + q].
    for offset in -(n * stride)..limit as i64 {
        let (r, q) = (
            offset.rem_euclid(stride) as usize,
            offset.div_euclid(stride),
        );
        let ours = &thin[r];
        let first = (-q).max(0);
        let end = n.min(ours.len() as i64 - q);
        // (sum, first sample, voiced samples) of the excursion in progress,
        // and its best prefix (sum, end sample, voiced samples).
        let mut current: Option<(i32, i64, usize)> = None;
        let mut peak: (i32, i64, usize) = (0, 0, 0);
        let mut flush = |current: &mut Option<(i32, i64, usize)>, peak: &(i32, i64, usize)| {
            if let Some((_, from, _)) = current.take()
                && peak.0 >= CLIP_MIN_SCORE
                && peak.2 >= CLIP_MIN_SAMPLES
            {
                clips.push(Clip {
                    start: (offset + from * stride) as usize,
                    end: (offset + (peak.1 - 1) * stride) as usize + 1,
                    source,
                    source_word: (from * stride) as usize,
                    score: peak.0,
                });
            }
        };
        for k in first..end {
            let Some(word) = ours[(k + q) as usize] else {
                continue;
            };
            let score = CLIP_SCORE_T - (word ^ body[k as usize]).count_ones() as i32;
            match &mut current {
                None if score > 0 => {
                    current = Some((score, k, 1));
                    peak = (score, k + 1, 1);
                }
                None => {}
                Some((sum, _, voiced)) => {
                    *sum += score;
                    *voiced += 1;
                    if *sum > peak.0 {
                        peak = (*sum, k + 1, *voiced);
                    } else if *sum <= 0 || *sum < peak.0 - 4 * CLIP_SCORE_T {
                        flush(&mut current, &peak);
                    }
                }
            }
        }
        flush(&mut current, &peak);
    }
    clips
}

/// An earlier episode to search for replayed audio.
pub struct Earlier<'a> {
    pub body: &'a [u16],
    pub duration_ms: u64,
}

/// The recap of an episode: audio at its very start, before the intro, that
/// replays clips of the `earlier` episodes (most recent first). `intro` is
/// the episode's intro if one is known.
pub fn detect_recap(
    fp: &EpisodeFp,
    intro: Option<(u64, u64)>,
    earlier: &[Earlier<'_>],
    min_confidence: f32,
) -> Outcome {
    if earlier.is_empty() {
        return Outcome::quiet("no_previous_episode");
    }
    let head = &fp.head;
    let limit_ms = match intro {
        Some((start, _)) => start.min(head.len_ms()),
        None => RECAP_UNANCHORED_MS.min(head.len_ms()),
    };
    if limit_ms < RECAP_MS.0 {
        return Outcome::quiet("no_room_before_intro");
    }
    let limit = words_in(limit_ms);
    let mut clips = Vec::new();
    for (source, episode) in earlier.iter().enumerate() {
        let skip = RECAP_SKIP_END_MS.min(episode.duration_ms / 20);
        let usable = words_in(episode.duration_ms.saturating_sub(skip)) / BODY_STRIDE;
        let body = &episode.body[..usable.min(episode.body.len())];
        clips.extend(find_clips(head, limit, body, source));
    }
    if clips.is_empty() {
        return Outcome::quiet("no_replayed_audio");
    }
    // The same clip is found at neighbouring offsets and in several earlier
    // episodes (their own recaps): keep the best of each stretch of the head.
    clips.sort_by_key(|c| std::cmp::Reverse(c.score));
    let mut kept: Vec<Clip> = Vec::new();
    for clip in clips {
        let clash = kept.iter().any(|k| {
            let overlap = clip.end.min(k.end).saturating_sub(clip.start.max(k.start));
            overlap * 2 > (clip.end - clip.start).min(k.end - k.start)
        });
        if !clash {
            kept.push(clip);
        }
    }
    kept.sort_by_key(|c| c.start);
    // A copy of the previous episode is not a recap of it.
    if kept.iter().any(|c| hop_ms(c.end - c.start) > 60_000) {
        return Outcome::quiet("duplicate_like_content");
    }
    // The recap is the run of clips that starts the episode.
    let first_ms = head.start_ms + run_start_ms(kept[0].start as f64);
    if first_ms > RECAP_LATEST_START_MS {
        return Outcome::quiet("starts_late");
    }
    let mut last = 0;
    while last + 1 < kept.len()
        && hop_ms(kept[last + 1].start.saturating_sub(kept[last].end)) <= RECAP_GAP_MS
    {
        last += 1;
    }
    // One short clip on its own after the others is more likely the new
    // episode quoting a line than the recap's last clip. Ending early costs a
    // few seconds of recap; ending late skips programme.
    if last > 0
        && hop_ms(kept[last].end - kept[last].start) < RECAP_LONE_CLIP_MS
        && hop_ms(kept[last].start.saturating_sub(kept[last - 1].end)) > RECAP_LONE_GAP_MS
    {
        last -= 1;
    }
    let cluster = &kept[..=last];
    // A clip that sits where it sat in the earlier episode is a recurring
    // card or ident, not a replay: it is part of the span but not evidence.
    let mut sources: Vec<(usize, usize)> = cluster
        .iter()
        .filter(|c| hop_ms(c.source_word).abs_diff(hop_ms(c.start)) > 10_000)
        .map(|c| (c.source, c.source_word / words_in(5_000).max(1)))
        .collect();
    sources.sort_unstable();
    sources.dedup();
    let start_ms = if first_ms <= RECAP_LEAD_MS {
        0
    } else {
        snap_start(first_ms, head)
    };
    let clips_end = head.start_ms + run_end_ms(cluster[last].end as f64 - 1.0);
    let end_ms = match intro {
        // Nothing but a title card between the last clip and the intro.
        Some((intro_start, _)) if intro_start.saturating_sub(clips_end) <= 5_000 => intro_start,
        _ => snap_end(clips_end, head),
    };
    let len = end_ms.saturating_sub(start_ms);
    let matched: u64 = cluster.iter().map(|c| hop_ms(c.end - c.start)).sum();
    let coverage = matched as f32 / len.max(1) as f32;
    // Without an intro to anchor the end, ask for more.
    let (need_clips, need_coverage) = if intro.is_some() { (3, 0.35) } else { (4, 0.5) };
    let span = Span {
        start_ms,
        end_ms,
        confidence: (0.5
            + 0.1 * (sources.len() as f32 - need_clips as f32)
            + 0.3 * (coverage - need_coverage) / (1.0 - need_coverage)
            + 0.1)
            .clamp(0.0, 1.0),
        supporters: sources.len(),
        partners: earlier.len(),
    };
    let quiet = |reason| Outcome::Quiet {
        reason,
        best: Some(span),
    };
    if sources.len() < need_clips {
        return quiet("too_few_clips");
    }
    if len < RECAP_MS.0 {
        return quiet("too_short");
    }
    if len > RECAP_MS.1 {
        return quiet("too_long");
    }
    if coverage < need_coverage {
        return quiet("low_coverage");
    }
    gate(span, min_confidence)
}

/// One episode file of a show, as the detector sees it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Slot {
    /// Identifies the file (its `media_files.id` in the server).
    pub key: i64,
    pub season: i64,
    pub episode: i64,
}

/// Keep the first slot of each file (a file can fill several slots).
fn dedup_keys(slots: &mut Vec<Slot>) {
    let mut seen = std::collections::HashSet::new();
    slots.retain(|s| seen.insert(s.key));
}

/// The partners of `target` among the `others` of its show: the rest of its
/// season, nearest episode first, up to [`MAX_PARTNERS`]; a small season
/// borrows from the nearest seasons. Returns the partners and how many of
/// them are from the target's own season.
pub fn choose_partners(target: &Slot, others: &[Slot]) -> (Vec<Slot>, usize) {
    let mut same: Vec<Slot> = others
        .iter()
        .filter(|s| s.key != target.key && s.season == target.season)
        .copied()
        .collect();
    same.sort_by_key(|s| ((s.episode - target.episode).abs(), s.episode));
    dedup_keys(&mut same);
    same.truncate(MAX_PARTNERS);
    let same_season = same.len();
    if same_season < SMALL_SEASON_PARTNERS - 1 {
        // Specials are not a season like the others: they neither lend nor
        // borrow.
        let mut near: Vec<Slot> = others
            .iter()
            .filter(|s| {
                s.key != target.key
                    && s.season != target.season
                    && s.season > 0
                    && target.season > 0
                    && same.iter().all(|p| p.key != s.key)
            })
            .copied()
            .collect();
        // Of an earlier season the last episodes are nearest, of a later
        // one the first; seasons take turns, the nearest first.
        near.sort_by_key(|s| {
            let within = if s.season < target.season {
                -s.episode
            } else {
                s.episode
            };
            (s.season, within)
        });
        dedup_keys(&mut near);
        let mut rank = 0;
        let ranked: Vec<(i64, i64, Slot)> = near
            .iter()
            .enumerate()
            .map(|(i, s)| {
                rank = if i > 0 && near[i - 1].season == s.season {
                    rank + 1
                } else {
                    0
                };
                (rank, (s.season - target.season).abs(), *s)
            })
            .collect();
        let mut ranked = ranked;
        ranked.sort_by_key(|(rank, seasons, s)| (*rank, *seasons, s.season));
        let mut near: Vec<Slot> = ranked.into_iter().map(|(_, _, s)| s).collect();
        near.truncate(SMALL_SEASON_PARTNERS - same_season);
        same.extend(near);
    }
    (same, same_season)
}

/// The up to [`RECAP_LOOKBACK`] episodes that aired just before `target`,
/// most recent first (across a season boundary; specials aside).
pub fn previous_episodes(target: &Slot, others: &[Slot]) -> Vec<Slot> {
    if target.season <= 0 {
        return Vec::new();
    }
    let mut before: Vec<Slot> = others
        .iter()
        .filter(|s| {
            s.key != target.key
                && s.season > 0
                && (s.season, s.episode) < (target.season, target.episode)
                && target.season - s.season <= 1
        })
        .copied()
        .collect();
    before.sort_by_key(|s| std::cmp::Reverse((s.season, s.episode)));
    dedup_keys(&mut before);
    before.truncate(RECAP_LOOKBACK);
    before
}

/// The three verdicts for one episode.
#[derive(Debug, Clone, PartialEq)]
pub struct Verdicts {
    pub intro: Outcome,
    pub credits: Outcome,
    pub recap: Outcome,
}

impl Verdicts {
    pub fn each(&self) -> [(&'static str, &Outcome); 3] {
        [
            ("intro", &self.intro),
            ("credits", &self.credits),
            ("recap", &self.recap),
        ]
    }
}

/// What judging needs to know beyond the fingerprints.
#[derive(Debug, Clone, Copy)]
pub struct Settings {
    pub recap: bool,
    pub min_confidence: f32,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            recap: true,
            min_confidence: DEFAULT_MIN_CONFIDENCE,
        }
    }
}

/// Judges the episodes of one show, remembering each pair's shared runs so a
/// pair is aligned once however many of its two episodes are judged.
#[derive(Default)]
pub struct Detector {
    /// Keyed `(lower key, higher key, tail?)`, runs as the lower key sees them.
    pairs: HashMap<(i64, i64, bool), Arc<Vec<Run>>>,
    /// Pairs aligned so far (not served from memory).
    pub aligned: u64,
}

impl Detector {
    fn runs(&mut self, a: (i64, &EpisodeFp), b: (i64, &EpisodeFp), tail: bool) -> Arc<Vec<Run>> {
        let flipped = a.0 > b.0;
        let (low, high) = if flipped { (b, a) } else { (a, b) };
        fn region(fp: &EpisodeFp, tail: bool) -> &Region {
            if tail { &fp.tail } else { &fp.head }
        }
        let stored = match self.pairs.get(&(low.0, high.0, tail)) {
            Some(stored) => stored.clone(),
            None => {
                self.aligned += 1;
                let found = Arc::new(find_runs(region(low.1, tail), region(high.1, tail)));
                self.pairs.insert((low.0, high.0, tail), found.clone());
                found
            }
        };
        if flipped {
            Arc::new(stored.iter().map(Run::mirrored).collect())
        } else {
            stored
        }
    }

    /// Judge `target` against its `partners` (the first `same_season` of
    /// them from its own season) and the episodes `before` it (most recent
    /// first). `known_intro` is a marker a person set, which anchors the
    /// recap in place of the detected intro.
    pub fn judge(
        &mut self,
        target: (i64, &EpisodeFp),
        partners: &[(i64, &EpisodeFp)],
        same_season: usize,
        before: &[&EpisodeFp],
        known_intro: Option<(u64, u64)>,
        settings: Settings,
    ) -> Verdicts {
        let head: Vec<_> = partners
            .iter()
            .map(|p| self.runs(target, *p, false))
            .collect();
        let tail: Vec<_> = partners
            .iter()
            .map(|p| self.runs(target, *p, true))
            .collect();
        let intro = detect_intro(target.1, &head, same_season, settings.min_confidence);
        let credits = detect_credits(target.1, &tail, same_season, settings.min_confidence);
        let recap = if !settings.recap {
            Outcome::quiet("recap_off")
        } else {
            let earlier: Vec<Earlier<'_>> = before
                .iter()
                .filter_map(|fp| {
                    Some(Earlier {
                        body: fp.body.as_deref()?,
                        duration_ms: fp.duration_ms,
                    })
                })
                .collect();
            if earlier.is_empty() && !before.is_empty() {
                Outcome::quiet("no_body_fingerprint")
            } else {
                let anchor = known_intro.or(intro.span().map(|s| (s.start_ms, s.end_ms)));
                detect_recap(target.1, anchor, &earlier, settings.min_confidence)
            }
        };
        Verdicts {
            intro,
            credits,
            recap,
        }
    }
}

/// Judge the given `targets` of one show whose fingerprints are all in
/// memory (`fps`, by slot key): each against the partners and earlier
/// episodes [`choose_partners`] and [`previous_episodes`] pick from `slots`.
/// A file that fills several slots is judged once, in its first.
pub fn judge_slots(
    slots: &[Slot],
    targets: &[Slot],
    fps: &HashMap<i64, Arc<EpisodeFp>>,
    settings: Settings,
) -> Vec<(Slot, Verdicts)> {
    let mut detector = Detector::default();
    let mut done = std::collections::HashSet::new();
    let mut out = Vec::new();
    for target in targets {
        let Some(fp) = fps.get(&target.key) else {
            continue;
        };
        if !done.insert(target.key) {
            continue;
        }
        let (chosen, same_season) = choose_partners(target, slots);
        let mut same = 0;
        let mut partners: Vec<(i64, &EpisodeFp)> = Vec::new();
        for (i, slot) in chosen.iter().enumerate() {
            if let Some(partner) = fps.get(&slot.key) {
                partners.push((slot.key, partner.as_ref()));
                same += (i < same_season) as usize;
            }
        }
        let before: Vec<&EpisodeFp> = previous_episodes(target, slots)
            .iter()
            .filter_map(|slot| fps.get(&slot.key).map(Arc::as_ref))
            .collect();
        let verdicts = detector.judge(
            (target.key, fp.as_ref()),
            &partners,
            same,
            &before,
            None,
            settings,
        );
        out.push((*target, verdicts));
    }
    out
}

#[cfg(test)]
pub(crate) mod testkit {
    //! Synthetic fingerprints: random words stand in for unrelated audio, and
    //! a copy with a few bits flipped for another encode of the same audio.
    use super::*;

    pub(crate) struct Rng(pub u64);

    impl Rng {
        pub(crate) fn next(&mut self) -> u64 {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let mut x = self.0;
            x ^= x >> 33;
            x = x.wrapping_mul(0xff51afd7ed558ccd);
            x ^ (x >> 33)
        }

        pub(crate) fn words(&mut self, secs: f64) -> Vec<u16> {
            (0..words_in((secs * 1000.0) as u64))
                .map(|_| self.next() as u16)
                .collect()
        }

        /// `words` as another encode hears them: each bit flipped with
        /// probability `ber`.
        pub(crate) fn noisy(&mut self, words: &[u16], ber: f64) -> Vec<u16> {
            words
                .iter()
                .map(|w| {
                    let mut flips = 0u16;
                    for bit in 0..16 {
                        if (self.next() % 10_000) as f64 / 10_000.0 < ber {
                            flips |= 1 << bit;
                        }
                    }
                    w ^ flips
                })
                .collect()
        }
    }

    /// An episode from the words of its whole audio.
    pub(crate) fn episode(words: &[u16]) -> EpisodeFp {
        let duration_ms = hop_ms(words.len());
        let (head_ms, tail_ms) = region_plan(duration_ms).expect("long enough");
        let head = words_in(head_ms);
        let tail_first = words.len() - words_in(tail_ms);
        EpisodeFp {
            duration_ms,
            head: Region::new(0, words[..head].to_vec(), Vec::new()),
            tail: Region::new(hop_ms(tail_first), words[tail_first..].to_vec(), Vec::new()),
            body: Some(words.iter().step_by(BODY_STRIDE).copied().collect()),
        }
    }

    /// Judge every episode of one season (episode numbers 1..) with default
    /// settings.
    pub(crate) fn judge_season(episodes: &[EpisodeFp]) -> Vec<Verdicts> {
        let slots: Vec<Slot> = (0..episodes.len() as i64)
            .map(|i| Slot {
                key: i,
                season: 1,
                episode: i + 1,
            })
            .collect();
        let fps: HashMap<i64, Arc<EpisodeFp>> = episodes
            .iter()
            .enumerate()
            .map(|(i, fp)| (i as i64, Arc::new(fp.clone())))
            .collect();
        judge_slots(&slots, &slots, &fps, Settings::default())
            .into_iter()
            .map(|(_, verdicts)| verdicts)
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::testkit::*;
    use super::*;

    fn secs(ms: u64) -> f64 {
        ms as f64 / 1000.0
    }

    /// `|found - truth| <= tolerance` seconds on both edges.
    fn assert_span(outcome: &Outcome, start: f64, end: f64, tolerance: f64, what: &str) {
        let span = outcome
            .span()
            .unwrap_or_else(|| panic!("{what}: nothing detected: {outcome:?}"));
        assert!(
            (secs(span.start_ms) - start).abs() <= tolerance
                && (secs(span.end_ms) - end).abs() <= tolerance,
            "{what}: found {:.2}-{:.2}, truth {start:.2}-{end:.2} ({span:?})",
            secs(span.start_ms),
            secs(span.end_ms),
        );
    }

    /// Length of the episodes `build` makes, in seconds.
    const RUNTIME: f64 = 400.0;

    /// A 400 s episode: cold open, intro, programme, end theme (or a
    /// minute of its own audio), and a 2 s tag of its own. Returns the words
    /// and the truth `(intro start, intro end, credits start)` in seconds.
    fn build(
        rng: &mut Rng,
        cold_open: f64,
        intro: Option<&[u16]>,
        credits: Option<&[u16]>,
        ber: f64,
    ) -> (Vec<u16>, (f64, f64, f64)) {
        let mut words = rng.words(cold_open);
        let intro_start = secs(hop_ms(words.len()));
        if let Some(intro) = intro {
            words.extend(rng.noisy(intro, ber));
        }
        let intro_end = secs(hop_ms(words.len()));
        let closing = credits.map_or(60.0, |c| secs(hop_ms(c.len())));
        words.extend(rng.words(RUNTIME - intro_end - closing - 2.0));
        let credits_start = secs(hop_ms(words.len()));
        match credits {
            Some(credits) => words.extend(rng.noisy(credits, ber)),
            None => words.extend(rng.words(60.0)),
        }
        words.extend(rng.words(2.0));
        (words, (intro_start, intro_end, credits_start))
    }

    #[test]
    fn a_shared_run_is_found_at_any_offset_with_its_edges() {
        let mut rng = Rng(1);
        let theme = rng.words(40.0);
        let a = [rng.words(10.0), theme.clone(), rng.words(60.0)].concat();
        let b = [rng.words(95.0), rng.noisy(&theme, 0.12), rng.words(20.0)].concat();
        let (a, b) = (Region::new(0, a, vec![]), Region::new(0, b, vec![]));
        let runs = find_runs(&a, &b);
        assert_eq!(runs.len(), 1, "{runs:?}");
        let run = runs[0];
        let (start, len) = (words_in(10_000), theme.len());
        assert!(run.start.abs_diff(start) <= 2, "{run:?}");
        assert!(run.end.abs_diff(start + len) <= 2, "{run:?}");
        assert_eq!(run.shift, (words_in(95_000) - start) as i64);
        assert!((run.ber - 0.12).abs() < 0.03, "{run:?}");
        // The same pair from the other side.
        let mirrored = find_runs(&b, &a);
        assert_eq!(mirrored.len(), 1);
        assert_eq!(mirrored[0].start, run.mirrored().start);
        assert_eq!(mirrored[0].shift, -run.shift);
        // Unrelated audio shares nothing.
        let c = Region::new(0, rng.words(120.0), vec![]);
        assert!(find_runs(&a, &c).is_empty());
    }

    #[test]
    fn silence_is_never_shared_audio() {
        // Two regions that are digital silence (all-zero words) for a minute
        // each: nothing to align.
        let mut rng = Rng(2);
        let quiet = |rng: &mut Rng| {
            let words = [
                rng.words(20.0),
                vec![0u16; words_in(60_000)],
                rng.words(20.0),
            ]
            .concat();
            let silence = vec![(words_in(20_000) as u32, words_in(60_000) as u32)];
            Region::new(0, words, silence)
        };
        let (a, b) = (quiet(&mut rng), quiet(&mut rng));
        assert!(find_runs(&a, &b).is_empty());
        // Unmarked, the same words would have been a minute of shared audio.
        let unmarked = |r: &Region| Region::new(0, r.words.clone(), vec![]);
        assert_eq!(find_runs(&unmarked(&a), &unmarked(&b)).len(), 1);
    }

    #[test]
    fn a_season_with_cold_opens_of_different_length_gets_intro_and_credits() {
        let mut rng = Rng(3);
        let (theme, end_theme) = (rng.words(45.0), rng.words(60.0));
        let cold_opens = [0.0, 31.0, 82.5, 15.2, 60.0, 64.0, 3.0];
        let (episodes, truth): (Vec<_>, Vec<_>) = cold_opens
            .iter()
            .map(|&cold| {
                let (words, truth) = build(&mut rng, cold, Some(&theme), Some(&end_theme), 0.1);
                (episode(&words), truth)
            })
            .unzip();
        for (verdict, (start, end, credits)) in judge_season(&episodes).iter().zip(truth) {
            assert_span(&verdict.intro, start, end, 0.5, "intro");
            // Credits run to the end of the file: the 2 s tag is inside the slack.
            assert_span(&verdict.credits, credits, RUNTIME, 0.5, "credits");
            let span = verdict.intro.span().unwrap();
            assert_eq!((span.supporters, span.partners), (6, 6));
            assert!(span.confidence > 0.8, "{span:?}");
            assert!(verdict.recap.span().is_none(), "{:?}", verdict.recap);
        }
    }

    #[test]
    fn an_intro_that_changes_mid_season_is_found_per_version() {
        let mut rng = Rng(4);
        let (first, second) = (rng.words(30.0), rng.words(50.0));
        let mut truth = Vec::new();
        let episodes: Vec<EpisodeFp> = (0..9)
            .map(|i| {
                let theme = if i < 4 { &first } else { &second };
                let (words, t) = build(&mut rng, 10.0 + 7.0 * i as f64, Some(theme), None, 0.1);
                truth.push(t);
                episode(&words)
            })
            .collect();
        for (i, verdict) in judge_season(&episodes).iter().enumerate() {
            assert_span(&verdict.intro, truth[i].0, truth[i].1, 0.5, "intro");
            let span = verdict.intro.span().unwrap();
            assert_eq!(span.supporters, if i < 4 { 3 } else { 4 }, "episode {i}");
            // No end theme in this season: nothing to say about credits.
            assert_eq!(verdict.credits.reason(), Some("no_shared_audio"));
        }
    }

    #[test]
    fn a_season_without_an_intro_stays_quiet() {
        let mut rng = Rng(5);
        let episodes: Vec<EpisodeFp> = (0..6)
            .map(|_| episode(&build(&mut rng, 30.0, None, None, 0.1).0))
            .collect();
        for verdict in judge_season(&episodes) {
            assert_eq!(verdict.intro.reason(), Some("no_shared_audio"));
            assert_eq!(verdict.credits.reason(), Some("no_shared_audio"));
            assert!(verdict.recap.span().is_none());
        }
    }

    #[test]
    fn a_sting_under_five_seconds_stays_quiet() {
        let mut rng = Rng(6);
        let sting = rng.words(4.5);
        let episodes: Vec<EpisodeFp> = (0..6)
            .map(|i| episode(&build(&mut rng, 20.0 + i as f64, Some(&sting), None, 0.08).0))
            .collect();
        for verdict in judge_season(&episodes) {
            assert_eq!(verdict.intro.reason(), Some("too_short"), "{verdict:?}");
        }
    }

    #[test]
    fn a_whole_shared_first_segment_is_not_an_intro() {
        // Two-segment cartoons: every episode opens with the same 25 s theme,
        // and episodes 0 and 4 also share their entire 5-minute first segment
        // straight after it, as do 2 and 5 (Dragon Tales pairs one segment
        // with different partners).
        let mut rng = Rng(7);
        let theme = rng.words(25.0);
        let segments = [rng.words(300.0), rng.words(300.0)];
        let mut truth = Vec::new();
        let episodes: Vec<EpisodeFp> = (0..6)
            .map(|i| {
                let mut words = rng.noisy(&theme, 0.1);
                truth.push(secs(hop_ms(words.len())));
                match i {
                    0 | 4 => words.extend(rng.noisy(&segments[0], 0.1)),
                    2 | 5 => words.extend(rng.noisy(&segments[1], 0.1)),
                    _ => words.extend(rng.words(300.0)),
                }
                words.extend(rng.words(400.0));
                episode(&words)
            })
            .collect();
        for (i, verdict) in judge_season(&episodes).iter().enumerate() {
            assert_span(&verdict.intro, 0.0, truth[i], 0.5, "intro");
        }

        // With no theme at all, the shared segment alone marks nothing.
        let episodes: Vec<EpisodeFp> = (0..6)
            .map(|i| {
                let first = if i < 3 {
                    rng.noisy(&segments[0], 0.1)
                } else {
                    rng.words(300.0)
                };
                episode(&[first, rng.words(400.0)].concat())
            })
            .collect();
        for (i, verdict) in judge_season(&episodes).iter().enumerate() {
            assert_eq!(
                verdict.intro.reason(),
                Some(if i < 3 {
                    "shared_run_too_long"
                } else {
                    "no_shared_audio"
                }),
                "episode {i}"
            );
        }
    }

    #[test]
    fn one_partner_is_not_enough_and_two_agreeing_are() {
        let mut rng = Rng(8);
        let theme = rng.words(40.0);
        let mut season: Vec<EpisodeFp> = (0..2)
            .map(|i| episode(&build(&mut rng, 20.0 * i as f64, Some(&theme), None, 0.08).0))
            .collect();
        for verdict in judge_season(&season) {
            assert_eq!(verdict.intro.reason(), Some("too_few_partners"));
        }
        season.push(episode(&build(&mut rng, 55.0, Some(&theme), None, 0.08).0));
        for verdict in judge_season(&season) {
            let span = verdict.intro.span().expect("three episodes agree");
            assert_eq!(span.supporters, 2);
            assert!(span.confidence < 0.75, "two partners is thin: {span:?}");
        }
        // Three of ten sharing a stretch the other seven lack: each has two
        // supporters of nine partners, which is a coincidence, not an intro.
        let mut season: Vec<EpisodeFp> = (0..7)
            .map(|_| episode(&build(&mut rng, 30.0, None, None, 0.1).0))
            .collect();
        for i in 0..3 {
            season.push(episode(
                &build(&mut rng, 20.0 * i as f64, Some(&theme), None, 0.08).0,
            ));
        }
        for verdict in &judge_season(&season)[7..] {
            assert_eq!(
                verdict.intro.reason(),
                Some("low_confidence"),
                "{verdict:?}"
            );
        }
    }

    #[test]
    fn noisy_encodes_still_agree_and_very_noisy_ones_are_not_trusted() {
        let mut rng = Rng(9);
        let theme = rng.words(35.0);
        let mut truth = Vec::new();
        let episodes: Vec<EpisodeFp> = (0..5)
            .map(|i| {
                let (words, t) = build(&mut rng, 12.0 * i as f64, Some(&theme), None, 0.11);
                truth.push(t);
                episode(&words)
            })
            .collect();
        // Both sides carry 11 % errors, so a pair differs in about 20 %.
        for (verdict, t) in judge_season(&episodes).iter().zip(&truth) {
            assert_span(&verdict.intro, t.0, t.1, 1.0, "intro at 20 % pair BER");
        }
        // At 19 % a side a pair differs in about 31 %: past what a run may
        // be, so whatever is found is not confident enough to write.
        let episodes: Vec<EpisodeFp> = (0..5)
            .map(|i| episode(&build(&mut rng, 12.0 * i as f64, Some(&theme), None, 0.19).0))
            .collect();
        for verdict in judge_season(&episodes) {
            assert!(verdict.intro.span().is_none(), "{:?}", verdict.intro);
        }
    }

    #[test]
    fn credits_end_at_the_file_end_or_before_a_post_credits_scene() {
        let mut rng = Rng(10);
        let end_theme = rng.words(50.0);
        let build_tail = |rng: &mut Rng, after: f64| {
            let words = [
                rng.words(500.0),
                rng.noisy(&end_theme, 0.1),
                rng.words(after),
            ]
            .concat();
            episode(&words)
        };
        // A 6 s production logo that differs per episode: credits run to the end.
        let season: Vec<EpisodeFp> = (0..5).map(|_| build_tail(&mut rng, 6.0)).collect();
        for (verdict, fp) in judge_season(&season).iter().zip(&season) {
            assert_span(
                &verdict.credits,
                500.0,
                secs(fp.duration_ms),
                0.5,
                "credits",
            );
        }
        // A 40 s scene after the credits: the marker stops where it starts.
        let season: Vec<EpisodeFp> = (0..5).map(|_| build_tail(&mut rng, 40.0)).collect();
        for verdict in judge_season(&season) {
            assert_span(
                &verdict.credits,
                500.0,
                550.0,
                0.5,
                "credits before a scene",
            );
        }
        // Shared audio two minutes before the end is a recurring cue, not credits.
        let season: Vec<EpisodeFp> = (0..5).map(|_| build_tail(&mut rng, 120.0)).collect();
        for verdict in judge_season(&season) {
            assert_eq!(
                verdict.credits.reason(),
                Some("shared_audio_not_at_end"),
                "{:?}",
                verdict.credits
            );
        }
    }

    #[test]
    fn a_shared_logo_at_the_very_end_alone_is_not_credits() {
        // Every episode ends on the same 6 s production logo, after credits
        // music that differs per episode: the start of the credits is unknown.
        let mut rng = Rng(11);
        let logo = rng.words(6.0);
        let season: Vec<EpisodeFp> = (0..5)
            .map(|_| episode(&[rng.words(600.0), rng.noisy(&logo, 0.08)].concat()))
            .collect();
        for verdict in judge_season(&season) {
            assert_eq!(verdict.credits.reason(), Some("too_short"), "{verdict:?}");
        }
    }

    #[test]
    fn credits_that_start_before_the_tail_region_stay_quiet() {
        // A shared closing stretch longer than the whole tail region: its
        // start cannot be seen.
        let mut rng = Rng(12);
        let closing = rng.words(230.0);
        let season: Vec<EpisodeFp> = (0..5)
            .map(|_| episode(&[rng.words(500.0), rng.noisy(&closing, 0.1)].concat()))
            .collect();
        for verdict in judge_season(&season) {
            assert_eq!(verdict.credits.reason(), Some("starts_before_window"));
        }
    }

    #[test]
    fn a_double_episode_is_judged_on_its_first_intro() {
        // One file holds two episodes back to back, so the theme plays twice;
        // the second play is outside the head region and changes nothing.
        let mut rng = Rng(13);
        let theme = rng.words(30.0);
        let mut season: Vec<EpisodeFp> = (0..4)
            .map(|i| episode(&build(&mut rng, 15.0 * i as f64, Some(&theme), None, 0.1).0))
            .collect();
        let double = [
            rng.words(42.0),
            rng.noisy(&theme, 0.1),
            rng.words(300.0),
            rng.noisy(&theme, 0.1),
            rng.words(400.0),
        ]
        .concat();
        season.push(episode(&double));
        let verdicts = judge_season(&season);
        assert_span(&verdicts[4].intro, 42.0, 72.0, 0.5, "double episode");
    }

    /// A season whose episodes open with a "previously on" card and clips of
    /// the episode before. Truth per episode: `(recap end, intro start)`.
    fn recap_season(
        rng: &mut Rng,
        clips: usize,
        clip_secs: f64,
        bed: f64,
        echo: bool,
    ) -> (Vec<EpisodeFp>, Vec<(f64, f64)>) {
        let theme = rng.words(30.0);
        let card = rng.words(3.5);
        let mut raw: Vec<Vec<u16>> = Vec::new();
        let mut truth = Vec::new();
        for i in 0..5 {
            let mut words = rng.noisy(&card, 0.08);
            if let Some(previous) = raw.last() {
                for c in 0..clips {
                    // Clips from all over the previous programme, each
                    // followed by a little new audio (a music bed, a card).
                    let at = words_in(((150 + 60 * c) * 1000) as u64);
                    let clip = &previous[at..at + words_in((clip_secs * 1000.0) as u64)];
                    words.extend(rng.noisy(clip, 0.1));
                    words.extend(rng.words(bed));
                }
            }
            let recap_end = secs(hop_ms(words.len()));
            if let (true, Some(previous)) = (echo, raw.last()) {
                // The new episode has begun, and quotes one line of the last.
                words.extend(rng.words(6.0));
                let at = words_in(620_000);
                words.extend(rng.noisy(&previous[at..at + words_in(4_000)], 0.1));
            }
            words.extend(rng.words(20.0 + i as f64));
            truth.push((recap_end, secs(hop_ms(words.len()))));
            words.extend(rng.noisy(&theme, 0.1));
            words.extend(rng.words(600.0));
            raw.push(words);
        }
        (raw.iter().map(|w| episode(w)).collect(), truth)
    }

    #[test]
    fn a_recap_of_the_previous_episode_is_marked_from_the_start() {
        let mut rng = Rng(14);
        let (season, truth) = recap_season(&mut rng, 6, 6.0, 1.0, false);
        let verdicts = judge_season(&season);
        assert_eq!(verdicts[0].recap.reason(), Some("no_previous_episode"));
        for (verdict, (recap_end, intro_start)) in verdicts.iter().zip(&truth).skip(1) {
            assert_span(&verdict.recap, 0.0, *recap_end, 1.5, "recap");
            let (recap, intro) = (verdict.recap.span().unwrap(), verdict.intro.span().unwrap());
            assert!(recap.end_ms <= intro.start_ms, "{recap:?} {intro:?}");
            assert!((secs(intro.start_ms) - intro_start).abs() < 0.5);
        }
    }

    #[test]
    fn one_line_quoted_after_the_recap_does_not_stretch_it() {
        let mut rng = Rng(21);
        let (season, truth) = recap_season(&mut rng, 6, 6.0, 1.0, true);
        let verdicts = judge_season(&season);
        for (verdict, (recap_end, _)) in verdicts.iter().zip(&truth).skip(1) {
            assert_span(&verdict.recap, 0.0, *recap_end, 1.5, "recap");
        }
    }

    #[test]
    fn two_replayed_clips_or_thin_coverage_are_not_a_recap() {
        let mut rng = Rng(15);
        // The card and two clips (a replayed cliffhanger): quiet.
        let (season, _) = recap_season(&mut rng, 2, 6.0, 1.0, false);
        for verdict in judge_season(&season).iter().skip(1) {
            assert_eq!(verdict.recap.reason(), Some("too_few_clips"), "{verdict:?}");
        }
        // Four short clips 15 s apart: mostly new audio.
        let (season, _) = recap_season(&mut rng, 4, 3.5, 15.0, false);
        for verdict in judge_season(&season).iter().skip(1) {
            assert_eq!(verdict.recap.reason(), Some("low_coverage"), "{verdict:?}");
        }
    }

    #[test]
    fn a_copy_of_the_previous_episode_is_not_a_recap() {
        let mut rng = Rng(16);
        let theme = rng.words(30.0);
        let one = build(&mut rng, 100.0, Some(&theme), None, 0.05).0;
        let copy = rng.noisy(&one, 0.05);
        let season = vec![
            episode(&one),
            episode(&copy),
            episode(&build(&mut rng, 50.0, Some(&theme), None, 0.05).0),
            episode(&build(&mut rng, 70.0, Some(&theme), None, 0.05).0),
        ];
        let verdicts = judge_season(&season);
        assert_eq!(verdicts[1].recap.reason(), Some("duplicate_like_content"));
    }

    #[test]
    fn partners_come_from_the_season_then_from_its_neighbours() {
        let slot = |key, season, episode| Slot {
            key,
            season,
            episode,
        };
        let show: Vec<Slot> = (1..=10)
            .map(|e| slot(e, 1, e))
            .chain((1..=3).map(|e| slot(100 + e, 2, e)))
            .chain([slot(200, 0, 1), slot(300, 3, 1)])
            .collect();
        // A full season needs nobody else.
        let (partners, same) = choose_partners(&show[4], &show);
        assert_eq!((partners.len(), same), (9, 9));
        assert_eq!(
            partners[..4].iter().map(|p| p.episode).collect::<Vec<_>>(),
            [4, 6, 3, 7]
        );
        // A three-episode season borrows the end of season 1 and the start of
        // season 3, never a special.
        let (partners, same) = choose_partners(&show[10], &show);
        assert_eq!(same, 2);
        assert_eq!(
            partners
                .iter()
                .map(|p| (p.season, p.episode))
                .collect::<Vec<_>>(),
            [(2, 2), (2, 3), (1, 10), (3, 1), (1, 9), (1, 8)]
        );
        // Specials stand alone.
        assert_eq!(choose_partners(&show[13], &show), (vec![], 0));
        // The episodes before S02E01 are the end of season 1.
        assert_eq!(
            previous_episodes(&show[10], &show)
                .iter()
                .map(|p| (p.season, p.episode))
                .collect::<Vec<_>>(),
            [(1, 10), (1, 9), (1, 8)]
        );
        assert!(previous_episodes(&show[0], &show).is_empty());
        // A file that fills two slots is one partner.
        let doubled = [slot(1, 1, 5), slot(2, 1, 3), slot(2, 1, 4), slot(3, 1, 6)];
        assert_eq!(
            choose_partners(&doubled[0], &doubled)
                .0
                .iter()
                .map(|p| p.key)
                .collect::<Vec<_>>(),
            [2, 3]
        );
    }

    fn bytes_of(pcm: &[i16]) -> Vec<u8> {
        pcm.iter().flat_map(|s| s.to_le_bytes()).collect()
    }

    #[test]
    fn the_even_grid_of_a_stream_is_the_duplicate_gates_hash() {
        use crate::dup_gate::testaudio::programme;
        let pcm = programme(77, 30.0);
        let whole = crate::dup_gate::hash_window(&pcm).unwrap();
        // Fed in odd-sized pieces of bytes, split mid-sample.
        let mut region = RegionCollector::default();
        for piece in bytes_of(&pcm).chunks(4097) {
            region.feed(piece);
        }
        let (region, decoded_ms) = region.finish(0);
        assert_eq!(decoded_ms, 30_000);
        let even: Vec<u16> = region.words.iter().step_by(2).copied().collect();
        let expected: Vec<u16> = whole.iter().map(|w| squeeze(*w)).collect();
        assert_eq!(even[..expected.len() - 1], expected[..expected.len() - 1]);
        assert_eq!(squeeze(0b0111), 0b11);
        assert_eq!(squeeze(0b1010), 0);
        assert_eq!(words_from_blob(&words_to_blob(&region.words)), region.words);
    }

    #[test]
    fn a_full_decode_yields_head_tail_and_body_with_the_silence_marked() {
        use crate::dup_gate::testaudio::programme;
        // 200 s; 4 s of digital silence from 0:30.
        let mut pcm = programme(78, 200.0);
        let rate = SAMPLE_RATE as usize;
        pcm[30 * rate..34 * rate].fill(0);
        let bytes = bytes_of(&pcm);
        let mut full = FullCollector::new(200_000, true).unwrap();
        for piece in bytes.chunks(65_537) {
            full.feed(piece);
        }
        let fp = full.finish().unwrap();
        assert_eq!(fp.duration_ms, 200_000);
        assert_eq!(fp.head.words.len(), words_in(70_000));
        assert!(
            fp.tail.words.len().abs_diff(words_in(60_000)) <= 10,
            "{}",
            fp.tail.words.len()
        );
        assert_eq!(fp.tail.start_ms, 140_000);
        let body = fp.body.as_ref().unwrap();
        let total = (pcm.len() - FRAME) / FINE_HOP - 1;
        assert!(
            body.len().abs_diff(total / BODY_STRIDE) <= 1,
            "{}",
            body.len()
        );
        assert_eq!(body[10], fp.head.words[40]);
        let silence: Vec<(u64, u64)> = fp.head.silence_ms().collect();
        assert_eq!(silence.len(), 1, "{silence:?}");
        assert!(silence[0].0.abs_diff(30_000) < 150, "{silence:?}");
        assert!(silence[0].1.abs_diff(34_000) < 150, "{silence:?}");
        // The same file decoded as two seeked regions gives the same regions.
        let mut head = RegionCollector::first(70_000);
        head.feed(&bytes[..71 * rate * 2]);
        let (head, _) = head.finish(0);
        assert_eq!(head, fp.head);
        let mut tail = RegionCollector::default();
        tail.feed(&bytes[140 * rate * 2..]);
        let (tail, decoded_ms) = tail.finish(140_000);
        assert_eq!(tail, fp.tail);
        assert_eq!(140_000 + decoded_ms, fp.duration_ms);
        // 2 bytes a word: 1507 head words, 1287 tail, 1076 body; 8 a silence.
        assert!(fp.stored_bytes() < 8_000, "{}", fp.stored_bytes());
        // Too short to judge.
        assert!(FullCollector::new(MIN_DURATION_MS - 1, true).is_none());
    }

    #[test]
    fn edges_from_real_hashed_audio_land_within_a_quarter_second() {
        use crate::dup_gate::testaudio::{programme, reencode};
        // Three episodes of real (synthetic PCM) audio with a 20 s theme at
        // different offsets that share no hop grid, re-encoded at different
        // gains. No whole-file part is kept, so their middles are not hashed.
        let rate = SAMPLE_RATE as f64;
        let theme = programme(90, 20.0);
        let offsets = [7.31, 41.07, 18.63];
        let episodes: Vec<EpisodeFp> = offsets
            .iter()
            .enumerate()
            .map(|(i, &at)| {
                let mut pcm = programme(91 + i as u64, at + 1.0);
                pcm.truncate((at * rate) as usize);
                pcm.extend(reencode(&theme, 0.5 + 0.15 * i as f64, 95 + i as u64));
                pcm.extend(programme(99 + i as u64, 165.0 - at));
                let mut full =
                    FullCollector::new(pcm.len() as u64 * 1000 / SAMPLE_RATE as u64, false)
                        .unwrap();
                full.feed(&bytes_of(&pcm));
                let fp = full.finish().unwrap();
                assert!(fp.body.is_none());
                fp
            })
            .collect();
        for (verdict, at) in judge_season(&episodes).iter().zip(offsets) {
            assert_span(&verdict.intro, at, at + 20.0, 0.25, "intro from PCM");
        }
    }
}
