//! From features to ad breaks: pure arithmetic, no I/O.
//!
//! 1. Cut points. A black run that meets a silence, or a silence with a hard
//!    picture cut inside it, is where one piece of the broadcast ends and the
//!    next begins. Each is placed to a fraction of a second.
//! 2. Segments. The cut points (and the cuts where the channel logo goes or
//!    comes back) split the recording into segments.
//! 3. Which segments look like advertising: a segment whose length is a spot
//!    length (10, 15, 20, 30 ... seconds) between two cut points, or a short
//!    one the logo is absent from.
//! 4. Breaks. Runs of such segments, trimmed to start and end with a spot,
//!    are scored on all the evidence together (spot structure, logo,
//!    repeats, cut rate, loudness, aspect, length) and only a run above the
//!    confidence threshold becomes a marker. Its edges are the cut points
//!    that bound it.
//!
//! Marking programme as an ad is far worse than missing an ad, so every rule
//! leans to silence: spot structure alone needs three spots in a row, a
//! present logo vetoes, a repeat or a missing logo alone never marks, and a
//! break needs at least two spots between cut points in it.
//!
//! The weights are priors from how broadcasts are built, not fitted values:
//! there was no labelled recording to fit to. `ad-eval` scores a change to
//! any of them against hand-labelled recordings. Bump RULE_VERSION with one.

use serde::Serialize;

use super::audiofp;
use super::logo;
use super::signal::{BLACK_MEAN, BLACK_STD, BLOCK_SECS, FPS, Features};

/// Bump when the rules change: finished recordings are analysed again.
pub const RULE_VERSION: i64 = 1;

/// Spot lengths in seconds: every multiple of 5 from 10 to 60, then 75, 90, 120.
const SPOT_SECS: [f64; 14] = [
    10.0, 15.0, 20.0, 25.0, 30.0, 35.0, 40.0, 45.0, 50.0, 55.0, 60.0, 75.0, 90.0, 120.0,
];
/// A segment longer than this is not one spot.
const MAX_SPOT_SECS: f64 = 125.0;

#[derive(Clone, Debug)]
pub struct Params {
    /// A break below this confidence is not written.
    pub min_confidence: f64,
    /// How far a segment may be from a spot length and still be one.
    pub spot_tolerance_secs: f64,
}

