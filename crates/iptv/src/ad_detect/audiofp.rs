//! Repeat detection on the audio fingerprint (one Haitsma-Kalker word per
//! 93 ms, see `signal`). Programme audio is rarely heard twice verbatim; an
//! advertisement is heard again in a later break and in other recordings.
//!
//! Two sources of repeats:
//! - inside the recording: audio heard again at least a minute away;
//! - the library: fingerprints of spots from ad breaks this detector already
//!   accepted in other recordings (table `ad_audio_prints`).
//!
//! A spot starts at a cut point, so audio is only compared from cut points:
//! the ten seconds after one against the ten seconds after another (or
//! against the start of a library print), a few words of shift either way.
//! That needs no exact word to survive a re-encode, and it bounds the work.
//!
//! A repeat is only ever supporting evidence. Theme music, idents and recaps
//! repeat too, so `breaks` never marks a stretch because it repeats: the
//! library only holds audio from breaks accepted on their structure, and a
//! repeat adds to a candidate that already has that structure.

use super::signal::HK_HOP_SECS;

/// A match is decided on the first 10 s after a cut point: 108 words.
const HEAD_WORDS: usize = 108;
/// ... of which this many must be usable (not silence) on both sides.
const MIN_PAIRS: usize = 80;
/// Share of differing bits below which two heads are the same audio.
/// Unrelated audio differs in half its bits; another encode of the same
/// audio in a tenth to a quarter.
const MAX_BER: f64 = 0.30;
/// A head whose first 16 words already differ this much is not compared on.
const QUICK_REJECT_BER: f64 = 0.42;
/// Two cut points are placed within 0.15 s each: try this many words of
/// shift either way (0.37 s).
const MAX_SHIFT: i64 = 4;
/// A match is followed past its head in steps of this many words while each
/// step still agrees this well.
const STEP_WORDS: usize = 27;
const STEP_MAX_BER: f64 = 0.36;
/// A repeat inside the recording counts only this far away (a minute).
const MIN_SELF_GAP_SECS: f64 = 60.0;
/// More cut points than this and repeats inside the recording are not looked
/// for (every pair is compared).
const MAX_ANCHORS: usize = 1500;
/// A library print must be this long to be kept or matched (10 s).
pub const MIN_PRINT_WORDS: usize = HEAD_WORDS - 2;
/// Longest print kept: two minutes.
pub const MAX_PRINT_WORDS: usize = (120.0 / HK_HOP_SECS) as usize;

/// The first word that starts at or after `secs`.
fn word_at(secs: f64) -> i64 {
    (secs / HK_HOP_SECS).ceil() as i64
}

/// One side of a comparison: words, which of them are usable, and where the
/// compared stretch starts (may be out of range: those words do not count).
#[derive(Clone, Copy)]
struct Side<'a> {
    words: &'a [u32],
    ok: Option<&'a [bool]>,
    start: i64,
}

impl Side<'_> {
    fn get(&self, k: usize) -> Option<u32> {
        let i = usize::try_from(self.start + k as i64).ok()?;
        let w = *self.words.get(i)?;
        self.ok.is_none_or(|ok| ok[i]).then_some(w)
    }
}

/// (differing bits, compared pairs) over words `from..to` of both sides.
fn differing(a: Side, b: Side, from: usize, to: usize) -> (u32, usize) {
    let (mut bits, mut pairs) = (0u32, 0usize);
    for k in from..to {
        if let (Some(x), Some(y)) = (a.get(k), b.get(k)) {
            bits += (x ^ y).count_ones();
            pairs += 1;
        }
    }
    (bits, pairs)
}

fn rate((bits, pairs): (u32, usize)) -> f64 {
    bits as f64 / (pairs.max(1) * 32) as f64
}

/// Whether the heads of `a` and `b` are the same audio, and if so how many
/// words the match runs for.
fn same_audio(a: Side, b: Side) -> Option<usize> {
    let quick = differing(a, b, 0, 16);
    if quick.1 >= 12 && rate(quick) > QUICK_REJECT_BER {
        return None;
    }
    let head = differing(a, b, 0, HEAD_WORDS);
    if head.1 < MIN_PAIRS || rate(head) > MAX_BER {
        return None;
    }
    let mut len = HEAD_WORDS;
    while len < MAX_PRINT_WORDS {
        let step = differing(a, b, len, len + STEP_WORDS);
        // Silence on either side (the gap after a spot) ends the match too.
        if step.1 < STEP_WORDS / 2 || rate(step) > STEP_MAX_BER {
            break;
        }
        len += STEP_WORDS;
    }
    Some(len)
}

