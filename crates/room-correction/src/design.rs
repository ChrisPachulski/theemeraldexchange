//! Finds the filters that make the bass even.
//!
//! Every input may reach every speaker below 150 Hz. The search runs directly on the README's
//! measure, over filters that are short at a low sample rate, so what it improves is what is
//! judged. Phase is left free: only the power that reaches a seat counts.

use std::{f64::consts::PI, ops::Range};

use crate::{
    Layout,
    dsp::{Complex64, Transform, db, median, step},
    measure::{BASS_LEVEL_HZ, HIGH_HZ, LOW_HZ, Smoother, mean},
};

/// Sample rate the bass filters are designed at.
pub(crate) const RATE: usize = 1_200;
pub(crate) const TAPS: usize = 288;
/// Tap that carries the undelayed sound; the filters may ring a little before it.
pub(crate) const CENTRE: usize = 20;
/// The design works on 1 Hz bins in this range.
pub(crate) const FIRST_BIN: usize = 1;
pub(crate) const BINS: usize = 400;
/// Enough of a room to tell the level of its midrange.
pub(crate) const ROOM_BINS: usize = 2_100;

/// Above this only the input's own speaker plays, and [`HANDOVER_HZ`] ends the correction.
const SHARED_HZ: (f64, f64) = (115.0, 145.0);
const HANDOVER_HZ: (f64, f64) = (302.0, 350.0);
/// How far the average bass may move from where the room or the midrange puts it. Without this
/// the search buys evenness by turning the bass down towards its deepest dip.
const LEVEL_ROOM_DB: f64 = 3.0;

/// The measure cannot see a level, so a design could look better by playing less bass. It has to
/// keep the average below [`BASS_LEVEL_HZ`] where it was.
const BASS_LEVEL_SLACK_DB: f64 = 0.2;

/// Power gain allowed in a speaker, a little inside +6 dB and 0 dB.
const MOST_GAIN: f64 = 3.75;
const MOST_GAIN_BELOW_EDGE: f64 = 0.96;
/// Power gain allowed above 300 Hz, a little inside -3 and +3 dB.
const MID_GAIN: (f64, f64) = (0.56, 1.8);

/// How strongly a design is held back.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Strength {
    /// Whether an input may use other speakers than its own.
    pub shared: bool,
    pub own: f64,
    pub cross: f64,
    /// Expected power error at unmeasured spots at 300 Hz, relative to a speaker's power.
    pub doubt: f64,
}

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

/// Adds spots between and just beyond the measured ones of each seat. A design that only works
/// because of a cancellation at the exact measured points does badly there.
pub(crate) fn with_neighbours(rooms: &[Room], seats: &[u32]) -> Vec<Room> {
    let mut all = rooms.to_vec();
    for a in 0..rooms.len() {
        for b in a + 1..rooms.len() {
            if seats[a] != seats[b] {
                continue;
            }
            for along in [-0.5, 0.5, 1.5] {
                let spot = rooms[a]
                    .iter()
                    .zip(&rooms[b])
                    .map(|(a, b)| {
                        a.iter()
                            .zip(b)
                            .map(|(a, b)| a * (1.0 - along) + b * along)
                            .collect()
                    })
                    .collect();
                all.push(spot);
            }
        }
    }
    all
}

/// Range the average level over target may end up in, and the grid points it is judged on.
struct Aim {
    low_db: f64,
    high_db: f64,
    points: Range<usize>,
    weight: f64,
}

pub(crate) struct Design<'a> {
    smoother: &'a Smoother,
    transform: Transform,
    strength: Strength,
    speakers: usize,
    spots: usize,
    /// `[Hz][spot * speakers + speaker]`, scaled to a mean power of about one.
    rooms: Vec<Vec<Complex64>>,
    /// `[Hz][speaker]`
    doubt: Vec<Vec<f64>>,
    /// `[Hz][speaker]`
    most_gain: Vec<Vec<f64>>,
    inputs: Vec<Aim>,
    total: Aim,
    average: Aim,
    /// How many of the spots were measured; they come first.
    measured: usize,
    /// Average level of the untouched bass, on the first points of the grid.
    bass_db: f64,
    bass_points: usize,
    limit_weight: f64,
}

