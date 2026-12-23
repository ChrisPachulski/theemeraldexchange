//! Finds the filters that make the bass even.
//!
//! Every input may reach every speaker below 150 Hz. The search runs directly on the README's
//! measure, over filters that are short at a low sample rate, so what it improves is what is
//! judged. Film bass is mostly the same in all channels, so the speakers are tuned to add up well
//! together; each input alone has to come out even too. Phase is left free.

use std::{f64::consts::PI, ops::Range};

use crate::{
    Layout,
    dsp::{Complex64, Transform, db, median, step},
    measure::{BASS_LEVEL_HZ, HIGH_HZ, LOW_HZ, Smoother, mean},
};

/// Sample rate the bass filters are designed at.
pub(crate) const RATE: usize = 1_200;
pub(crate) const TAPS: usize = 392;
/// Tap that carries the undelayed sound; the filters may ring a little before it.
pub(crate) const CENTRE: usize = 60;
/// The design works on 1 Hz bins in this range.
pub(crate) const FIRST_BIN: usize = 1;
pub(crate) const BINS: usize = 400;
/// Enough of a room to tell the level of its midrange.
pub(crate) const ROOM_BINS: usize = 2_100;

/// Above this only the input's own speaker plays, and [`HANDOVER_HZ`] ends the correction.
const SHARED_HZ: (f64, f64) = (115.0, 145.0);
const HANDOVER_HZ: (f64, f64) = (302.0, 350.0);
/// The measure cannot see a level, so a design could look better by playing less bass. It has to
/// keep the average below [`BASS_LEVEL_HZ`] where it was.
const BASS_LEVEL_SLACK_DB: f64 = 0.3;

/// Gain allowed in a speaker, a little inside +6 dB and 0 dB.
const MOST_GAIN: f64 = 1.94;
const MOST_GAIN_BELOW_EDGE: f64 = 0.98;
/// Power gain allowed above 300 Hz, a little inside -3 and +3 dB.
const MID_GAIN: (f64, f64) = (0.56, 1.8);

/// What a design weighs against evenness of the shared bass, in dB of unevenness.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Settings {
    /// Weight of each input playing alone.
    pub alone: f64,
    /// Cost of moving away from the untouched sound.
    pub hold: f64,
    /// Expected power error at unmeasured spots at 300 Hz, relative to a speaker's power.
    pub doubt: f64,
    /// Cost of ringing early.
    pub early: f64,
    /// How far bass that differs between the inputs may fall.
    pub differing_db: f64,
}

/// How hard the limits push, in rounds.
const FIRMNESS: [f64; 3] = [0.3, 10.0, 300.0];
const DB_PER_LOG: f64 = 10.0 / std::f64::consts::LN_10;

/// What reaches one spot: `[speaker][Hz]`, 0 to [`ROOM_BINS`] Hz.
pub(crate) type Room = Vec<Vec<Complex64>>;

/// Share of the designed filter in the final one; the rest is the untouched sound.
pub(crate) fn blend(hz: f64, own: bool) -> f64 {
    let (from, to) = if own { HANDOVER_HZ } else { SHARED_HZ };
    1.0 - step(hz, from, to)
}

/// Where a speaker's bass ends.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Edge {
    /// Lowest frequency within 10 dB of its middle level: what counts as playable.
    pub plays_hz: f64,
    /// No boost below this. A few spots close together sit on the same room modes, which can
    /// lift the bass well past the true roll-off, so this end is guessed high: the level must stay
    /// within 6 dB all the way down.
    pub boost_hz: f64,
}

