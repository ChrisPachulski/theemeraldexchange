//! The channel logo: broadcasters burn a small static graphic into a corner
//! of the programme and take it away for the ads, so its absence tells a
//! break from the programme even where nothing goes black.
//!
//! Nothing is known about the logo beforehand. It is learned per recording
//! from the per-second corner edge maps: a logo pixel shows an edge in most
//! seconds of the recording (the programme is most of the recording), while
//! picture content moves and does not. Presence in one second is then the
//! share of the learned pixels that show an edge.

use super::signal::{CH, CORNER_BITS, CW, EDGE_WORDS};

/// Fewer learned pixels than this is not a logo.
const MIN_PIXELS: usize = 14;
/// More than this share of a corner is a still picture, not a logo.
const MAX_CORNER_SHARE: f64 = 0.30;
/// Fewer seconds with a picture than this is too little to learn from.
const MIN_SECONDS: usize = 120;
/// First pass: a pixel with an edge in this share of all seconds may be logo.
const FIRST_SHARE: f64 = 0.6;
/// A second counts as "logo on" in the first pass at this presence.
const ON_PRESENCE: f32 = 0.6;
/// The logo must be on for this share of the recording to be believed.
const MIN_ON_SHARE: f64 = 0.4;
/// Second pass: a logo pixel has an edge in this share of the on seconds.
const SECOND_SHARE: f64 = 0.8;
/// A row or column with this share of its pixels learned is a straight line
/// across the corner (a letterbox bar's edge), not a logo.
const LINE_SHARE: f64 = 0.6;

#[derive(Clone, Debug)]
pub struct Logo {
    /// Per second: share of the logo's pixels showing an edge, NaN for a
    /// second with no picture.
    pub presence: Vec<f32>,
    /// 0 top-left, 1 top-right, 2 bottom-left, 3 bottom-right.
    pub corner: usize,
    pub pixels: usize,
}

fn bit(words: &[u64], i: usize) -> bool {
    words[i / 64] >> (i % 64) & 1 == 1
}

/// The pixels of corner `c` with an edge in at least `share` of the seconds
/// `pick` selects, as a list of bit indexes into one second's words.
fn frequent(
    edges: &[u64],
    c: usize,
    seconds: impl Iterator<Item = usize>,
    share: f64,
) -> Vec<usize> {
    let mut count = vec![0u32; CORNER_BITS];
    let mut n = 0u32;
    for s in seconds {
        let words = &edges[s * EDGE_WORDS..(s + 1) * EDGE_WORDS];
        for (p, k) in count.iter_mut().enumerate() {
            *k += bit(words, c * CORNER_BITS + p) as u32;
        }
        n += 1;
    }
    let need = (share * n as f64).ceil().max(1.0) as u32;
    (0..CORNER_BITS)
        .filter(|&p| count[p] >= need)
        .map(|p| c * CORNER_BITS + p)
        .collect()
}

fn presence_of(edges: &[u64], s: usize, mask: &[usize]) -> f32 {
    let words = &edges[s * EDGE_WORDS..(s + 1) * EDGE_WORDS];
    mask.iter().filter(|&&b| bit(words, b)).count() as f32 / mask.len() as f32
}

/// Drop the pixels of rows and columns that are mostly learned: a line.
fn without_lines(mask: Vec<usize>, c: usize) -> Vec<usize> {
    let (mut rows, mut cols) = ([0usize; CH], [0usize; CW]);
    for &b in &mask {
        let p = b - c * CORNER_BITS;
        rows[p / CW] += 1;
        cols[p % CW] += 1;
    }
    // The gradient is not taken on the border, so a full line has two fewer.
    let line = |n: usize, of: usize| n as f64 >= LINE_SHARE * (of - 2) as f64;
    mask.into_iter()
        .filter(|&b| {
            let p = b - c * CORNER_BITS;
            !line(rows[p / CW], CW) && !line(cols[p % CW], CH)
        })
        .collect()
}