impl<'a> Design<'a> {
    pub fn new(
        layout: Layout,
        rooms: &[Room],
        seats: &[u32],
        edges: &[Edge],
        strength: Strength,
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

        let all = with_neighbours(rooms, seats);
        let by_bin = (0..BINS)
            .map(|bin| {
                all.iter()
                    .flat_map(|room| room.iter().map(move |speaker| speaker[bin] / scale.sqrt()))
                    .collect()
            })
            .collect();

        let bass = |power: &[f64], points: &Range<usize>| -> f64 {
            mean(&smoother.over_target_db(power)[points.clone()]) - db(scale)
        };
        let mid = |power: &[f64]| db(mean(&power[305..BINS])) - db(scale);
        let aim = |levels: &[f64], points: &Range<usize>, weight: f64| Aim {
            low_db: levels.iter().copied().fold(f64::INFINITY, f64::min) - LEVEL_ROOM_DB,
            high_db: levels.iter().copied().fold(f64::NEG_INFINITY, f64::max) + LEVEL_ROOM_DB,
            points: points.clone(),
            weight,
        };
        let everything = playable(edges, smoother);
        let inputs = powers
            .iter()
            .enumerate()
            .map(|(input, power)| {
                if Some(input) == layout.lfe() {
                    let end = smoother.hz.iter().filter(|hz| **hz <= 110.0).count();
                    let points = everything.start.min(end / 2)..end;
                    aim(&[bass(power, &points)], &points, 0.5)
                } else {
                    aim(&[bass(power, &everything), mid(power)], &everything, 0.5)
                }
            })
            .collect();
        let sum: Vec<f64> = (0..BINS)
            .map(|bin| powers.iter().map(|power| power[bin]).sum())
            .collect();
        let bass_points = smoother
            .hz
            .iter()
            .filter(|hz| **hz <= BASS_LEVEL_HZ)
            .count();
        let levels = [bass(&sum, &everything), mid(&sum)];

        let per_bin = |value: &dyn Fn(usize, usize) -> f64| -> Vec<Vec<f64>> {
            (0..BINS)
                .map(|bin| (0..speakers).map(|speaker| value(bin, speaker)).collect())
                .collect()
        };
        Design {
            smoother,
            transform: Transform::new(RATE),
            strength,
            speakers,
            spots: all.len(),
            rooms: by_bin,
            doubt: per_bin(&|bin, speaker| {
                strength.doubt * (bin as f64 / HIGH_HZ).min(1.0) * powers[speaker][bin] / scale
            }),
            most_gain: per_bin(&|bin, speaker| {
                if (bin as f64) < edges[speaker].boost_hz * 1.06 {
                    MOST_GAIN_BELOW_EDGE
                } else {
                    MOST_GAIN
                }
            }),
            inputs,
            total: aim(&levels, &everything, 1.0),
            average: aim(&levels, &everything, 2.0),
            measured: rooms.len(),
            bass_db: raise_db
                + mean(
                    &smoother.smooth(&sum)[..bass_points]
                        .iter()
                        .map(|x| db(*x / scale))
                        .collect::<Vec<_>>(),
                ),
            bass_points,
            limit_weight: 0.2,
        }
    }

    /// `[input][output][tap]`, flattened, at [`RATE`].
    pub fn run(mut self, steps: usize) -> Vec<f64> {
        let mut taps = vec![0.0; self.speakers * self.speakers * TAPS];
        for speaker in 0..self.speakers {
            taps[(speaker * self.speakers + speaker) * TAPS + CENTRE] = 1.0;
        }
        minimise(&mut taps, steps, |x, gradient| self.cost(x, gradient));
        self.limit_weight = 5.0;
        minimise(&mut taps, steps / 4, |x, gradient| self.cost(x, gradient));
        taps
    }

    fn outputs(&self, input: usize, bin: usize) -> Range<usize> {
        if self.strength.shared && (bin as f64) < SHARED_HZ.1 {
            0..self.speakers
        } else {
            input..input + 1
        }
    }