/// Judged on the average of all spots, and never below the range that is measured.
pub(crate) fn low_edges(rooms: &[Room], lfe: Option<usize>) -> Vec<Edge> {
    let grid: Vec<f64> = (0..73)
        .map(|n| 15.0 * 2.0_f64.powf(f64::from(n) / 12.0))
        .collect();
    (0..rooms.first().map_or(0, Vec::len))
        .map(|speaker| {
            let power = mean_power(rooms, speaker);
            let half = 2.0_f64.powf(1.0 / 6.0);
            let levels: Vec<f64> = grid
                .iter()
                .map(|hz| db(mean(&power[(hz / half) as usize..=(hz * half) as usize])))
                .collect();
            let (middle, inside) = if lfe == Some(speaker) {
                (30.0..100.0, 50.0)
            } else {
                (60.0..1_000.0, 120.0)
            };
            let middle: Vec<f64> = grid
                .iter()
                .zip(&levels)
                .filter(|(hz, _)| middle.contains(*hz))
                .map(|(_, level)| *level)
                .collect();
            let middle = median(&middle);

            let plays = levels.iter().position(|level| *level >= middle - 10.0);
            let strong = |n: usize| levels[n] >= middle - 6.0;
            let start = grid.iter().position(|hz| *hz >= inside).unwrap_or(0);
            let boost = (start..grid.len()).find(|n| strong(*n)).map(|mut n| {
                while n > 0 && strong(n - 1) {
                    n -= 1;
                }
                n
            });
            Edge {
                plays_hz: plays.map_or(HIGH_HZ, |n| grid[n]).max(LOW_HZ),
                boost_hz: boost.map_or(HIGH_HZ, |n| grid[n]).max(LOW_HZ),
            }
        })
        .collect()
}

/// The grid points from the lowest edge up: what at least one speaker can play. Judged on more,
/// a design would tilt everything towards bass that is not there.
pub(crate) fn playable(edges: &[Edge], smoother: &Smoother) -> Range<usize> {
    let lowest = edges
        .iter()
        .map(|edge| edge.plays_hz)
        .fold(HIGH_HZ / 2.0, f64::min);
    let first = smoother.hz.iter().position(|hz| *hz >= lowest);
    first.unwrap_or(0)..smoother.hz.len()
}

/// Average over spots of one speaker's power, on every bin the rooms have.
fn mean_power(rooms: &[Room], speaker: usize) -> Vec<f64> {
    let mut power = vec![0.0; rooms.first().map_or(0, |room| room[speaker].len())];
    for room in rooms {
        for (sum, x) in power.iter_mut().zip(&room[speaker]) {
            *sum += x.norm_sqr() / rooms.len() as f64;
        }
    }
    power
}

pub(crate) struct Design<'a> {
    smoother: &'a Smoother,
    transform: Transform,
    settings: Settings,
    speakers: usize,
    spots: usize,
    /// `[Hz][spot * speakers + speaker]`, scaled to a mean power of about one.
    rooms: Vec<Vec<Complex64>>,
    /// `[Hz][speaker]`
    doubt: Vec<Vec<f64>>,
    /// `[Hz][speaker]`
    most_gain: Vec<Vec<f64>>,
    /// Grid points that count when all inputs play the same, and per input alone.
    together: Range<usize>,
    alone: Vec<Range<usize>>,
    bass: Range<usize>,
    /// Untouched bass level when all inputs play the same, and when they are unrelated.
    same_db: f64,
    unrelated_db: f64,
    firmness: f64,
}