impl Default for Params {
    fn default() -> Self {
        Params {
            min_confidence: 0.8,
            spot_tolerance_secs: 0.4,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CutKind {
    /// The start or end of the file.
    Edge,
    /// The logo went or came back with no picture cut to place it on.
    LogoOnly,
    /// A hard picture cut where the logo went or came back.
    LogoCut,
    /// A silence with a hard picture cut inside it.
    SilenceCut,
    /// A black run in a silence.
    BlackSilence,
}

impl CutKind {
    fn strong(self) -> bool {
        matches!(self, CutKind::SilenceCut | CutKind::BlackSilence)
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CutPoint {
    /// The best estimate, used to measure segment lengths.
    pub secs: f64,
    /// The cut is somewhere in `lo..=hi` (a picture cut is only known to
    /// the analysis frame, 0.2 s). A break starts at the `hi` of its first
    /// cut point and ends at the `lo` of its last, so that uncertainty costs
    /// a sliver of advertising, never programme.
    pub lo: f64,
    pub hi: f64,
    pub kind: CutKind,
}

/// Half an analysis frame: how far either side of its estimate a picture
/// cut may really be.
const HALF_FRAME: f64 = 0.5 / FPS as f64;

impl CutPoint {
    /// A cut point placed exactly (or as well as it can be).
    pub fn at(secs: f64, kind: CutKind) -> CutPoint {
        CutPoint {
            secs,
            lo: secs,
            hi: secs,
            kind,
        }
    }
}

/// Runs of `true`, as half-open index ranges.
fn runs(flags: impl Iterator<Item = bool>) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut start = None;
    let mut n = 0;
    for (i, f) in flags.enumerate() {
        match (f, start) {
            (true, None) => start = Some(i),
            (false, Some(s)) => {
                out.push((s, i));
                start = None;
            }
            _ => {}
        }
        n = i + 1;
    }
    if let Some(s) = start {
        out.push((s, n));
    }
    out
}

/// Black runs in seconds. Frame `n` shows the picture as of `n / FPS`, so a
/// change seen at frame `n` happened in the 0.2 s before it: half a frame
/// back is the estimate.
pub fn black_runs(luma_mean: &[u8], luma_std: &[u8]) -> Vec<(f64, f64)> {
    let black = luma_mean
        .iter()
        .zip(luma_std)
        .map(|(&m, &s)| m <= BLACK_MEAN && s <= BLACK_STD);
    runs(black)
        .into_iter()
        .map(|(a, b)| {
            (
                (a as f64 - 0.5).max(0.0) / FPS as f64,
                (b as f64 - 0.5) / FPS as f64,
            )
        })
        .collect()
}

/// The level below which a block is silence: 28 dB under the recording's
/// median level, kept within -60..=-45 dBFS.
pub fn silence_threshold(level_db: &[i8]) -> i8 {
    let mut hist = [0usize; 101];
    for &d in level_db {
        hist[(-(d as i32)).clamp(0, 100) as usize] += 1;
    }
    let mut seen = 0;
    let mut median = -100;
    for (i, n) in hist.iter().enumerate() {
        seen += n;
        if seen * 2 >= level_db.len() {
            median = -(i as i32);
            break;
        }
    }
    (median - 28).clamp(-60, -45) as i8
}

/// Silences of at least 0.1 s, in seconds.
pub fn silence_runs(level_db: &[i8]) -> Vec<(f64, f64)> {
    let threshold = silence_threshold(level_db);
    runs(level_db.iter().map(|&d| d <= threshold))
        .into_iter()
        .filter(|(a, b)| b - a >= 5)
        .map(|(a, b)| (a as f64 * BLOCK_SECS, b as f64 * BLOCK_SECS))
        .collect()
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HardCut {
    pub secs: f64,
    pub strength: u8,
}

/// Hard cuts: a frame that differs from the one before far more than the
/// frames around it differ from theirs.
pub fn hard_cuts(diff: &[u8]) -> Vec<HardCut> {
    let at = |i: i64| -> f64 {
        if i < 0 || i as usize >= diff.len() {
            0.0
        } else {
            diff[i as usize] as f64
        }
    };
    (1..diff.len() as i64)
        .filter(|&n| {
            let d = at(n);
            let around = (at(n - 3) + at(n - 2) + at(n + 2) + at(n + 3)) / 4.0;
            d >= 14.0 && d >= at(n - 1) && d > at(n + 1) && d >= 3.0 * (around + 1.0)
        })
        .map(|n| HardCut {
            secs: (n as f64 - 0.5) / FPS as f64,
            strength: diff[n as usize],
        })
        .collect()
}

/// Fuse black runs, silences and hard cuts into the strong cut points.
pub fn cut_points(black: &[(f64, f64)], silence: &[(f64, f64)], cuts: &[HardCut]) -> Vec<CutPoint> {
    /// Black and silence this close count as meeting.
    const NEAR: f64 = 0.25;
    let mut out: Vec<CutPoint> = Vec::new();
    let mut used = vec![false; silence.len()];
    for &(b0, b1) in black {
        // The silence that overlaps this black run the most.
        let best = silence
            .iter()
            .enumerate()
            .filter(|(_, s)| s.0 <= b1 + NEAR && s.1 >= b0 - NEAR)
            .max_by(|a, b| {
                let overlap = |s: &(f64, f64)| s.1.min(b1) - s.0.max(b0);
                overlap(a.1).total_cmp(&overlap(b.1))
            });
        let Some((i, &(s0, s1))) = best else {
            continue;
        };
        used[i] = true;
        let (lo, hi) = (s0.max(b0), s1.min(b1));
        // They overlap: the middle of the overlap. They only touch: the
        // middle of the black.
        let secs = if hi > lo {
            (lo + hi) / 2.0
        } else {
            (b0 + b1) / 2.0
        };
        // Anywhere in the black is neither programme nor advertising.
        out.push(CutPoint::at(secs, CutKind::BlackSilence));
    }
    for (i, &(s0, s1)) in silence.iter().enumerate() {
        if used[i] {
            continue;
        }
        // The strongest hard cut inside the silence (0.15 s of slack for the
        // frame clock).
        let cut = cuts
            .iter()
            .filter(|c| c.secs >= s0 - 0.15 && c.secs <= s1 + 0.15)
            .max_by_key(|c| c.strength);
        if let Some(c) = cut {
            // The cut is within half a frame of its estimate, and inside
            // the silence.
            let secs = c.secs.clamp(s0, s1);
            out.push(CutPoint {
                secs,
                lo: (c.secs - HALF_FRAME).max(s0).min(secs),
                hi: (c.secs + HALF_FRAME).min(s1).max(secs),
                kind: CutKind::SilenceCut,
            });
        }
    }
    out.sort_by(|a, b| a.secs.total_cmp(&b.secs));
    // Two cut points within a second are one transition: keep the stronger.
    let mut merged: Vec<CutPoint> = Vec::new();
    for c in out {
        match merged.last_mut() {
            Some(last) if c.secs - last.secs < 1.0 => {
                if c.kind > last.kind {
                    *last = c;
                }
            }
            _ => merged.push(c),
        }
    }
    merged
}

/// Everything `assemble` reads, in seconds and per-second series.
#[derive(Clone, Debug, Default)]
pub struct Timeline {
    pub duration: f64,
    /// Strong cut points, in order.
    pub cuts: Vec<CutPoint>,
    pub hard_cuts: Vec<HardCut>,
    /// Smoothed logo presence per second; None when no logo was learned.
    pub logo: Option<Vec<f32>>,
    /// Per fingerprint word: heard again in this recording, and heard in an
    /// accepted break of another recording.
    pub self_repeat: Vec<bool>,
    pub lib_repeat: Vec<bool>,
    /// Mean level per second, dBFS.
    pub second_db: Vec<f32>,
    /// Black bar size per second (rows at the top, columns at the left).
    pub bars: Vec<Option<(u8, u8)>>,
}

impl Timeline {
    /// Build the timeline; `library` and the recording's id are for the
    /// repeat evidence. Also returns the indexes of the library prints heard.
    pub fn from_features(
        f: &Features,
        library: &audiofp::Library,
        recording_id: &str,
    ) -> (Timeline, Vec<usize>) {
        let hard = hard_cuts(&f.diff);
        let cuts = cut_points(
            &black_runs(&f.luma_mean, &f.luma_std),
            &silence_runs(&f.level_db),
            &hard,
        );
        let per_sec = (1.0 / BLOCK_SECS).round() as usize;
        let second_db = f
            .level_db
            .chunks(per_sec)
            .map(|c| {
                let power: f64 = c.iter().map(|&d| 10f64.powf(d as f64 / 10.0)).sum();
                (10.0 * (power / c.len() as f64).log10()) as f32
            })
            .collect();
        let mut t = Timeline {
            duration: f.duration_secs(),
            cuts,
            hard_cuts: hard,
            logo: logo::learn(&f.edges, &f.edge_info).map(|l| logo::smoothed(&l.presence)),
            second_db,
            bars: f.bars.clone(),
            ..Timeline::default()
        };
        // A spot starts at a segment boundary: repeats are looked for there.
        let anchors: Vec<f64> = boundaries(&t).iter().map(|c| c.secs).collect();
        t.self_repeat = audiofp::self_repeats(&f.words, &f.word_ok, &anchors);
        let (lib_repeat, heard) = library.matches(&f.words, &f.word_ok, &anchors, recording_id);
        t.lib_repeat = lib_repeat;
        (t, heard)
    }
}

/// Logo presence below this is off, above ON is on.
const LOGO_OFF: f32 = 0.3;
const LOGO_ON: f32 = 0.6;
/// A logo absence shorter than this is not looked at.
const MIN_LOGO_GAP_SECS: usize = 20;

/// The stretches (in whole seconds, half-open) the logo is off for, with
/// hysteresis between LOGO_OFF and LOGO_ON.
fn logo_gaps(presence: &[f32]) -> Vec<(usize, usize)> {
    let mut on = presence
        .first()
        .is_none_or(|&v| v >= (LOGO_OFF + LOGO_ON) / 2.0);
    let state = presence.iter().map(|&v| {
        if v < LOGO_OFF {
            on = false;
        } else if v > LOGO_ON {
            on = true;
        }
        !on
    });
    runs(state)
        .into_iter()
        .filter(|(a, b)| b - a >= MIN_LOGO_GAP_SECS)
        .collect()
}

/// Segment boundaries: the file's ends, the strong cut points, and where the
/// logo goes and comes back. A logo transition takes a strong cut point
/// within 2.5 s as its place; failing that the strongest hard cut within
/// 1.2 s; failing that it stays where the logo changed, unplaced.
pub fn boundaries(t: &Timeline) -> Vec<CutPoint> {
    let mut out = vec![CutPoint::at(0.0, CutKind::Edge)];
    out.extend(
        t.cuts
            .iter()
            .filter(|c| c.secs > 0.5 && c.secs < t.duration - 0.5),
    );
    for (a, b) in t.logo.as_deref().map(logo_gaps).unwrap_or_default() {
        for s in [a, b] {
            let s = s as f64;
            if s < 1.0 || s > t.duration - 1.0 {
                continue;
            }
            if t.cuts.iter().any(|c| (c.secs - s).abs() <= 2.5) {
                continue;
            }
            let cut = t
                .hard_cuts
                .iter()
                .filter(|c| (c.secs - s).abs() <= 1.2)
                .max_by_key(|c| c.strength);
            out.push(match cut {
                Some(c) => CutPoint {
                    secs: c.secs,
                    lo: c.secs - HALF_FRAME,
                    hi: c.secs + HALF_FRAME,
                    kind: CutKind::LogoCut,
                },
                None => CutPoint::at(s, CutKind::LogoOnly),
            });
        }
    }
    out.push(CutPoint::at(t.duration, CutKind::Edge));
    out.sort_by(|a, b| a.secs.total_cmp(&b.secs));
    out.dedup_by(|b, a| b.secs - a.secs < 0.5 && b.kind != CutKind::Edge);
    out
}

/// The spot length `secs` is within `tolerance` of, if any.
pub fn spot_length(secs: f64, tolerance: f64) -> Option<f64> {
    SPOT_SECS
        .iter()
        .copied()
        .find(|n| (secs - n).abs() <= tolerance)
}

#[derive(Clone, Debug)]
struct Segment {
    start: f64,
    end: f64,
    /// Where a break that starts / ends with this segment is marked from / to.
    mark_from: f64,
    mark_to: f64,
    left: CutKind,
    right: CutKind,
    spot: bool,
    /// Share of the segment's seconds with the logo off / on.
    logo_off: Option<f64>,
    logo_on: Option<f64>,
}

impl Segment {
    fn secs(&self) -> f64 {
        self.end - self.start
    }
}

/// Share of the whole seconds inside `a..b` that `pick` selects.
fn share_of<T>(series: &[T], a: f64, b: f64, pick: impl Fn(&T) -> bool) -> Option<f64> {
    let lo = (a.ceil() as usize).min(series.len());
    let hi = (b.floor() as usize).clamp(lo, series.len());
    (hi > lo).then(|| series[lo..hi].iter().filter(|v| pick(v)).count() as f64 / (hi - lo) as f64)
}

fn segments(t: &Timeline, bounds: &[CutPoint], p: &Params) -> Vec<Segment> {
    bounds
        .windows(2)
        .map(|w| {
            let (start, end) = (w[0].secs, w[1].secs);
            let (left, right) = (w[0].kind, w[1].kind);
            // A spot runs between two placed cuts, at least one of them a
            // strong cut point.
            let placed = |k: CutKind| k >= CutKind::LogoCut;
            let spot = placed(left)
                && placed(right)
                && (left.strong() || right.strong())
                && spot_length(end - start, p.spot_tolerance_secs).is_some();
            let logo = t.logo.as_deref();
            Segment {
                start,
                end,
                mark_from: w[0].hi,
                mark_to: w[1].lo,
                left,
                right,
                spot,
                logo_off: logo.and_then(|l| share_of(l, start, end, |&v| v < LOGO_OFF)),
                logo_on: logo.and_then(|l| share_of(l, start, end, |&v| v > LOGO_ON)),
            }
        })
        .collect()
}

/// What one candidate break was scored on (stored for tuning).
#[derive(Clone, Debug, Serialize)]
pub struct Evidence {
    pub spots: usize,
    pub spot_share: f64,
    pub logo_off: Option<f64>,
    pub logo_on: Option<f64>,
    pub library_repeat: f64,
    pub self_repeat: f64,
    pub cuts_per_min: f64,
    pub programme_cuts_per_min: f64,
    pub louder_db: f64,
    pub aspect_differs: f64,
    pub start_kind: CutKind,
    pub end_kind: CutKind,
    pub score: f64,
    /// Why a candidate above no threshold could still not be written.
    pub refused: Option<&'static str>,
}

#[derive(Clone, Debug, Serialize)]
pub struct Break {
    pub start_secs: f64,
    pub end_secs: f64,
    pub confidence: f64,
    pub evidence: Evidence,
    /// The cut points inside the break (spot boundaries), for the library.
    #[serde(skip)]
    pub inner: Vec<f64>,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct Detection {
    /// Breaks at or above the confidence threshold, in order.
    pub breaks: Vec<Break>,
    /// Candidates that stayed below it.
    pub rejected: Vec<Break>,
    /// Why nothing was marked, when nothing was.
    pub quiet_reason: Option<&'static str>,
    pub cut_points: usize,
    pub has_logo: bool,
}

fn median(mut v: Vec<f64>) -> Option<f64> {
    v.sort_by(f64::total_cmp);
    (!v.is_empty()).then(|| v[v.len() / 2])
}

fn mean_db(second_db: &[f32], a: f64, b: f64) -> Option<f64> {
    let lo = (a.ceil() as usize).min(second_db.len());
    let hi = (b.floor() as usize).clamp(lo, second_db.len());
    let power: f64 = second_db[lo..hi]
        .iter()
        .map(|&d| 10f64.powf(d as f64 / 10.0))
        .sum();
    (hi > lo && power > 0.0).then(|| 10.0 * (power / (hi - lo) as f64).log10())
}

fn cuts_per_min(t: &Timeline, a: f64, b: f64) -> f64 {
    let n = t
        .hard_cuts
        .iter()
        .filter(|c| c.secs > a && c.secs < b)
        .count();
    n as f64 * 60.0 / (b - a).max(1.0)
}

/// Find the ad breaks.
pub fn assemble(t: &Timeline, p: &Params) -> Detection {
    let bounds = boundaries(t);
    let segs = segments(t, &bounds, p);
    let logo_seen = |s: &Segment| s.logo_on.is_some_and(|v| v >= 0.5);

    // A segment that looks like advertising by itself.
    let core: Vec<bool> = segs
        .iter()
        .map(|s| {
            let spot = s.spot && !logo_seen(s);
            // Not a spot length, but the logo is gone and it is no longer
            // than a spot: an odd-length promo, two spots with no cut point
            // between them.
            let no_logo = s.logo_off.is_some_and(|v| v >= 0.85) && s.secs() <= MAX_SPOT_SECS;
            spot || no_logo
        })
        .collect();
    // One odd-length piece (a promo, a bumper) between two such segments.
    let ad: Vec<bool> = (0..segs.len())
        .map(|i| {
            core[i]
                || (i > 0
                    && i + 1 < segs.len()
                    && core[i - 1]
                    && core[i + 1]
                    && segs[i].secs() <= 65.0
                    && !logo_seen(&segs[i]))
        })
        .collect();

    // Programme, for the cut rate and loudness a break is compared with.
    let programme: Vec<&Segment> = segs
        .iter()
        .zip(&ad)
        .filter(|(s, is_ad)| !**is_ad && s.secs() > MAX_SPOT_SECS)
        .map(|(s, _)| s)
        .collect();
    let programme_cuts = median(
        programme
            .iter()
            .map(|s| cuts_per_min(t, s.start, s.end))
            .collect(),
    )
    .unwrap_or_else(|| cuts_per_min(t, 0.0, t.duration));
    let programme_db = median(
        programme
            .iter()
            .filter_map(|s| mean_db(&t.second_db, s.start, s.end))
            .collect(),
    )
    .or_else(|| mean_db(&t.second_db, 0.0, t.duration));
    // The bars the recording has most of the time.
    let usual_bars = {
        let mut seen: Vec<(u8, u8)> = t.bars.iter().flatten().copied().collect();
        seen.sort_unstable();
        seen.get(seen.len() / 2).copied()
    };

    let mut out = Detection {
        cut_points: t.cuts.len(),
        has_logo: t.logo.is_some(),
        ..Detection::default()
    };
    for (first, end) in runs(ad.iter().copied()) {
        let (mut a, mut b) = (first, end - 1);
        // A break starts and ends with a spot. A piece at either end that
        // only the missing logo speaks for is left out: the logo often comes
        // back some seconds into the programme, and a show may resume with
        // its titles before the logo does.
        while a < b && !segs[a].spot {
            a += 1;
        }
        while b > a && !segs[b].spot {
            b -= 1;
        }
        if !segs[a].spot {
            // No spot at all: kept whole, for the record of what was refused.
            (a, b) = (first, end - 1);
        }
        let run = &segs[a..=b];
        let (start, stop) = (run[0].start, run[run.len() - 1].end);
        let secs = stop - start;
        if secs < 20.0 {
            continue;
        }
        let weighted = |f: &dyn Fn(&Segment) -> Option<f64>| -> Option<f64> {
            let mut total = 0.0;
            for s in run {
                total += f(s)? * s.secs();
            }
            Some(total / secs)
        };
        let spots = run.iter().filter(|s| s.spot).count();
        let spot_share = run
            .iter()
            .filter(|s| s.spot)
            .map(Segment::secs)
            .sum::<f64>()
            / secs;
        let logo_off = weighted(&|s| s.logo_off);
        let logo_on = weighted(&|s| s.logo_on);
        let library_repeat = audiofp::share(&t.lib_repeat, start, stop);
        let self_repeat = audiofp::share(&t.self_repeat, start, stop);
        let rate = cuts_per_min(t, start, stop);
        let louder_db = match (mean_db(&t.second_db, start, stop), programme_db) {
            (Some(x), Some(y)) => x - y,
            _ => 0.0,
        };
        let aspect_differs = usual_bars
            .and_then(|(top, left)| {
                share_of(&t.bars, start, stop, |b| {
                    b.is_some_and(|(t, l)| t.abs_diff(top) > 4 || l.abs_diff(left) > 4)
                })
            })
            .unwrap_or(0.0);
        let (start_kind, end_kind) = (run[0].left, run[run.len() - 1].right);

        let mut score = 1.2 * spot_share;
        score += 0.3 * spots.saturating_sub(1).min(3) as f64;
        if spots == 1 {
            score -= 0.6;
        }
        if let (Some(off), Some(on)) = (logo_off, logo_on) {
            score += 1.6 * off - 2.0 * on;
        }
        score += (1.4 * library_repeat + 0.8 * self_repeat).min(1.6);
        if rate >= 10.0 && rate >= 1.5 * programme_cuts {
            score += 0.4;
        }
        if louder_db >= 3.0 {
            score += 0.3;
        }
        if aspect_differs >= 0.6 {
            score += 0.3;
        }
        let black = |k: CutKind| k == CutKind::BlackSilence;
        let outer = |k: CutKind| black(k) || k == CutKind::Edge;
        if outer(start_kind) && outer(end_kind) && (black(start_kind) || black(end_kind)) {
            score += 0.3;
        }
        for k in [start_kind, end_kind] {
            if k == CutKind::LogoOnly {
                score -= 1.0;
            }
        }
        if secs < 45.0 {
            score -= 0.8;
        }
        if secs > 420.0 {
            score -= 1.5;
        }
        let confidence = 1.0 / (1.0 + (-2.0 * (score - 1.4)).exp());

        // Gates no score can buy its way past.
        let structure = |n: usize| spots >= n && spot_share >= 0.8;
        let refused = if secs > 900.0 {
            Some("longer than any break")
        } else if spots < 2 {
            // The logo is gone and little else: a film's titles, a replay
            // package, a studio piece. A break is spots, in the plural.
            Some("fewer than two spots")
        } else if logo_off.is_some_and(|v| v >= 0.5) && spot_share >= 0.6 {
            // The logo is gone and most of the stretch is spots: the score
            // decides.
            None
        } else if library_repeat >= 0.5 && structure(2) {
            // Known ad audio, and at least two spots of structure.
            None
        } else if !structure(3) {
            // Spot lengths alone: three in a row, or it may be chance.
            Some("spot structure alone needs three spots")
        } else {
            None
        };
        let found = Break {
            start_secs: run[0].mark_from,
            end_secs: run[run.len() - 1].mark_to,
            confidence,
            evidence: Evidence {
                spots,
                spot_share,
                logo_off,
                logo_on,
                library_repeat,
                self_repeat,
                cuts_per_min: rate,
                programme_cuts_per_min: programme_cuts,
                louder_db,
                aspect_differs,
                start_kind,
                end_kind,
                score,
                refused,
            },
            inner: run[1..].iter().map(|s| s.start).collect(),
        };
        if refused.is_none() && confidence >= p.min_confidence {
            out.breaks.push(found);
        } else {
            out.rejected.push(found);
        }
    }
    if out.breaks.is_empty() {
        out.quiet_reason = Some(if !out.rejected.is_empty() {
            "candidates below the confidence threshold"
        } else if t.cuts.is_empty() && t.logo.is_none() {
            "no cut points and no logo"
        } else {
            "no ad break structure"
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bs(secs: f64) -> CutPoint {
        CutPoint::at(secs, CutKind::BlackSilence)
    }

    fn sc(secs: f64) -> CutPoint {
        CutPoint::at(secs, CutKind::SilenceCut)
    }

    /// A timeline of `secs` with these strong cut points and nothing else.
    fn timeline(secs: f64, cuts: Vec<CutPoint>) -> Timeline {
        Timeline {
            duration: secs,
            cuts,
            second_db: vec![-20.0; secs as usize],
            bars: vec![Some((0, 0)); secs as usize],
            ..Timeline::default()
        }
    }

    /// Logo presence per second: on, except inside `off` ranges.
    fn logo(secs: usize, off: &[(usize, usize)]) -> Option<Vec<f32>> {
        Some(
            (0..secs)
                .map(|s| {
                    if off.iter().any(|&(a, b)| s >= a && s < b) {
                        0.05
                    } else {
                        0.95
                    }
                })
                .collect(),
        )
    }

    fn found(t: &Timeline) -> Vec<(f64, f64)> {
        assemble(t, &Params::default())
            .breaks
            .iter()
            .map(|b| (b.start_secs, b.end_secs))
            .collect()
    }

    // ---- cut points -----------------------------------------------------------------

    #[test]
    fn runs_are_half_open_and_reach_the_end() {
        let flags = [false, true, true, false, true];
        assert_eq!(runs(flags.into_iter()), vec![(1, 3), (4, 5)]);
        assert!(runs(std::iter::empty()).is_empty());
    }

    #[test]
    fn black_frames_become_runs_half_a_frame_early() {
        let mut mean = vec![120u8; 50];
        let mut std = vec![40u8; 50];
        mean[20..23].fill(17);
        std[20..23].fill(1);
        // Dark but textured is a night scene, not black.
        mean[30] = 20;
        assert_eq!(black_runs(&mean, &std), vec![(3.9, 4.5)]);
    }

    #[test]
    fn silence_is_relative_to_the_recording_and_needs_a_tenth_of_a_second() {
        let mut db = vec![-22i8; 500];
        db[100..110].fill(-80);
        db[200..203].fill(-80);
        // Quiet speech is not silence.
        db[300..330].fill(-40);
        assert_eq!(silence_threshold(&db), -50);
        let got = silence_runs(&db);
        assert_eq!(got.len(), 1);
        assert!((got[0].0 - 100.0 * BLOCK_SECS).abs() < 1e-9);
        assert!((got[0].1 - 110.0 * BLOCK_SECS).abs() < 1e-9);
        // A whisper-quiet recording still needs real silence; a loud one does
        // not call its quiet passages silence.
        assert_eq!(silence_threshold(&[-50; 10]), -60);
        assert_eq!(silence_threshold(&[-5; 10]), -45);
    }

    #[test]
    fn a_hard_cut_is_a_lone_spike_not_fast_motion() {
        let mut diff = vec![2u8; 60];
        diff[20] = 45;
        // Fast motion: every frame differs a lot.
        diff[40..50].fill(30);
        let cuts = hard_cuts(&diff);
        assert_eq!(
            cuts,
            vec![HardCut {
                secs: 3.9,
                strength: 45
            }]
        );
    }

    #[test]
    fn black_in_silence_is_a_cut_point_at_the_middle_of_their_overlap() {
        let got = cut_points(&[(10.0, 10.6)], &[(9.9, 10.4)], &[]);
        assert_eq!(got, vec![bs(10.2)]);
        // Black with sound over it (a dark scene) is not one.
        assert!(cut_points(&[(10.0, 10.6)], &[(30.0, 30.5)], &[]).is_empty());
        // Touching within a quarter second: the middle of the black.
        assert_eq!(
            cut_points(&[(10.0, 10.4)], &[(10.5, 10.9)], &[]),
            vec![bs(10.2)]
        );
    }

    #[test]
    fn a_silence_with_a_hard_cut_in_it_is_a_cut_point_at_the_cut() {
        let cut = |secs, strength| HardCut { secs, strength };
        let cuts = [cut(20.3, 50), cut(20.5, 20), cut(44.0, 60)];
        let got = cut_points(&[], &[(20.2, 20.6), (30.0, 30.4)], &cuts);
        // The strongest cut inside the first silence; the second silence has
        // no cut (a pause in speech) and the cut at 44 s has no silence. The
        // cut is within half a frame of 20.3 s, and not before the silence.
        assert_eq!(got.len(), 1);
        assert_eq!((got[0].secs, got[0].kind), (20.3, CutKind::SilenceCut));
        assert!((got[0].lo - 20.2).abs() < 1e-9 && (got[0].hi - 20.4).abs() < 1e-9);
        // A silence shorter than the frame pins it down further.
        let tight = cut_points(&[], &[(20.25, 20.33)], &cuts[..1]);
        assert_eq!(
            (tight[0].lo, tight[0].secs, tight[0].hi),
            (20.25, 20.3, 20.33)
        );
    }

    #[test]
    fn two_cut_points_within_a_second_are_one_and_black_wins() {
        let cut = HardCut {
            secs: 10.9,
            strength: 50,
        };
        let got = cut_points(&[(10.0, 10.4)], &[(10.0, 10.4), (10.8, 11.0)], &[cut]);
        assert_eq!(got, vec![bs(10.2)]);
    }

    // ---- spot lengths and break assembly --------------------------------------------

    #[test]
    fn spot_lengths_are_the_broadcast_ones_within_tolerance() {
        assert_eq!(spot_length(29.7, 0.4), Some(30.0));
        assert_eq!(spot_length(15.35, 0.4), Some(15.0));
        assert_eq!(spot_length(120.2, 0.4), Some(120.0));
        for odd in [7.0, 12.6, 22.0, 30.6, 64.0, 100.0, 180.0] {
            assert_eq!(spot_length(odd, 0.4), None, "{odd}");
        }
    }

    /// Cut points every spot length from `start`.
    fn spots(start: f64, lengths: &[f64], make: fn(f64) -> CutPoint) -> Vec<CutPoint> {
        let mut at = start;
        let mut out = vec![make(at)];
        for l in lengths {
            at += l;
            out.push(make(at));
        }
        out
    }

    #[test]
    fn a_break_of_spots_between_black_cut_points_with_the_logo_gone_is_marked_at_its_cut_points() {
        let mut t = timeline(900.0, spots(300.2, &[30.0, 15.1, 14.9, 30.0, 30.0], bs));
        t.logo = logo(900, &[(300, 420)]);
        let d = assemble(&t, &Params::default());
        assert_eq!(d.breaks.len(), 1);
        let b = &d.breaks[0];
        assert!((b.start_secs - 300.2).abs() < 1e-9 && (b.end_secs - 420.2).abs() < 1e-9);
        assert!(b.confidence > 0.95, "{}", b.confidence);
        assert_eq!(b.evidence.spots, 5);
        assert_eq!(b.inner.len(), 4);
        assert_eq!(d.quiet_reason, None);
    }

    #[test]
    fn spot_structure_alone_marks_only_three_or_more_spots_in_a_row() {
        // No logo learned. Four spots: marked.
        let four = timeline(900.0, spots(300.0, &[30.0, 30.0, 15.0, 15.0], bs));
        assert_eq!(found(&four), vec![(300.0, 390.0)]);
        // Two segments that happen to be spot lengths: chance.
        let two = timeline(900.0, spots(300.0, &[30.0, 30.0], bs));
        let d = assemble(&two, &Params::default());
        assert!(d.breaks.is_empty());
        assert_eq!(d.rejected.len(), 1);
        assert_eq!(
            d.rejected[0].evidence.refused,
            Some("spot structure alone needs three spots")
        );
        assert_eq!(
            d.quiet_reason,
            Some("candidates below the confidence threshold")
        );
    }

    #[test]
    fn a_programme_with_black_scene_transitions_but_no_ad_structure_is_left_alone() {
        // A drama that fades to black between scenes: irregular lengths.
        let mut at = 0.0;
        let mut cuts = Vec::new();
        for l in [
            212.0, 97.3, 143.8, 61.7, 33.4, 188.2, 71.9, 12.3, 254.0, 81.1, 47.6, 166.4, 23.8,
            131.0, 58.3, 102.9,
        ] {
            at += l;
            cuts.push(bs(at));
        }
        let t = timeline(at + 120.0, cuts);
        let d = assemble(&t, &Params::default());
        assert!(d.breaks.is_empty() && d.rejected.is_empty());
        assert_eq!(d.quiet_reason, Some("no ad break structure"));
    }

    #[test]
    fn scene_lengths_that_happen_to_be_spot_lengths_stay_unmarked_while_the_logo_is_up() {
        // Four scenes of 30, 30, 15 and 15 s between fades to black, with the
        // channel logo on screen throughout: programme.
        let mut t = timeline(900.0, spots(300.0, &[30.0, 30.0, 15.0, 15.0], bs));
        t.logo = logo(900, &[]);
        let d = assemble(&t, &Params::default());
        assert!(d.breaks.is_empty() && d.rejected.is_empty());
    }

    #[test]
    fn a_break_with_no_black_frames_is_found_from_the_logo_and_silent_cuts() {
        let mut t = timeline(900.0, spots(240.1, &[15.0, 30.0, 30.0, 15.0], sc));
        t.logo = logo(900, &[(240, 330)]);
        let d = assemble(&t, &Params::default());
        assert_eq!(d.breaks.len(), 1);
        assert_eq!(
            (d.breaks[0].start_secs, d.breaks[0].end_secs),
            (240.1, 330.1)
        );
        assert_eq!(d.breaks[0].evidence.start_kind, CutKind::SilenceCut);
    }

    #[test]
    fn a_break_is_marked_from_the_latest_start_to_the_earliest_end_its_cuts_allow() {
        // Picture cuts are known to 0.2 s: the marker keeps inside that
        // doubt at both ends, while spot lengths use the best estimates.
        let cut = |secs: f64| CutPoint {
            secs,
            lo: secs - 0.1,
            hi: secs + 0.1,
            kind: CutKind::SilenceCut,
        };
        let cuts = [240.0, 255.0, 285.0, 315.0, 330.0].map(cut).to_vec();
        let mut t = timeline(900.0, cuts);
        t.logo = logo(900, &[(240, 330)]);
        let d = assemble(&t, &Params::default());
        assert_eq!(d.breaks.len(), 1);
        assert!((d.breaks[0].start_secs - 240.1).abs() < 1e-9);
        assert!((d.breaks[0].end_secs - 329.9).abs() < 1e-9);
        assert_eq!(d.breaks[0].inner, vec![255.0, 285.0, 315.0]);
    }

    #[test]
    fn a_missing_logo_alone_marks_nothing() {
        // The logo goes for two minutes mid-programme (a film's titles, a
        // sport replay package) with hard cuts at both ends but no silence,
        // no black, no spot structure.
        let mut t = timeline(900.0, vec![]);
        t.logo = logo(900, &[(300, 421)]);
        t.hard_cuts = vec![
            HardCut {
                secs: 299.9,
                strength: 60,
            },
            HardCut {
                secs: 421.3,
                strength: 60,
            },
        ];
        let d = assemble(&t, &Params::default());
        assert!(d.breaks.is_empty());
        assert_eq!(d.rejected.len(), 1);
        assert_eq!(d.rejected[0].evidence.start_kind, CutKind::LogoCut);
        assert_eq!(d.rejected[0].evidence.refused, Some("fewer than two spots"));
        // Not even between two fades to black exactly two minutes apart and
        // with fast cutting: one spot length is not a break.
        let mut faded = timeline(900.0, vec![bs(300.0), bs(420.0)]);
        faded.logo = logo(900, &[(300, 420)]);
        faded.hard_cuts = (0..60)
            .map(|i| HardCut {
                secs: 301.0 + 2.0 * i as f64,
                strength: 50,
            })
            .collect();
        assert!(assemble(&faded, &Params::default()).breaks.is_empty());
        // And with no cut to place the edges on it scores lower still.
        t.hard_cuts.clear();
        let unplaced = assemble(&t, &Params::default());
        assert!(unplaced.breaks.is_empty());
        assert!(unplaced.rejected[0].confidence < d.rejected[0].confidence);
        assert_eq!(unplaced.rejected[0].evidence.start_kind, CutKind::LogoOnly);
    }

    #[test]
    fn a_logo_transition_takes_the_nearby_cut_point_as_its_place() {
        // The logo goes at 300 s; the black cut point is at 301.4 s. One
        // boundary, at the cut point.
        let mut t = timeline(900.0, spots(301.4, &[30.0, 30.0, 30.0], bs));
        t.logo = logo(900, &[(300, 392)]);
        let b = boundaries(&t);
        assert_eq!(b.len(), 6);
        assert!(
            b.iter()
                .all(|c| c.kind != CutKind::LogoCut && c.kind != CutKind::LogoOnly)
        );
        assert_eq!(found(&t), vec![(301.4, 391.4)]);
    }

    #[test]
    fn the_seconds_before_the_logo_comes_back_are_not_part_of_the_break() {
        // The break ends at the black cut point at 390 s; the logo returns
        // eight seconds into the programme, on a hard cut.
        let mut t = timeline(900.0, spots(300.0, &[30.0, 30.0, 30.0], bs));
        t.logo = logo(900, &[(300, 398)]);
        t.hard_cuts = vec![HardCut {
            secs: 398.1,
            strength: 40,
        }];
        assert_eq!(found(&t), vec![(300.0, 390.0)]);
    }

    #[test]
    fn an_odd_length_promo_between_spots_is_bridged_but_not_at_the_edge() {
        // 30 s, a 23 s promo, 30 s, 15 s; then 40 s of programme to the next
        // fade. The promo is inside; the 40 s piece is not.
        let mut cuts = spots(300.0, &[30.0, 23.0, 30.0, 15.0], bs);
        cuts.push(bs(438.0));
        let mut t = timeline(900.0, cuts);
        t.logo = logo(900, &[(300, 398)]);
        assert_eq!(found(&t), vec![(300.0, 398.0)]);
    }

    #[test]
    fn repeats_alone_never_mark_and_library_repeats_lift_a_two_spot_break() {
        let words = |secs: f64| (secs / super::super::signal::HK_HOP_SECS) as usize;
        // Theme music heard in every episode, between two fades, 60 s long.
        let mut theme = timeline(900.0, spots(60.0, &[60.0], bs));
        theme.lib_repeat = vec![false; words(900.0)];
        theme.lib_repeat[words(60.0)..words(120.0)].fill(true);
        theme.self_repeat = theme.lib_repeat.clone();
        assert!(assemble(&theme, &Params::default()).breaks.is_empty());

        // Two spots is not enough alone; both known from accepted breaks of
        // other recordings, it is.
        let mut two = timeline(900.0, spots(300.0, &[30.0, 30.0], bs));
        assert!(found(&two).is_empty());
        two.lib_repeat = vec![false; words(900.0)];
        two.lib_repeat[words(300.0)..words(360.0)].fill(true);
        assert_eq!(found(&two), vec![(300.0, 360.0)]);
    }

    #[test]
    fn sport_with_silent_cuts_and_a_constant_score_bug_yields_nothing() {
        // Silence-and-cut points every few seconds to minutes, none of them
        // spot structure, logo up throughout.
        let mut at = 0.0;
        let mut cuts = Vec::new();
        let mut r = crate::ad_detect::logo::tests::rng(42);
        while at < 3500.0 {
            at += 4.0 + r() * 110.0;
            cuts.push(sc(at));
        }
        let mut t = timeline(3600.0, cuts.clone());
        t.logo = logo(3600, &[]);
        let d = assemble(&t, &Params::default());
        assert!(d.breaks.is_empty(), "{:?}", d.breaks);
        // And the same hour with no logo learned at all.
        let d = assemble(&timeline(3600.0, cuts), &Params::default());
        assert!(d.breaks.is_empty(), "{:?}", d.breaks);
    }

    #[test]
    fn programme_without_the_logo_next_to_a_break_is_not_swept_into_it() {
        // Titles for 37 s after the break, between two fades, before the
        // logo returns; and before the break a five-minute studio piece the
        // logo is also off for. Only the spots are marked. (Titles of
        // exactly a spot length would be taken for a spot: nothing here can
        // tell those apart.)
        let mut cuts = vec![bs(100.0)];
        cuts.extend(spots(400.0, &[30.0, 30.0, 15.0, 15.0], bs));
        cuts.push(bs(527.0));
        let mut t = timeline(900.0, cuts);
        t.logo = logo(900, &[(100, 527)]);
        assert_eq!(found(&t), vec![(400.0, 490.0)]);
        // A recording that starts inside a break: marked from the first cut
        // point, not from a guess at zero.
        let mut t = timeline(900.0, spots(12.3, &[30.0, 15.0, 30.0], bs));
        t.logo = logo(900, &[(0, 88)]);
        assert_eq!(found(&t), vec![(12.3, 87.3)]);
    }

    #[test]
    fn a_stretch_longer_than_any_break_is_refused() {
        let mut t = timeline(3600.0, vec![bs(600.0), bs(1600.0)]);
        t.logo = logo(3600, &[(600, 1600)]);
        let d = assemble(&t, &Params::default());
        assert!(d.breaks.is_empty());
    }

    #[test]
    fn nothing_to_go_on_says_so() {
        let d = assemble(&timeline(600.0, vec![]), &Params::default());
        assert_eq!(d.quiet_reason, Some("no cut points and no logo"));
        assert!(d.breaks.is_empty() && d.rejected.is_empty());
    }
}
