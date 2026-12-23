//! The channel logo: broadcasters burn a small static graphic into a corner
//! of the programme and take it away for the ads, so its absence tells a
//! break from the programme even where nothing goes black.
//!
//! Nothing is known about the logo beforehand. It is learned per recording
//! from the per-second corner edge maps: a logo pixel shows an edge, with
//! the same direction of brightening, in most seconds of the recording (the
//! programme is most of the recording), while picture content moves and
//! does not. Presence in one second is then the share of the learned pixels
//! that show their edge in their direction. The direction matters: a busy
//! advertisement puts an edge on most pixels, the logo's among them, but
//! only one in four of those points the logo's way.

use super::signal::{CH, CORNER_BITS, CW, EDGE_WORDS};

/// Edge directions kept apart: brightening to the right, left, down, up.
pub const DIRS: usize = 4;
/// Fewer learned pixels than this is not a logo.
const MIN_PIXELS: usize = 14;
/// More than this share of a corner is a still picture, not a logo.
const MAX_CORNER_SHARE: f64 = 0.30;
/// Fewer seconds with a picture than this is too little to learn from.
const MIN_SECONDS: usize = 120;
/// First pass: a pixel with its edge in this share of all seconds may be
/// logo. A short recording can be nearly half advertising; a picture edge
/// pointing one way at one pixel this often is still no accident.
const FIRST_SHARE: f64 = 0.35;
/// A second counts as "logo on" in the first pass at this presence.
const ON_PRESENCE: f32 = 0.6;
/// The logo must be on for this share of the recording to be believed.
const MIN_ON_SHARE: f64 = 0.3;
/// Second pass: a logo pixel has its edge in this share of the on seconds.
const SECOND_SHARE: f64 = 0.8;
/// A row or column with this share of its pixels learned is a straight line
/// across the corner (a letterbox bar's edge), not a logo.
const LINE_SHARE: f64 = 0.6;

/// The edge maps of a recording: per second, for each corner kept, DIRS
/// bit planes of CORNER_BITS (EDGE_WORDS words a corner).
#[derive(Clone, Copy)]
pub struct EdgeMaps<'a> {
    pub words: &'a [u64],
    /// The one corner kept, or None while all four are.
    pub corner: Option<usize>,
}

impl EdgeMaps<'_> {
    fn stride(&self) -> usize {
        if self.corner.is_some() {
            EDGE_WORDS
        } else {
            4 * EDGE_WORDS
        }
    }

    fn corners(&self) -> std::ops::Range<usize> {
        match self.corner {
            Some(c) => c..c + 1,
            None => 0..4,
        }
    }

    /// The planes of corner `c` in second `s`.
    fn block(&self, s: usize, c: usize) -> &[u64] {
        let at = s * self.stride()
            + if self.corner.is_some() {
                0
            } else {
                c * EDGE_WORDS
            };
        &self.words[at..at + EDGE_WORDS]
    }
}

#[derive(Clone, Debug)]
pub struct Logo {
    /// Per second: share of the logo's pixels showing their edge, NaN for a
    /// second with no picture.
    pub presence: Vec<f32>,
    /// 0 top-left, 1 top-right, 2 bottom-left, 3 bottom-right.
    pub corner: usize,
    pub pixels: usize,
}

fn bit(words: &[u64], i: usize) -> bool {
    words[i / 64] >> (i % 64) & 1 == 1
}

/// Per (direction, pixel) of corner `c`: in how many of `seconds` it shows
/// an edge; and how many seconds there were.
fn edge_counts(maps: &EdgeMaps, c: usize, seconds: impl Iterator<Item = usize>) -> (Vec<u32>, u32) {
    let mut count = vec![0u32; DIRS * CORNER_BITS];
    let mut n = 0u32;
    for s in seconds {
        let block = maps.block(s, c);
        for (i, k) in count.iter_mut().enumerate() {
            *k += bit(block, i) as u32;
        }
        n += 1;
    }
    (count, n)
}