    /// `[Hz][input * speakers + output]` including the part that stays untouched.
    fn gains(&self, taps: &[f64]) -> Vec<Vec<Complex64>> {
        let speakers = self.speakers;
        let mut gains = vec![vec![Complex64::default(); speakers * speakers]; BINS];
        for input in 0..speakers {
            for output in 0..speakers {
                if input != output && !self.strength.shared {
                    continue;
                }
                let pair = input * speakers + output;
                let spectrum = self
                    .transform
                    .spectrum(&taps[pair * TAPS..(pair + 1) * TAPS]);
                for bin in FIRST_BIN..BINS {
                    let share = blend(bin as f64, input == output);
                    gains[bin][pair] = spectrum[bin] * share;
                    if input == output {
                        gains[bin][pair] += untouched(bin) * (1.0 - share);
                    }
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

        // What each input sounds like at each spot: `[Hz][spot * speakers + input]`.
        let mut heard = vec![Vec::new(); BINS];
        let mut spread = vec![vec![0.0; speakers]; BINS];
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
                spread[bin][input] = outputs
                    .map(|o| self.doubt[bin][o] * row[o].norm_sqr())
                    .sum();
            }
            heard[bin] = at;
        }

        // Slope of the cost over the power of each input at each spot.
        let mut pull = vec![vec![0.0; self.spots * speakers]; BINS];
        let mut total = vec![vec![0.0; BINS]; self.spots];
        let mut power = vec![0.0; BINS];
        let mut push = vec![0.0; BINS];
        for (spot, total) in total.iter_mut().enumerate() {
            for (input, aim) in self.inputs.iter().enumerate() {
                for bin in FIRST_BIN..BINS {
                    power[bin] =
                        heard[bin][spot * speakers + input].norm_sqr() + spread[bin][input];
                    total[bin] += power[bin];
                }
                push.fill(0.0);
                let share = 1.0 / (self.spots * speakers) as f64;
                cost += self.unevenness(&power, aim, share, &mut push);
                for bin in FIRST_BIN..BINS {
                    pull[bin][spot * speakers + input] += push[bin];
                }
            }
        }
        let mut average = vec![0.0; BINS];
        let mut push_average = vec![0.0; BINS];
        for total in &total {
            for (sum, x) in average.iter_mut().zip(total) {
                *sum += x / self.spots as f64;
            }
        }
        cost += self.unevenness(&average, &self.average, 1.0, &mut push_average);
        let mut push_measured = vec![0.0; BINS];
        cost += self.bass_level(&total[..self.measured], &mut push_measured);
        for (spot, total) in total.iter().enumerate() {
            push.fill(0.0);
            if spot < self.measured {
                push.copy_from_slice(&push_measured);
            }
            cost += self.unevenness(total, &self.total, 1.0 / self.spots as f64, &mut push);
            for bin in FIRST_BIN..BINS {
                let push = push[bin] + push_average[bin] / self.spots as f64;
                for input in 0..speakers {
                    pull[bin][spot * speakers + input] += push;
                }
            }
        }

        let bins = (BINS - FIRST_BIN) as f64;
        for bin in FIRST_BIN..BINS {
            let row = &gains[bin];
            for input in 0..speakers {
                for output in self.outputs(input, bin) {
                    let pair = input * speakers + output;
                    let mut sum = Complex64::default();
                    let mut pulls = 0.0;
                    for spot in 0..self.spots {
                        let pull = pull[bin][spot * speakers + input];
                        pulls += pull;
                        sum += heard[bin][spot * speakers + input]
                            * self.rooms[bin][spot * speakers + output].conj()
                            * pull;
                    }
                    sum += row[pair] * (pulls * self.doubt[bin][output]);

                    let (rest, hold) = if input == output {
                        (untouched(bin), self.strength.own)
                    } else {
                        (Complex64::default(), self.strength.cross)
                    };
                    let change = row[pair] - rest;
                    cost += hold / bins * change.norm_sqr();
                    sum += change * (hold / bins);

                    if input == output && bin as f64 > HIGH_HZ {
                        let gain = row[pair].norm_sqr();
                        let over = (gain - MID_GAIN.1).max(0.0) - (MID_GAIN.0 - gain).max(0.0);
                        cost += 25.0 * self.limit_weight * over * over;
                        sum += row[pair] * (50.0 * self.limit_weight * over);
                    }
                    slope[bin][pair] = sum;
                }
            }
            for output in 0..speakers {
                // Worst case over inputs that carry the same bass, as film mixes often do.
                let sizes: Vec<f64> = (0..speakers)
                    .map(|input| row[input * speakers + output].norm())
                    .collect();
                let gain: f64 = sizes.iter().sum();
                let over = (gain * gain - self.most_gain[bin][output]).max(0.0);
                if over > 0.0 {
                    cost += self.limit_weight * over * over;
                    for (input, size) in sizes.iter().enumerate() {
                        let pair = input * speakers + output;
                        slope[bin][pair] +=
                            row[pair] * (2.0 * self.limit_weight * over * gain / size.max(1e-9));
                    }
                }
            }
        }

        gradient.fill(0.0);
        let mut buffer = vec![Complex64::default(); RATE];
        for input in 0..speakers {
            for output in 0..speakers {
                if input != output && !self.strength.shared {
                    continue;
                }
                let pair = input * speakers + output;
                buffer.fill(Complex64::default());
                for bin in FIRST_BIN..BINS {
                    buffer[bin] = slope[bin][pair] * blend(bin as f64, input == output);
                }
                self.transform.inverse_in_place(&mut buffer);
                for (slot, x) in gradient[pair * TAPS..].iter_mut().zip(&buffer[..TAPS]) {
                    *slot = 2.0 * x.re;
                }
            }
        }
        cost + self.ringing(taps, gradient) + self.loudest(taps, gradient)
    }

    /// Mean squared distance from the target, and its slope over `power` added to `push`.
    fn unevenness(&self, power: &[f64], aim: &Aim, share: f64, push: &mut [f64]) -> f64 {
        let smooth = self.smoother.smooth(power);
        let mut off: Vec<f64> = smooth[aim.points.clone()]
            .iter()
            .zip(&self.smoother.target_db[aim.points.clone()])
            .map(|(power, target)| db(*power) - target)
            .collect();
        let level = mean(&off).clamp(aim.low_db, aim.high_db);
        off.iter_mut().for_each(|x| *x -= level);
        let weight = aim.weight * share / aim.points.len() as f64;
        let grid = smooth
            .iter()
            .zip(&self.smoother.weights)
            .skip(aim.points.start);
        for (off, (smooth, (first, weights))) in off.iter().zip(grid) {
            let slope = weight * 2.0 * off * 10.0 / std::f64::consts::LN_10 / smooth.max(1e-30);
            for (push, weight) in push[*first..].iter_mut().zip(weights) {
                *push += slope * weight;
            }
        }
        weight * off.iter().map(|x| x * x).sum::<f64>()
    }

    /// Cost of moving the average bass level, and its slope over the power at each spot.
    fn bass_level(&self, total: &[Vec<f64>], push: &mut [f64]) -> f64 {
        // Firm in the last round, which also raises `limit_weight`.
        let weight = 500.0 * self.limit_weight;
        let spots = total.len() as f64;
        let average: Vec<f64> = (0..BINS)
            .map(|bin| total.iter().map(|power| power[bin]).sum::<f64>() / spots)
            .collect();
        let smooth = &self.smoother.smooth(&average)[..self.bass_points];
        let points = self.bass_points as f64;
        let moved = smooth.iter().map(|x| db(*x)).sum::<f64>() / points - self.bass_db;
        let over = moved - moved.clamp(-BASS_LEVEL_SLACK_DB, BASS_LEVEL_SLACK_DB);
        for (smooth, (first, weights)) in smooth.iter().zip(&self.smoother.weights) {
            let slope = weight * 2.0 * over * 10.0
                / std::f64::consts::LN_10
                / smooth.max(1e-30)
                / points
                / spots;
            for (push, weight) in push[*first..].iter_mut().zip(weights) {
                *push += slope * weight;
            }
        }
        weight * over * over
    }

    /// Ringing before the sound is easier to hear than after it.
    fn ringing(&self, taps: &[f64], gradient: &mut [f64]) -> f64 {
        let mut cost = 0.0;
        for (taps, gradient) in taps.chunks(TAPS).zip(gradient.chunks_mut(TAPS)) {
            for (n, (x, slope)) in taps.iter().zip(gradient).enumerate() {
                let weight = if n < CENTRE {
                    ((CENTRE - n) as f64 / CENTRE as f64).powi(2)
                } else {
                    0.02 * ((n - CENTRE) as f64 / TAPS as f64).powi(2)
                };
                cost += weight * x * x;
                *slope += 2.0 * weight * x;
            }
        }
        cost
    }

    /// Soft maximum over speakers of the sum of absolute taps that feed it: the highest peak any
    /// sound could reach. Keeping it small leaves the player's limiter less to do.
    fn loudest(&self, taps: &[f64], gradient: &mut [f64]) -> f64 {
        const WEIGHT: f64 = 0.3;
        const SHARPNESS: i32 = 8;
        let size = |x: f64| (x * x + 1e-6).sqrt();
        let speakers = self.speakers;
        let mut peaks = vec![0.0; speakers];
        for (pair, taps) in taps.chunks(TAPS).enumerate() {
            peaks[pair % speakers] += taps.iter().map(|x| size(*x)).sum::<f64>();
        }
        let loudest = peaks
            .iter()
            .map(|peak: &f64| peak.powi(SHARPNESS))
            .sum::<f64>()
            .powf(1.0 / f64::from(SHARPNESS));
        for (pair, (taps, gradient)) in taps.chunks(TAPS).zip(gradient.chunks_mut(TAPS)).enumerate()
        {
            let share = WEIGHT * (peaks[pair % speakers] / loudest).powi(SHARPNESS - 1);
            for (x, slope) in taps.iter().zip(gradient) {
                *slope += share * x / size(*x);
            }
        }
        WEIGHT * loudest
    }
}

/// The untouched sound, delayed to the centre tap.
fn untouched(bin: usize) -> Complex64 {
    Complex64::cis(-2.0 * PI * (bin * CENTRE) as f64 / RATE as f64)
}

/// Power at one spot once every input has passed the filters: `[Hz]`, 0 to [`BINS`] Hz.
/// `taps` of `None` is the untouched sound.
pub(crate) fn played(room: &[Vec<Complex64>], taps: Option<&[f64]>) -> Vec<f64> {
    let speakers = room.len();
    let mut power = vec![0.0; BINS];
    let Some(taps) = taps else {
        for speaker in room {
            for (sum, x) in power.iter_mut().zip(speaker) {
                *sum += x.norm_sqr();
            }
        }
        return power;
    };
    let transform = Transform::new(RATE);
    for input in 0..speakers {
        let mut heard = vec![Complex64::default(); BINS];
        for (output, speaker) in room.iter().enumerate() {
            let pair = input * speakers + output;
            let spectrum = transform.spectrum(&taps[pair * TAPS..(pair + 1) * TAPS]);
            for (bin, sum) in heard.iter_mut().enumerate() {
                let share = blend(bin as f64, input == output);
                let mut gain = spectrum[bin] * share;
                if input == output {
                    gain += untouched(bin) * (1.0 - share);
                }
                *sum += speaker[bin] * gain;
            }
        }
        for (sum, x) in power.iter_mut().zip(heard) {
            *sum += x.norm_sqr();
        }
    }
    power
}

/// Limited-memory BFGS with a backtracking line search.
fn minimise(x: &mut [f64], steps: usize, mut cost: impl FnMut(&[f64], &mut [f64]) -> f64) {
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
                return;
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
            return;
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
            return;
        }
    }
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
        let strength = Strength {
            shared: true,
            own: 1.0,
            cross: 10.0,
            doubt: 0.3,
        };
        let smoother = Smoother::new();
        let edge = |hz: f64| Edge {
            plays_hz: hz,
            boost_hz: hz,
        };
        let design = Design::new(
            layout,
            &rooms,
            &[1, 1, 2],
            &[edge(40.0), edge(60.0)],
            strength,
            0.0,
            &smoother,
        );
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