/// `b` shifted a few words either way against `a`: the longest match.
fn best_shift(a: Side, b: Side) -> Option<(i64, usize)> {
    (-MAX_SHIFT..=MAX_SHIFT)
        .filter_map(|s| {
            let shifted = Side {
                start: b.start + s,
                ..b
            };
            same_audio(a, shifted).map(|len| (s, len))
        })
        .max_by_key(|&(s, len)| (len, -s.abs()))
}

fn mark(hit: &mut [bool], start: i64, len: usize) {
    let lo = (start.max(0) as usize).min(hit.len());
    let hi = ((start + len as i64).max(0) as usize).min(hit.len());
    hit[lo..hi].fill(true);
}

/// Per word: whether the audio after a cut point (`anchors`, seconds) is
/// heard again after another cut point at least a minute away.
pub fn self_repeats(words: &[u32], ok: &[bool], anchors: &[f64]) -> Vec<bool> {
    let mut hit = vec![false; words.len()];
    if anchors.len() > MAX_ANCHORS {
        return hit;
    }
    let side = |secs: f64| Side {
        words,
        ok: Some(ok),
        start: word_at(secs),
    };
    for (i, &p) in anchors.iter().enumerate() {
        for &q in &anchors[i + 1..] {
            if q - p < MIN_SELF_GAP_SECS {
                continue;
            }
            if let Some((shift, len)) = best_shift(side(p), side(q)) {
                // Never into the other airing.
                let len = len.min((word_at(q) - word_at(p)) as usize);
                mark(&mut hit, word_at(p), len);
                mark(&mut hit, word_at(q) + shift, len);
            }
        }
    }
    hit
}

/// One spot's audio from an accepted break, starting at its cut point.
#[derive(Clone, Debug, PartialEq)]
pub struct Print {
    /// Row id in `ad_audio_prints`; 0 for one not stored yet.
    pub id: i64,
    pub recording_id: String,
    pub words: Vec<u32>,
}

/// The prints a recording is matched against.
#[derive(Default)]
pub struct Library {
    prints: Vec<Print>,
}

impl Library {
    pub fn new(prints: Vec<Print>) -> Self {
        Library { prints }
    }

    pub fn len(&self) -> usize {
        self.prints.len()
    }

    pub fn is_empty(&self) -> bool {
        self.prints.is_empty()
    }

    pub fn prints(&self) -> &[Print] {
        &self.prints
    }

    /// Add prints (the eval tool carries one library across its files).
    pub fn extend(&mut self, more: Vec<Print>) {
        self.prints.extend(more);
    }

    /// Per word of the recording: whether the audio after a cut point
    /// (`anchors`, seconds) matches a print from another recording. Also the
    /// indexes of the prints that matched.
    pub fn matches(
        &self,
        words: &[u32],
        ok: &[bool],
        anchors: &[f64],
        recording_id: &str,
    ) -> (Vec<bool>, Vec<usize>) {
        let mut hit = vec![false; words.len()];
        let mut matched = Vec::new();
        for (p, print) in self.prints.iter().enumerate() {
            if print.recording_id == recording_id {
                continue;
            }
            let theirs = Side {
                words: &print.words,
                ok: None,
                start: 0,
            };
            for &secs in anchors {
                let ours = Side {
                    words,
                    ok: Some(ok),
                    start: word_at(secs),
                };
                if let Some((shift, len)) = best_shift(theirs, ours) {
                    mark(&mut hit, ours.start + shift, len.min(print.words.len()));
                    if matched.last() != Some(&p) {
                        matched.push(p);
                    }
                }
            }
        }
        (hit, matched)
    }
}