/// The (direction, pixel) bits set in at least `share` of the counted seconds.
fn frequent((count, n): &(Vec<u32>, u32), share: f64) -> Vec<usize> {
    let need = (share * *n as f64).ceil().max(1.0) as u32;
    (0..count.len()).filter(|&i| count[i] >= need).collect()
}

fn presence_of(block: &[u64], mask: &[usize]) -> f32 {
    mask.iter().filter(|&&b| bit(block, b)).count() as f32 / mask.len() as f32
}

/// Drop the pixels of rows and columns that are mostly learned: a line.
fn without_lines(mask: Vec<usize>) -> Vec<usize> {
    let (mut rows, mut cols) = ([0usize; CH], [0usize; CW]);
    for &b in &mask {
        let p = b % CORNER_BITS;
        rows[p / CW] += 1;
        cols[p % CW] += 1;
    }
    // The gradient is not taken on the border, so a full line has two fewer.
    let line = |n: usize, of: usize| n as f64 >= LINE_SHARE * (of - 2) as f64;
    mask.into_iter()
        .filter(|&b| {
            let p = b % CORNER_BITS;
            !line(rows[p / CW], CW) && !line(cols[p % CW], CH)
        })
        .collect()
}

/// Learn the logo and score every second. None when no corner holds
/// something that behaves like a logo.
pub fn learn(maps: &EdgeMaps, info: &[bool]) -> Option<Logo> {
    let total = (maps.words.len() / maps.stride()).min(info.len());
    let secs: Vec<usize> = (0..total).filter(|&s| info[s]).collect();
    if secs.len() < MIN_SECONDS {
        return None;
    }
    let mut best: Option<(usize, Vec<usize>)> = None;
    for c in maps.corners() {
        let first = without_lines(frequent(
            &edge_counts(maps, c, secs.iter().copied()),
            FIRST_SHARE,
        ));
        if first.len() < MIN_PIXELS {
            continue;
        }
        let on: Vec<usize> = secs
            .iter()
            .copied()
            .filter(|&s| presence_of(maps.block(s, c), &first) >= ON_PRESENCE)
            .collect();
        if (on.len() as f64) < MIN_ON_SHARE * secs.len() as f64 {
            continue;
        }
        let mask = without_lines(frequent(
            &edge_counts(maps, c, on.into_iter()),
            SECOND_SHARE,
        ));
        let too_big = mask.len() as f64 > MAX_CORNER_SHARE * CORNER_BITS as f64;
        if mask.len() < MIN_PIXELS || too_big {
            continue;
        }
        if best.as_ref().is_none_or(|(_, m)| mask.len() > m.len()) {
            best = Some((c, mask));
        }
    }
    let (corner, mask) = best?;
    let presence = (0..info.len())
        .map(|s| {
            if s < total && info[s] {
                presence_of(maps.block(s, corner), &mask)
            } else {
                f32::NAN
            }
        })
        .collect();
    Some(Logo {
        presence,
        corner,
        pixels: mask.len(),
    })
}