/// Learn the logo from `edges` (EDGE_WORDS words per second) and score every
/// second. None when no corner holds something that behaves like a logo.
pub fn learn(edges: &[u64], info: &[bool]) -> Option<Logo> {
    let secs: Vec<usize> = (0..info.len()).filter(|&s| info[s]).collect();
    if secs.len() < MIN_SECONDS {
        return None;
    }
    let mut best: Option<(usize, Vec<usize>)> = None;
    for c in 0..4 {
        let first = without_lines(frequent(edges, c, secs.iter().copied(), FIRST_SHARE), c);
        if first.len() < MIN_PIXELS {
            continue;
        }
        let on: Vec<usize> = secs
            .iter()
            .copied()
            .filter(|&s| presence_of(edges, s, &first) >= ON_PRESENCE)
            .collect();
        if (on.len() as f64) < MIN_ON_SHARE * secs.len() as f64 {
            continue;
        }
        let mask = without_lines(frequent(edges, c, on.into_iter(), SECOND_SHARE), c);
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
            if info[s] {
                presence_of(edges, s, &mask)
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

    /// A 12x6 outlined box near the top-right corner's inner edge.
    fn logo_pixels() -> Vec<usize> {
        let mut px = Vec::new();
        for x in 50..62 {
            for y in 10..16 {
                if x == 50 || x == 61 || y == 10 || y == 15 {
                    px.push(CORNER_BITS + y * CW + x);
                }
            }
        }
        px
    }

    /// Edge maps for `on` (logo shown or not, per second): picture noise in
    /// every corner, the logo's pixels where on, plus `extra` every second.
    pub(crate) fn edge_maps(on: &[bool], extra: &[usize], seed: u64) -> Vec<u64> {
        let mut r = rng(seed);
        let mut out = vec![0u64; on.len() * EDGE_WORDS];
        for (s, &shown) in on.iter().enumerate() {
            let words = &mut out[s * EDGE_WORDS..(s + 1) * EDGE_WORDS];
            for b in 0..4 * CORNER_BITS {
                if r() < 0.15 {
                    words[b / 64] |= 1 << (b % 64);
                }
            }
            let logo = logo_pixels();
            let shown = if shown { logo.as_slice() } else { &[] };
            for &b in shown.iter().chain(extra) {
                // A logo pixel misses now and then over a busy picture.
                if r() < 0.95 {
                    words[b / 64] |= 1 << (b % 64);
                } else {
                    words[b / 64] &= !(1 << (b % 64));
                }
            }
            if !shown.is_empty() {
                continue;
            }
            for &b in &logo {
                if r() < 0.85 {
                    words[b / 64] &= !(1 << (b % 64));
                }
            }
        }
        out
    }

    /// 10 minutes with the logo off for 3:00-5:00.
    pub(crate) fn programme_with_a_break() -> Vec<bool> {
        (0..600).map(|s| !(180..300).contains(&s)).collect()
    }

    #[test]
    fn learns_the_logo_and_scores_its_absence_in_the_break() {
        let on = programme_with_a_break();
        let logo = learn(&edge_maps(&on, &[], 1), &vec![true; 600]).unwrap();
        assert_eq!(logo.corner, 1);
        assert_eq!(logo.pixels, logo_pixels().len());
        let smooth = smoothed(&logo.presence);
        for (s, &shown) in on.iter().enumerate() {
            if shown {
                assert!(smooth[s] > 0.8, "second {s}: {}", smooth[s]);
            } else {
                assert!(smooth[s] < 0.35, "second {s}: {}", smooth[s]);
            }
        }
    }

    #[test]
    fn a_letterbox_edge_across_the_corner_is_not_part_of_the_logo() {
        let on = programme_with_a_break();
        // A full-width line in the bottom-left corner and across the logo's.
        let line: Vec<usize> = (1..CW - 1)
            .flat_map(|x| [2 * CORNER_BITS + 30 * CW + x, CORNER_BITS + 30 * CW + x])
            .collect();
        let logo = learn(&edge_maps(&on, &line, 2), &vec![true; 600]).unwrap();
        assert_eq!((logo.corner, logo.pixels), (1, logo_pixels().len()));
        assert!(smoothed(&logo.presence)[240] < 0.35);
    }

    #[test]
    fn no_logo_is_learned_from_moving_pictures_a_still_slate_or_a_short_clip() {
        let never = vec![false; 600];
        assert!(learn(&edge_maps(&never, &[], 3), &vec![true; 600]).is_none());
        // A still picture: two fifths of a corner never change.
        let still: Vec<usize> = (0..CORNER_BITS).filter(|p| p % 5 < 2).collect();
        assert!(learn(&edge_maps(&never, &still, 4), &vec![true; 600]).is_none());
        let short = vec![true; 60];
        assert!(learn(&edge_maps(&short, &[], 5), &[true; 60]).is_none());
        // A logo shown for a fifth of the recording is not a channel logo.
        let rare: Vec<bool> = (0..600).map(|s| s < 120).collect();
        assert!(learn(&edge_maps(&rare, &[], 6), &vec![true; 600]).is_none());
    }

    #[test]
    fn dark_seconds_are_unknown_and_smoothing_carries_the_last_known_value() {
        let on = programme_with_a_break();
        let mut info = vec![true; 600];
        info[100..104].fill(false);
        let logo = learn(&edge_maps(&on, &[], 7), &info).unwrap();
        assert!(logo.presence[101].is_nan());
        assert!(smoothed(&logo.presence)[101] > 0.8);
        assert_eq!(
            smoothed(&[f32::NAN, 0.25, f32::NAN]),
            vec![0.25, 0.25, 0.25]
        );
    }
}