impl<'a> Design<'a> {
    pub fn new(
        layout: Layout,
        rooms: &[Room],
        edges: &[Edge],
        settings: Settings,
        raise_db: f64,
        smoother: &'a Smoother,
    ) -> Self {
        let speakers = layout.channels();
        let powers: Vec<Vec<f64>> = (0..speakers).map(|s| mean_power(rooms, s)).collect();
        let scale = powers
            .iter()
            .map(|power| mean(&power[100..HIGH_HZ as usize]))
            .sum::<f64>()
            / speakers as f64;
        let below = |hz: f64| smoother.hz.iter().filter(|x| **x <= hz).count();
        let together = playable(edges, smoother);
        let alone = (0..speakers)
            .map(|input| {
                if Some(input) == layout.lfe() {
                    let end = below(110.0);
                    together.start.min(end / 2)..end
                } else {
                    together.clone()
                }
            })
            .collect();
        let per_bin = |value: &dyn Fn(usize, usize) -> f64| -> Vec<Vec<f64>> {
            (0..BINS)
                .map(|bin| (0..speakers).map(|speaker| value(bin, speaker)).collect())
                .collect()
        };
        let mut design = Design {
            smoother,
            transform: Transform::new(RATE),
            settings,
            speakers,
            spots: rooms.len(),
            rooms: (0..BINS)
                .map(|bin| {
                    rooms
                        .iter()
                        .flat_map(|room| room.iter().map(move |x| x[bin] / scale.sqrt()))
                        .collect()
                })
                .collect(),
            doubt: per_bin(&|bin, speaker| {
                settings.doubt * (bin as f64 / HIGH_HZ).min(1.0) * powers[speaker][bin] / scale
            }),
            most_gain: per_bin(&|bin, speaker| {
                if (bin as f64) < edges[speaker].boost_hz * 1.06 {
                    MOST_GAIN_BELOW_EDGE
                } else {
                    MOST_GAIN
                }
            }),
            together,
            alone,
            bass: 0..below(BASS_LEVEL_HZ),
            same_db: 0.0,
            unrelated_db: 0.0,
            firmness: FIRMNESS[0],
        };
        let level = |power: &dyn Fn(&[Complex64]) -> f64| -> f64 {
            let spots: Vec<f64> = (0..design.spots)
                .map(|spot| {
                    let power: Vec<f64> = (0..BINS)
                        .map(|bin| power(&design.rooms[bin][spot * speakers..][..speakers]))
                        .collect();
                    let smooth = smoother.smooth(&power);
                    mean(
                        &smooth[design.bass.clone()]
                            .iter()
                            .map(|x| db(*x))
                            .collect::<Vec<_>>(),
                    )
                })
                .collect();
            mean(&spots)
        };
        let same_db = level(&|room| room.iter().sum::<Complex64>().norm_sqr()) + raise_db;
        let unrelated_db = level(&|room| room.iter().map(|x| x.norm_sqr()).sum());
        design.same_db = same_db;
        design.unrelated_db = unrelated_db;
        design
    }

    /// `[input][output][tap]`, flattened, at [`RATE`].
    pub fn run(mut self, steps: usize) -> Vec<f64> {
        let speakers = self.speakers;
        let mut own = vec![0.0; speakers * speakers * TAPS];
        let mut shared = own.clone();
        for pair in 0..speakers * speakers {
            if pair % (speakers + 1) == 0 {
                own[pair * TAPS + CENTRE] = 1.0;
            }
            shared[pair * TAPS + CENTRE] = 1.0 / speakers as f64;
        }
        [own, shared]
            .into_iter()
            .map(|mut taps| {
                let mut cost = 0.0;
                for (round, firmness) in FIRMNESS.into_iter().enumerate() {
                    self.firmness = firmness;
                    let steps = if round == 0 { steps } else { steps / 2 };
                    cost = minimise(&mut taps, steps, |x, slope| self.cost(x, slope));
                }
                (cost, taps)
            })
            .min_by(|a, b| a.0.total_cmp(&b.0))
            .map(|(_, taps)| taps)
            .unwrap_or_default()
    }

    fn outputs(&self, input: usize, bin: usize) -> Range<usize> {
        if (bin as f64) < SHARED_HZ.1 {
            0..self.speakers
        } else {
            input..input + 1
        }
    }