/// The print of the audio between two times, or None when it is too short or
/// mostly silence. Longer than two minutes keeps the first two.
pub fn print_of(
    words: &[u32],
    ok: &[bool],
    start_secs: f64,
    end_secs: f64,
    recording_id: &str,
) -> Option<Print> {
    let lo = (word_at(start_secs) as usize).min(words.len());
    let hi = ((end_secs / HK_HOP_SECS).floor() as usize).clamp(lo, words.len());
    let hi = hi.min(lo + MAX_PRINT_WORDS);
    let usable = ok[lo..hi].iter().filter(|&&b| b).count();
    (hi - lo >= MIN_PRINT_WORDS && usable * 2 >= hi - lo).then(|| Print {
        id: 0,
        recording_id: recording_id.to_string(),
        words: words[lo..hi].to_vec(),
    })
}

pub fn to_blob(words: &[u32]) -> Vec<u8> {
    words.iter().flat_map(|w| w.to_le_bytes()).collect()
}

pub fn from_blob(blob: &[u8]) -> Vec<u32> {
    blob.chunks_exact(4)
        .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect()
}

/// Share of the words between two times that are set in `hit`.
pub fn share(hit: &[bool], start_secs: f64, end_secs: f64) -> f64 {
    let lo = ((start_secs / HK_HOP_SECS) as usize).min(hit.len());
    let hi = ((end_secs / HK_HOP_SECS) as usize).clamp(lo, hit.len());
    if hi == lo {
        return 0.0;
    }
    hit[lo..hi].iter().filter(|&&b| b).count() as f64 / (hi - lo) as f64
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::ad_detect::signal::{AudioAnalyzer, Features, SAMPLE_RATE};

    /// Stand-in for broadcast audio (media-core's duplicate-gate synth):
    /// 250 ms notes of a seeded pitch with a harmonic over a little noise.
    pub(crate) fn sound(seed: u64, secs: f64) -> Vec<i16> {
        let mut state = seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        let mut next = move || {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (state >> 33) as f64 / (1u64 << 31) as f64
        };
        let n = (secs * SAMPLE_RATE as f64) as usize;
        let note = SAMPLE_RATE / 4;
        let mut out = Vec::with_capacity(n);
        let (mut f1, mut f2, mut amp) = (0.0, 0.0, 0.0);
        for i in 0..n {
            if i % note == 0 {
                f1 = 250.0 + next() * 1500.0;
                f2 = 250.0 + next() * 1500.0;
                amp = 0.2 + next() * 0.5;
            }
            let t = i as f64 / SAMPLE_RATE as f64;
            let tone = (2.0 * std::f64::consts::PI * f1 * t).sin()
                + 0.6 * (2.0 * std::f64::consts::PI * f2 * t).sin();
            let noise = (next() - 0.5) * 0.02;
            out.push(((tone * 0.5 * amp + noise) * 20000.0) as i16);
        }
        out
    }

    /// Another encode of the same audio: quieter, with its own noise.
    fn reencode(pcm: &[i16], seed: u64) -> Vec<i16> {
        let noise = sound(seed, pcm.len() as f64 / SAMPLE_RATE as f64);
        pcm.iter()
            .zip(&noise)
            .map(|(&s, &n)| (s as f64 * 0.8 + n as f64 * 0.03) as i16)
            .collect()
    }

    pub(crate) fn hashed(pcm: &[i16]) -> (Vec<u32>, Vec<bool>) {
        let mut an = AudioAnalyzer::default();
        an.push(pcm);
        let mut f = Features::default();
        an.finish(&mut f);
        (f.words, f.word_ok)
    }

    #[test]
    fn a_spot_aired_twice_is_found_and_the_programme_between_is_not() {
        let spot = sound(100, 15.0);
        let mut pcm = sound(1, 120.0);
        pcm.extend(&spot);
        pcm.extend(sound(2, 180.0));
        // The second airing: another encode, off the hop grid, and its cut
        // point placed a little late.
        pcm.extend(vec![0i16; 137]);
        pcm.extend(reencode(&spot, 9));
        pcm.extend(sound(3, 60.0));
        let (words, ok) = hashed(&pcm);
        let second = 315.0 + 137.0 / SAMPLE_RATE as f64;
        let anchors = [60.0, 120.0, 135.0, 200.0, second + 0.12, second + 15.0];
        let hit = self_repeats(&words, &ok, &anchors);
        assert!(share(&hit, 120.5, 129.5) > 0.95, "first airing");
        assert!(share(&hit, 315.5, 324.5) > 0.95, "second airing");
        assert_eq!(share(&hit, 5.0, 119.0), 0.0);
        assert_eq!(share(&hit, 136.0, 314.0), 0.0);
        assert_eq!(share(&hit, 331.0, 375.0), 0.0);
    }

    #[test]
    fn a_repeat_inside_a_minute_silence_and_too_many_cut_points_are_not_repeats() {
        let jingle = sound(7, 12.0);
        let mut pcm = sound(1, 30.0);
        pcm.extend(&jingle);
        pcm.extend(sound(2, 20.0));
        pcm.extend(&jingle);
        // Two silences a long way apart are not the same audio.
        pcm.extend(vec![0i16; 20 * SAMPLE_RATE]);
        pcm.extend(sound(3, 60.0));
        pcm.extend(vec![0i16; 20 * SAMPLE_RATE]);
        let (words, ok) = hashed(&pcm);
        let anchors = [30.0, 62.0, 74.0, 154.0];
        assert!(self_repeats(&words, &ok, &anchors).iter().all(|h| !h));
        // The jingle a minute apart is one; unless the cut points are too many.
        let mut pcm = jingle.clone();
        pcm.extend(sound(4, 60.0));
        pcm.extend(&jingle);
        let (words, ok) = hashed(&pcm);
        assert!(share(&self_repeats(&words, &ok, &[0.0, 72.0]), 0.5, 9.5) > 0.95);
        let many: Vec<f64> = (0..=MAX_ANCHORS).map(|i| i as f64 * 0.05).collect();
        assert!(self_repeats(&words, &ok, &many).iter().all(|h| !h));
    }

    #[test]
    fn the_library_matches_a_spot_from_another_recording_only() {
        let spot = sound(100, 30.0);
        let (spot_words, spot_ok) = hashed(&spot);
        let print = print_of(&spot_words, &spot_ok, 0.0, 30.0, "rec-a").unwrap();
        assert!(print.words.len() >= 300);
        let lib = Library::new(vec![print.clone()]);

        let mut pcm = sound(5, 90.0);
        pcm.extend(vec![0i16; 300]);
        pcm.extend(reencode(&spot, 11));
        pcm.extend(sound(6, 90.0));
        let (words, ok) = hashed(&pcm);
        let anchors = [40.0, 90.2, 120.1];
        let (hit, matched) = lib.matches(&words, &ok, &anchors, "rec-b");
        assert_eq!(matched, vec![0]);
        assert!(share(&hit, 91.0, 119.0) > 0.95);
        assert_eq!(share(&hit, 0.0, 89.0), 0.0);
        assert_eq!(share(&hit, 121.0, 180.0), 0.0);
        // Its own recording's prints say nothing about it.
        let (own, matched) = lib.matches(&words, &ok, &anchors, "rec-a");
        assert!(matched.is_empty() && own.iter().all(|h| !h));
        // Unrelated audio matches nothing, whatever the cut points.
        let (other, ok) = hashed(&sound(77, 120.0));
        let every: Vec<f64> = (0..110).map(f64::from).collect();
        assert!(lib.matches(&other, &ok, &every, "rec-c").1.is_empty());
    }

    #[test]
    fn unrelated_audio_never_matches_at_any_pair_of_cut_points() {
        // Twenty minutes of nothing repeated, a cut point every 3 s: 72 000
        // pairs, nine shifts each.
        let (words, ok) = hashed(&sound(31, 1200.0));
        let anchors: Vec<f64> = (0..400).map(|i| i as f64 * 3.0).collect();
        assert!(self_repeats(&words, &ok, &anchors).iter().all(|h| !h));
    }

    #[test]
    fn prints_round_trip_as_blobs_and_refuse_silence_and_scraps() {
        let (words, ok) = hashed(&sound(3, 20.0));
        assert_eq!(from_blob(&to_blob(&words)), words);
        assert!(print_of(&words, &ok, 0.0, 8.0, "r").is_none());
        let (quiet, ok) = hashed(&vec![0i16; 20 * SAMPLE_RATE]);
        assert!(print_of(&quiet, &ok, 0.0, 20.0, "r").is_none());
    }
}