/// Presence with the unknown seconds filled from the last known one and a
/// 5-second median over it, so one odd second does not read as a transition.
pub fn smoothed(presence: &[f32]) -> Vec<f32> {
    let first = presence
        .iter()
        .copied()
        .find(|v| !v.is_nan())
        .unwrap_or(0.0);
    let mut last = first;
    let filled: Vec<f32> = presence
        .iter()
        .map(|&v| {
            if !v.is_nan() {
                last = v;
            }
            last
        })
        .collect();
    (0..filled.len())
        .map(|i| {
            let lo = i.saturating_sub(2);
            let hi = (i + 3).min(filled.len());
            let mut w = filled[lo..hi].to_vec();
            w.sort_by(f32::total_cmp);
            w[w.len() / 2]
        })
        .collect()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn rng(seed: u64) -> impl FnMut() -> f64 {
        let mut s = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        move || {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            (s >> 11) as f64 / (1u64 << 53) as f64
        }
    }

    /// Bits a second: four corners of DIRS planes.
    const SECOND_BITS: usize = 4 * DIRS * CORNER_BITS;

    /// The bit of pixel (x, y) of corner `c` brightening in direction `d`.
    fn at(c: usize, d: usize, x: usize, y: usize) -> usize {
        c * DIRS * CORNER_BITS + d * CORNER_BITS + y * CW + x
    }

    /// A 12x6 outlined box in the top-right corner: its left side brightens
    /// to the right, its right side to the left, top down, bottom up.
    fn logo_bits() -> Vec<usize> {
        let mut bits = Vec::new();
        for y in 10..16 {
            bits.push(at(1, 0, 50, y));
            bits.push(at(1, 1, 61, y));
        }
        for x in 51..61 {
            bits.push(at(1, 2, x, 10));
            bits.push(at(1, 3, x, 15));
        }
        bits
    }

    fn set(words: &mut [u64], b: usize, on: bool) {
        if on {
            words[b / 64] |= 1 << (b % 64);
        } else {
            words[b / 64] &= !(1 << (b % 64));
        }
    }

    /// Edge maps for `on` (logo shown or not, per second): picture edges on
    /// a share `busy(second)` of all pixels in a random direction, the
    /// logo's bits where on, plus `extra` every second.
    fn edge_maps_busy(
        on: &[bool],
        extra: &[usize],
        seed: u64,
        busy: impl Fn(usize) -> f64,
    ) -> Vec<u64> {
        let mut r = rng(seed);
        let mut out = vec![0u64; on.len() * 4 * EDGE_WORDS];
        for (s, &shown) in on.iter().enumerate() {
            let words = &mut out[s * 4 * EDGE_WORDS..(s + 1) * 4 * EDGE_WORDS];
            for c in 0..4 {
                for p in 0..CORNER_BITS {
                    if r() < busy(s) {
                        let d = (r() * DIRS as f64) as usize;
                        set(words, c * DIRS * CORNER_BITS + d * CORNER_BITS + p, true);
                    }
                }
            }
            let logo = logo_bits();
            for &b in &logo {
                // The logo's own edge wins over the picture's while it is
                // up (and misses now and then); none of it when it is not.
                if shown {
                    let p = b % CORNER_BITS;
                    for d in 0..DIRS {
                        set(words, at(1, d, p % CW, p / CW), false);
                    }
                    set(words, b, r() < 0.95);
                }
            }
            for &b in extra {
                set(words, b, true);
            }
        }
        debug_assert_eq!(out.len() * 64, on.len() * SECOND_BITS);
        out
    }

    pub(crate) fn edge_maps(on: &[bool], extra: &[usize], seed: u64) -> Vec<u64> {
        edge_maps_busy(on, extra, seed, |_| 0.15)
    }

    fn all(words: &[u64]) -> EdgeMaps<'_> {
        EdgeMaps {
            words,
            corner: None,
        }
    }

    /// 10 minutes with the logo off for 3:00-5:00.
    pub(crate) fn programme_with_a_break() -> Vec<bool> {
        (0..600).map(|s| !(180..300).contains(&s)).collect()
    }

    fn assert_follows(presence: &[f32], on: &[bool]) {
        let smooth = smoothed(presence);
        for (s, &shown) in on.iter().enumerate() {
            if shown {
                assert!(smooth[s] > 0.8, "second {s}: {}", smooth[s]);
            } else {
                assert!(smooth[s] < 0.4, "second {s}: {}", smooth[s]);
            }
        }
    }

    #[test]
    fn learns_the_logo_and_scores_its_absence_in_the_break() {
        let on = programme_with_a_break();
        let maps = edge_maps(&on, &[], 1);
        let logo = learn(&all(&maps), &vec![true; 600]).unwrap();
        assert_eq!(logo.corner, 1);
        assert_eq!(logo.pixels, logo_bits().len());
        assert_follows(&logo.presence, &on);
    }

    #[test]
    fn a_busy_advertisement_does_not_read_as_the_logo() {
        // In the break nine pixels in ten show an edge (a textured picture
        // that stands still): the logo's pixels among them, but mostly not
        // in the logo's directions.
        let on = programme_with_a_break();
        let busy = |s: usize| if (180..300).contains(&s) { 0.9 } else { 0.15 };
        let maps = edge_maps_busy(&on, &[], 8, busy);
        let logo = learn(&all(&maps), &vec![true; 600]).unwrap();
        assert_eq!((logo.corner, logo.pixels), (1, logo_bits().len()));
        assert_follows(&logo.presence, &on);
    }

    #[test]
    fn the_logo_is_found_in_one_kept_corner_as_in_all_four() {
        let on = programme_with_a_break();
        let maps = edge_maps(&on, &[], 9);
        // Keep corner 1 only, as the analyzer does once it has chosen.
        let mut kept = Vec::new();
        for s in 0..600 {
            let at = s * 4 * EDGE_WORDS + EDGE_WORDS;
            kept.extend_from_slice(&maps[at..at + EDGE_WORDS]);
        }
        let one = EdgeMaps {
            words: &kept,
            corner: Some(1),
        };
        let logo = learn(&one, &vec![true; 600]).unwrap();
        assert_eq!((logo.corner, logo.pixels), (1, logo_bits().len()));
        assert_follows(&logo.presence, &on);
    }

    #[test]
    fn a_letterbox_edge_across_the_corner_is_not_part_of_the_logo() {
        let on = programme_with_a_break();
        // A full-width line in the bottom-left corner and across the logo's.
        let line: Vec<usize> = (1..CW - 1)
            .flat_map(|x| [at(2, 2, x, 30), at(1, 2, x, 30)])
            .collect();
        let maps = edge_maps(&on, &line, 2);
        let logo = learn(&all(&maps), &vec![true; 600]).unwrap();
        assert_eq!((logo.corner, logo.pixels), (1, logo_bits().len()));
        assert!(smoothed(&logo.presence)[240] < 0.3);
    }

    #[test]
    fn no_logo_is_learned_from_moving_pictures_a_still_slate_or_a_short_clip() {
        let never = vec![false; 600];
        assert!(learn(&all(&edge_maps(&never, &[], 3)), &vec![true; 600]).is_none());
        // A still picture: two fifths of a corner never change.
        let still: Vec<usize> = (0..CORNER_BITS)
            .filter(|p| p % 5 < 2)
            .map(|p| at(0, 0, p % CW, p / CW))
            .collect();
        assert!(learn(&all(&edge_maps(&never, &still, 4)), &vec![true; 600]).is_none());
        let short = vec![true; 60];
        assert!(learn(&all(&edge_maps(&short, &[], 5)), &[true; 60]).is_none());
        // A logo shown for a fifth of the recording is not a channel logo.
        let rare: Vec<bool> = (0..600).map(|s| s < 120).collect();
        assert!(learn(&all(&edge_maps(&rare, &[], 6)), &vec![true; 600]).is_none());
    }

    #[test]
    fn dark_seconds_are_unknown_and_smoothing_carries_the_last_known_value() {
        let on = programme_with_a_break();
        let mut info = vec![true; 600];
        info[100..104].fill(false);
        let maps = edge_maps(&on, &[], 7);
        let logo = learn(&all(&maps), &info).unwrap();
        assert!(logo.presence[101].is_nan());
        assert!(smoothed(&logo.presence)[101] > 0.8);
        assert_eq!(
            smoothed(&[f32::NAN, 0.25, f32::NAN]),
            vec![0.25, 0.25, 0.25]
        );
    }
}