    /// `[Hz][input * speakers + output]` including the part that stays untouched.
    fn gains(&self, taps: &[f64]) -> Vec<Vec<Complex64>> {
        let pairs = self.speakers * self.speakers;
        let mut gains = vec![vec![Complex64::default(); pairs]; BINS];
        for (pair, taps) in taps.chunks(TAPS).enumerate() {
            let own = pair % (self.speakers + 1) == 0;
            let spectrum = self.transform.spectrum(taps);
            for bin in FIRST_BIN..BINS {
                let share = blend(bin as f64, own);
                gains[bin][pair] = spectrum[bin] * share;
                if own {
                    gains[bin][pair] += untouched(bin) * (1.0 - share);
                }
            }
        }
        gains
    }

    fn cost(&self, taps: &[f64], gradient: &mut [f64]) -> f64 {
        let speakers = self.speakers;
        let gains = self.gains(taps);
        let mut slope = vec![vec![Complex64::default(); speakers * speakers]; BINS];
        let mut cost = 0.0;

        // What each input sounds like at each spot, `[Hz][spot * speakers + input]`, and per
        // speaker what all inputs together put into it.
        let mut heard = vec![Vec::new(); BINS];
        let mut into = vec![vec![Complex64::default(); speakers]; BINS];
        let mut spread = vec![0.0; BINS];
        for bin in FIRST_BIN..BINS {
            let mut at = vec![Complex64::default(); self.spots * speakers];
            for input in 0..speakers {
                let outputs = self.outputs(input, bin);
                let row = &gains[bin][input * speakers..][..speakers];
                for spot in 0..self.spots {
                    let room = &self.rooms[bin][spot * speakers..][..speakers];
                    at[spot * speakers + input] =
                        outputs.clone().map(|o| room[o] * row[o]).sum::<Complex64>();
                }
                for output in outputs {
                    into[bin][output] += row[output];
                }
            }
            spread[bin] = into[bin]
                .iter()
                .zip(&self.doubt[bin])
                .map(|(x, doubt)| doubt * x.norm_sqr())
                .sum();
            heard[bin] = at;
        }

        // Slopes over the power of all inputs together and of each alone, at each spot.
        let spots = self.spots as f64;
        let mut pull_same = vec![vec![0.0; BINS]; self.spots];
        let mut pull_alone = vec![vec![0.0; BINS]; self.spots * speakers];
        let mut same_db = 0.0;
        let mut unrelated_db = 0.0;
        let mut levels = Vec::with_capacity(self.spots);
        for spot in 0..self.spots {
            let at = |bin: usize| &heard[bin][spot * speakers..][..speakers];
            let mut same = vec![0.0; BINS];
            let mut unrelated = vec![0.0; BINS];
            for bin in FIRST_BIN..BINS {
                same[bin] = at(bin).iter().sum::<Complex64>().norm_sqr() + spread[bin];
                unrelated[bin] = at(bin).iter().map(|x| x.norm_sqr()).sum();
            }
            cost += self.unevenness(&same, &self.together, 1.0 / spots, &mut pull_same[spot]);
            for input in 0..speakers {
                let power: Vec<f64> = (0..BINS)
                    .map(|bin| {
                        if bin < FIRST_BIN {
                            0.0
                        } else {
                            at(bin)[input].norm_sqr()
                        }
                    })
                    .collect();
                let share = self.settings.alone / (self.spots * speakers) as f64;
                let pull = &mut pull_alone[spot * speakers + input];
                cost += self.unevenness(&power, &self.alone[input], share, pull);
            }
            let same = self.level(&same);
            let unrelated = self.level(&unrelated);
            same_db += same.0 / spots;
            unrelated_db += unrelated.0 / spots;
            levels.push((same.1, unrelated.1));
        }
        let moved = same_db - self.same_db;
        let over = moved - moved.clamp(-BASS_LEVEL_SLACK_DB, BASS_LEVEL_SLACK_DB);
        let lost = (unrelated_db - self.unrelated_db + self.settings.differing_db).min(0.0);
        let weight = 3.0 * self.firmness;
        cost += weight * (over * over + lost * lost);
        for (spot, (same, unrelated)) in levels.iter().enumerate() {
            for bin in FIRST_BIN..BINS {
                pull_same[spot][bin] += 2.0 * weight * over * same[bin] / spots;
                for input in 0..speakers {
                    pull_alone[spot * speakers + input][bin] +=
                        2.0 * weight * lost * unrelated[bin] / spots;
                }
            }
        }

        let bins = (BINS - FIRST_BIN) as f64;
        for bin in FIRST_BIN..BINS {
            let row = &gains[bin];
            for spot in 0..self.spots {
                let at = &heard[bin][spot * speakers..][..speakers];
                let room = &self.rooms[bin][spot * speakers..][..speakers];
                let same = at.iter().sum::<Complex64>() * pull_same[spot][bin];
                for input in 0..speakers {
                    let pull = same + at[input] * pull_alone[spot * speakers + input][bin];
                    for output in self.outputs(input, bin) {
                        slope[bin][input * speakers + output] += pull * room[output].conj();
                    }
                }
            }
            let pulls: f64 = pull_same.iter().map(|pull| pull[bin]).sum();
            for input in 0..speakers {
                for output in self.outputs(input, bin) {
                    let pair = input * speakers + output;
                    slope[bin][pair] += into[bin][output] * (pulls * self.doubt[bin][output]);
                    if input == output && bin as f64 > HIGH_HZ {
                        let gain = row[pair].norm_sqr();
                        let over = (gain - MID_GAIN.1).max(0.0) - (MID_GAIN.0 - gain).max(0.0);
                        cost += self.firmness * over * over;
                        slope[bin][pair] += row[pair] * (2.0 * self.firmness * over);
                    }
                }
            }
            for output in 0..speakers {
                // How far the speaker is from its untouched self when all inputs play the same.
                let change = into[bin][output] - untouched(bin);
                cost += self.settings.hold / bins * change.norm_sqr();
                // Worst case over inputs that may play in any relation.
                let sizes: Vec<f64> = (0..speakers)
                    .map(|input| row[input * speakers + output].norm())
                    .collect();
                let over = (sizes.iter().sum::<f64>() - self.most_gain[bin][output]).max(0.0);
                cost += self.firmness * over * over;
                for (input, size) in sizes.iter().enumerate() {
                    let pair = input * speakers + output;
                    slope[bin][pair] += change * (self.settings.hold / bins);
                    if over > 0.0 {
                        slope[bin][pair] += row[pair] * (self.firmness * over / size.max(1e-9));
                    }
                }
            }
        }

        let mut buffer = vec![Complex64::default(); RATE];
        for (pair, gradient) in gradient.chunks_mut(TAPS).enumerate() {
            let own = pair % (speakers + 1) == 0;
            buffer.fill(Complex64::default());
            for bin in FIRST_BIN..BINS {
                buffer[bin] = slope[bin][pair] * blend(bin as f64, own);
            }
            self.transform.inverse_in_place(&mut buffer);
            for (slot, x) in gradient.iter_mut().zip(&buffer) {
                *slot = 2.0 * x.re;
            }
        }
        cost + self.ringing(taps, gradient)
    }

    /// Standard deviation from the target times `share`, and its slope over `power` in `push`.
    fn unevenness(
        &self,
        power: &[f64],
        points: &Range<usize>,
        share: f64,
        push: &mut [f64],
    ) -> f64 {
        let smooth = self.smoother.smooth(power);
        let mut off: Vec<f64> = smooth[points.clone()]
            .iter()
            .zip(&self.smoother.target_db[points.clone()])
            .map(|(power, target)| db(*power) - target)
            .collect();
        let level = mean(&off);
        off.iter_mut().for_each(|x| *x -= level);
        let deviation = (off.iter().map(|x| x * x).sum::<f64>() / off.len() as f64 + 1e-6).sqrt();
        let grid = smooth.iter().zip(&self.smoother.weights).skip(points.start);
        for (off, (smooth, (first, weights))) in off.iter().zip(grid) {
            let slope =
                share * off / (deviation * points.len() as f64) * DB_PER_LOG / smooth.max(1e-30);
            for (push, weight) in push[*first..].iter_mut().zip(weights) {
                *push += slope * weight;
            }
        }
        share * deviation
    }

    /// Mean bass level in dB and its slope over the power.
    fn level(&self, power: &[f64]) -> (f64, Vec<f64>) {
        let mut slope = vec![0.0; BINS];
        let mut level = 0.0;
        let points = self.bass.len() as f64;
        let smooth = self.smoother.smooth(power);
        for (smooth, (first, weights)) in
            smooth[self.bass.clone()].iter().zip(&self.smoother.weights)
        {
            level += db(*smooth) / points;
            for (slope, weight) in slope[*first..].iter_mut().zip(weights) {
                *slope += DB_PER_LOG / smooth.max(1e-30) / points * weight;
            }
        }
        (level, slope)
    }

    /// Ringing before the sound is easier to hear than after it.
    fn ringing(&self, taps: &[f64], gradient: &mut [f64]) -> f64 {
        const NEAR: usize = RATE / 100;
        let mut cost = 0.0;
        for (taps, gradient) in taps.chunks(TAPS).zip(gradient.chunks_mut(TAPS)) {
            for (n, (x, slope)) in taps.iter().zip(gradient).enumerate() {
                let weight = if n + NEAR < CENTRE {
                    self.settings.early
                } else {
                    0.02 * (n.saturating_sub(CENTRE) as f64 / TAPS as f64).powi(2)
                };
                cost += weight * x * x;
                *slope += 2.0 * weight * x;
            }
        }
        cost
    }
}

/// The untouched sound, delayed to the centre tap.
fn untouched(bin: usize) -> Complex64 {
    Complex64::cis(-2.0 * PI * (bin * CENTRE) as f64 / RATE as f64)
}

/// Power at one spot when all inputs play the same, through the filters or untouched: `[Hz]`, 0
/// to [`BINS`] Hz.
pub(crate) fn played(room: &[Vec<Complex64>], taps: Option<&[f64]>) -> Vec<f64> {
    let speakers = room.len();
    let mut heard = vec![Complex64::default(); BINS];
    let transform = Transform::new(RATE);
    for (output, speaker) in room.iter().enumerate() {
        let mut gain = vec![Complex64::from(1.0); BINS];
        if let Some(taps) = taps {
            for (bin, gain) in gain.iter_mut().enumerate() {
                *gain = untouched(bin) * (1.0 - blend(bin as f64, true));
            }
            for input in 0..speakers {
                let pair = input * speakers + output;
                let spectrum = transform.spectrum(&taps[pair * TAPS..(pair + 1) * TAPS]);
                for (bin, gain) in gain.iter_mut().enumerate() {
                    *gain += spectrum[bin] * blend(bin as f64, input == output);
                }
            }
        }
        for (sum, (x, gain)) in heard.iter_mut().zip(speaker.iter().zip(gain)) {
            *sum += x * gain;
        }
    }
    heard.iter().map(|x| x.norm_sqr()).collect()
}

/// Limited-memory BFGS with a backtracking line search.
fn minimise(x: &mut [f64], steps: usize, mut cost: impl FnMut(&[f64], &mut [f64]) -> f64) -> f64 {
    const MEMORY: usize = 16;
    let dot = |a: &[f64], b: &[f64]| -> f64 { a.iter().zip(b).map(|(a, b)| a * b).sum() };
    let mut gradient = vec![0.0; x.len()];
    let mut value = cost(x, &mut gradient);
    let mut history: std::collections::VecDeque<(Vec<f64>, Vec<f64>, f64)> = Default::default();
    let mut trial = x.to_vec();
    let mut slope = vec![0.0; x.len()];
    for _ in 0..steps {
        let mut direction = gradient.clone();
        let mut factors = Vec::with_capacity(history.len());
        for (step, change, rho) in history.iter().rev() {
            let factor = rho * dot(step, &direction);
            for (d, y) in direction.iter_mut().zip(change) {
                *d -= factor * y;
            }
            factors.push(factor);
        }
        let scale = match history.back() {
            Some((_, change, rho)) => 1.0 / (rho * dot(change, change)),
            None => 0.1 / dot(&gradient, &gradient).sqrt().max(1e-12),
        };
        direction.iter_mut().for_each(|d| *d *= scale);
        for ((step, change, rho), factor) in history.iter().zip(factors.iter().rev()) {
            let correction = factor - rho * dot(change, &direction);
            for (d, s) in direction.iter_mut().zip(step) {
                *d += correction * s;
            }
        }
        let descent = -dot(&direction, &gradient);
        if descent >= 0.0 {
            if history.is_empty() {
                return value;
            }
            history.clear();
            continue;
        }

        let mut length = 1.0;
        let reached = loop {
            for ((t, x), d) in trial.iter_mut().zip(x.iter()).zip(&direction) {
                *t = x - length * d;
            }
            let reached = cost(&trial, &mut slope);
            if reached <= value + 1e-4 * length * descent {
                break Some(reached);
            }
            length *= 0.4;
            if length < 1e-8 {
                break None;
            }
        };
        let Some(reached) = reached else {
            return value;
        };
        let step: Vec<f64> = trial.iter().zip(x.iter()).map(|(t, x)| t - x).collect();
        let change: Vec<f64> = slope.iter().zip(&gradient).map(|(a, b)| a - b).collect();
        let curvature = dot(&step, &change);
        if curvature > 1e-12 {
            if history.len() == MEMORY {
                history.pop_front();
            }
            history.push_back((step, change, 1.0 / curvature));
        }
        x.copy_from_slice(&trial);
        gradient.copy_from_slice(&slope);
        let gain = value - reached;
        value = reached;
        if gain < 1e-6 * value.abs() {
            return value;
        }
    }
    value
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_slope_matches_the_cost() {
        let layout = Layout::Stereo;
        let mut seed = 1_u64;
        let mut random = || {
            seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (seed >> 40) as f64 / f64::from(1 << 24) - 0.5
        };
        let rooms: Vec<Room> = (0..3)
            .map(|_| {
                (0..2)
                    .map(|_| {
                        (0..BINS)
                            .map(|_| Complex64::new(random(), random()))
                            .collect()
                    })
                    .collect()
            })
            .collect();
        let settings = Settings {
            alone: 0.5,
            hold: 0.3,
            doubt: 0.3,
            early: 0.5,
            differing_db: -20.0,
        };
        let smoother = Smoother::new();
        let edge = |hz: f64| Edge {
            plays_hz: hz,
            boost_hz: hz,
        };
        let mut design = Design::new(
            layout,
            &rooms,
            &[edge(40.0), edge(60.0)],
            settings,
            0.0,
            &smoother,
        );
        design.firmness = 1.0;
        let mut taps = vec![0.0; 4 * TAPS];
        taps.iter_mut().for_each(|x| *x = 0.2 * random());
        taps[CENTRE] += 1.5;
        let mut gradient = vec![0.0; taps.len()];
        design.cost(&taps, &mut gradient);
        let mut unused = gradient.clone();
        for n in [
            0,
            CENTRE,
            TAPS + 3,
            2 * TAPS + 100,
            3 * TAPS + CENTRE,
            4 * TAPS - 1,
        ] {
            let mut nudged = taps.clone();
            nudged[n] += 1e-5;
            let up = design.cost(&nudged, &mut unused);
            nudged[n] -= 2e-5;
            let down = design.cost(&nudged, &mut unused);
            let slope = (up - down) / 2e-5;
            assert!(
                (slope - gradient[n]).abs() < 1e-3 * slope.abs().max(1.0),
                "tap {n}: {slope} against {}",
                gradient[n]
            );
        }
    }
}
