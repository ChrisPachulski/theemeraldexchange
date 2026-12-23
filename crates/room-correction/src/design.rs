//! Finds the filters that make the bass even.
//!
//! Every input may reach every speaker below 150 Hz. The search runs directly on the README's
//! measure, over filters that are short at a low sample rate, so what it improves is what is
//! judged. Film bass is mostly the same in all channels, so the speakers are tuned to add up well
//! together; each input alone has to come out even too. Phase is left free.

use std::{f64::consts::PI, ops::Range};

use crate::{
    Layout,
    capture::LEAD_SAMPLES,
    dsp::{Complex64, Transform, db, median, step},
    measure::{BASS_LEVEL_HZ, HIGH_HZ, LOW_HZ, Smoother, mean},
};

/// Sample rate the bass filters are designed at.
pub(crate) const RATE: usize = 1_200;
pub(crate) const TAPS: usize = 344;
/// Tap that carries the undelayed sound. Only 10 ms lie before it, inside what the ear masks, and
/// more would not make the bass any more even.
pub(crate) const CENTRE: usize = 12;
/// The design works on 1 Hz bins in this range.
pub(crate) const FIRST_BIN: usize = 1;
pub(crate) const BINS: usize = 400;
/// Enough of a room to tell the level of its midrange.
pub(crate) const ROOM_BINS: usize = 2_100;

/// Above this only the input's own speaker plays, and [`HANDOVER_HZ`] ends the correction.
const SHARED_HZ: (f64, f64) = (115.0, 145.0);
const HANDOVER_HZ: (f64, f64) = (302.0, 350.0);
/// The measure cannot see a level, so a design could look better by playing less bass. It has to
/// keep the average below [`BASS_LEVEL_HZ`] where it was. An input alone may lose a little, and so
/// may opposite sounds in a left and right pair, above the range where bass is mono anyway.
const BASS_LEVEL_SLACK_DB: f64 = 0.1;
const ALONE_LOSS_DB: f64 = 0.3;
const OPPOSITE_LOSS_DB: f64 = 2.0;
const OPPOSITE_HZ: f64 = 80.0;

/// Gain allowed in a speaker, a little inside +6 dB and 0 dB.
const MOST_GAIN: f64 = 1.94;
const MOST_GAIN_BELOW_EDGE: f64 = 0.98;
/// Power gain allowed above 300 Hz, a little inside -3 and +3 dB.
const MID_GAIN: (f64, f64) = (0.56, 1.8);

/// What a design weighs against evenness of the shared bass, in dB of unevenness.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Settings {
    /// Weight of the evenness of each input playing alone.
    pub alone: f64,
    /// Cost of moving away from the untouched sound.
    pub hold: f64,
    /// Expected power error at unmeasured spots at 300 Hz, relative to a speaker's power.
    pub doubt: f64,
    /// How far inside the limits on [`PARTS`] to aim, so that they hold at other spots too.
    pub spare_db: [f64; PARTS.len()],
}

/// How hard the limits push, in rounds.
const FIRMNESS: [f64; 3] = [0.3, 10.0, 300.0];
const LEVEL_WEIGHT: f64 = 3.0;
const PART_WEIGHT: f64 = 0.1;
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

/// Twelfth octaves from 15 Hz to 1 kHz.
fn edge_grid() -> Vec<f64> {
    (0..73)
        .map(|n| 15.0 * 2.0_f64.powf(f64::from(n) / 12.0))
        .collect()
}

/// Mean over a third of an octave of a power on 1 Hz bins.
pub(crate) fn third_octave(power: &[f64], hz: f64) -> f64 {
    let half = 2.0_f64.powf(1.0 / 6.0);
    mean(&power[(hz / half) as usize..=(hz * half) as usize])
}

/// Levels in dB on [`edge_grid`] against the middle of what the speaker plays.
fn levels(power: &[f64], is_lfe: bool) -> Vec<f64> {
    let grid = edge_grid();
    let levels: Vec<f64> = grid.iter().map(|hz| db(third_octave(power, *hz))).collect();
    let middle = if is_lfe { 30.0..100.0 } else { 60.0..1_000.0 };
    let middle: Vec<f64> = grid
        .iter()
        .zip(&levels)
        .filter(|(hz, _)| middle.contains(*hz))
        .map(|(_, level)| *level)
        .collect();
    let middle = median(&middle);
    levels.iter().map(|level| level - middle).collect()
}

/// Lowest frequency within 10 dB of the speaker's middle level.
pub(crate) fn plays_from(power: &[f64], is_lfe: bool) -> Option<f64> {
    let first = levels(power, is_lfe)
        .iter()
        .position(|level| *level >= -10.0)?;
    Some(edge_grid()[first])
}

/// Judged on the average of all spots, and never below the range that is measured.
pub(crate) fn low_edges(rooms: &[Room], lfe: Option<usize>) -> Vec<Edge> {
    let grid = edge_grid();
    (0..rooms.first().map_or(0, Vec::len))
        .map(|speaker| {
            let is_lfe = lfe == Some(speaker);
            let power = mean_power(rooms, speaker);
            let levels = levels(&power, is_lfe);
            let strong = |n: usize| levels[n] >= -6.0;
            let inside = if is_lfe { 50.0 } else { 120.0 };
            let start = grid.iter().position(|hz| *hz >= inside).unwrap_or(0);
            let boost = (start..grid.len()).find(|n| strong(*n)).map(|mut n| {
                while n > 0 && strong(n - 1) {
                    n -= 1;
                }
                n
            });
            Edge {
                plays_hz: plays_from(&power, is_lfe).unwrap_or(HIGH_HZ).max(LOW_HZ),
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

/// One way the inputs can play together, and what is asked of it.
struct Voice {
    /// Factor of each input.
    mix: Vec<f64>,
    /// Weight of its evenness, and the grid points that count.
    weight: f64,
    points: Range<usize>,
    /// Mean level over some grid points, averaged over all spots, and how far it may move.
    level_points: Range<usize>,
    level_db: f64,
    room_db: Range<f64>,
    /// Most energy in each of [`PARTS`] at each spot, in dB of all of it.
    most: Vec<[f64; PARTS.len()]>,
}

/// First arrival in what a seat hears.
const ARRIVAL: usize = CENTRE + LEAD_SAMPLES * RATE / crate::SAMPLE_RATE as usize;
/// The ear masks what comes at most some 20 ms before a louder sound (Fastl and Zwicker,
/// Psychoacoustics), so energy earlier than that is held down, and so is what rings on 200 and
/// 400 ms after the first arrival. The parts start a little sooner than that. The one at 100 ms
/// keeps a design from piling up energy just before 200.
pub(crate) const PARTS: [Range<usize>; 4] = [
    0..ARRIVAL - RATE * 17 / 1_000,
    ARRIVAL + RATE / 10..RATE,
    ARRIVAL + RATE * 185 / 1_000..RATE,
    ARRIVAL + RATE * 385 / 1_000..RATE,
];
/// Most early energy, unless the untouched sound has more.
const EARLY_DB: f64 = -30.0;
/// How much the late shares may grow.
const LATE_GROWTH_DB: f64 = 2.0;
/// Late energy below these shares is left alone.
const LATE_FLOOR_DB: [f64; 3] = [-13.0, -25.0, -35.0];

/// How much of the sound at a seat may fall in each of [`PARTS`], from the untouched shares.
pub(crate) fn most_in_parts(untouched: [f64; PARTS.len()]) -> [f64; PARTS.len()] {
    let late = |part: usize| (untouched[part] + LATE_GROWTH_DB).max(LATE_FLOOR_DB[part - 1]);
    [untouched[0].max(EARLY_DB), late(1), late(2), late(3)]
}

/// Share of the energy in each of [`PARTS`] in dB, for a sound at a seat on 1 Hz bins that has
/// its first arrival at [`ARRIVAL`].
pub(crate) fn parts_db(transform: &Transform, heard: &[Complex64]) -> [f64; PARTS.len()] {
    let wave = wave(transform, heard);
    PARTS.map(|part| share_db(transform, &wave, &part, None))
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
    voices: Vec<Voice>,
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
            voices: Vec::new(),
            firmness: FIRMNESS[0],
        };
        design.voices = design.voices(layout, playable(edges, smoother), raise_db);
        design
    }

    fn voices(&self, layout: Layout, playable: Range<usize>, raise_db: f64) -> Vec<Voice> {
        let below = |hz: f64| self.smoother.hz.iter().filter(|x| **x <= hz).count();
        let bass = 0..below(BASS_LEVEL_HZ);
        let speakers = self.speakers;
        let voice = |mix: Vec<f64>, weight, points, level_points: &Range<usize>, room_db| {
            let mut voice = Voice {
                mix,
                weight,
                points,
                level_points: level_points.clone(),
                level_db: 0.0,
                room_db,
                most: Vec::new(),
            };
            for spot in 0..self.spots {
                let heard: Vec<Complex64> = (0..BINS)
                    .map(|bin| {
                        let room = &self.rooms[bin][spot * speakers..][..speakers];
                        voice
                            .mix
                            .iter()
                            .zip(room)
                            .map(|(mix, x)| x * *mix)
                            .sum::<Complex64>()
                            * untouched(bin)
                    })
                    .collect();
                let power: Vec<f64> = heard.iter().map(|x| x.norm_sqr()).collect();
                voice.level_db += self.level(&power, level_points).0 / self.spots as f64;
                let most = most_in_parts(parts_db(&self.transform, &heard));
                voice.most.push(std::array::from_fn(|part| {
                    most[part] - self.settings.spare_db[part]
                }));
            }
            voice
        };

        let slack = BASS_LEVEL_SLACK_DB;
        let mut voices = vec![voice(
            vec![1.0; speakers],
            1.0,
            playable.clone(),
            &bass,
            raise_db - slack..raise_db + slack,
        )];
        for input in 0..speakers {
            let mut mix = vec![0.0; speakers];
            mix[input] = 1.0;
            let points = if Some(input) == layout.lfe() {
                let end = below(110.0);
                playable.start.min(end / 2)..end
            } else {
                playable.clone()
            };
            let weight = self.settings.alone / speakers as f64;
            voices.push(voice(
                mix,
                weight,
                points,
                &bass,
                -ALONE_LOSS_DB..f64::INFINITY,
            ));
        }
        for &(left, right) in layout.pairs() {
            let mut mix = vec![0.0; speakers];
            mix[left] = 1.0;
            mix[right] = -1.0;
            let points = below(OPPOSITE_HZ)..self.smoother.hz.len();
            voices.push(voice(
                mix,
                0.0,
                playable.clone(),
                &points,
                -OPPOSITE_LOSS_DB..f64::INFINITY,
            ));
        }
        voices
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
        // The rounds after the first only firm up the limits, so the better start goes on alone.
        self.firmness = FIRMNESS[0];
        let starts = [own, shared].map(|mut taps| {
            let cost = minimise(&mut taps, steps, |x, slope| self.cost(x, slope));
            (cost, taps)
        });
        let [own, shared] = starts;
        let (_, mut taps) = if own.0 < shared.0 { own } else { shared };
        for firmness in &FIRMNESS[1..] {
            self.firmness = *firmness;
            minimise(&mut taps, steps / 2, |x, slope| self.cost(x, slope));
        }
        taps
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

        // Slope over what each input sounds like at each spot, `[Hz][spot * speakers + input]`,
        // and over the power all inputs add up to.
        let spots = self.spots as f64;
        let mut pull = vec![vec![Complex64::default(); self.spots * speakers]; BINS];
        let mut pulls = vec![0.0; BINS];
        for (number, voice) in self.voices.iter().enumerate() {
            let together = number == 0;
            let sounds: Vec<Vec<Complex64>> = (0..self.spots)
                .map(|spot| {
                    heard
                        .iter()
                        .map(|at| {
                            let inputs = at.iter().skip(spot * speakers);
                            voice.mix.iter().zip(inputs).map(|(mix, x)| x * *mix).sum()
                        })
                        .collect()
                })
                .collect();
            let powers: Vec<Vec<f64>> = sounds
                .iter()
                .map(|sound| {
                    let extra = if together { 1.0 } else { 0.0 };
                    sound
                        .iter()
                        .zip(&spread)
                        .map(|(x, spread)| x.norm_sqr() + extra * spread)
                        .collect()
                })
                .collect();
            let levels: Vec<(f64, Vec<f64>)> = powers
                .iter()
                .map(|power| self.level(power, &voice.level_points))
                .collect();
            let moved = levels.iter().map(|level| level.0).sum::<f64>() / spots - voice.level_db;
            let over = moved - moved.max(voice.room_db.start).min(voice.room_db.end);
            let firm = LEVEL_WEIGHT * self.firmness;
            cost += firm * over * over;

            for (spot, sound) in sounds.iter().enumerate() {
                let mut push = vec![0.0; BINS];
                if voice.weight > 0.0 {
                    cost += self.unevenness(
                        &powers[spot],
                        &voice.points,
                        voice.weight / spots,
                        &mut push,
                    );
                }
                if over != 0.0 {
                    for (push, slope) in push.iter_mut().zip(&levels[spot].1) {
                        *push += 2.0 * firm * over * slope / spots;
                    }
                }
                let mut turn = vec![Complex64::default(); BINS];
                let wave = wave(&self.transform, sound);
                for (part, most) in PARTS.iter().zip(voice.most[spot]) {
                    let over = (share_db(&self.transform, &wave, part, None) - most).max(0.0);
                    if over > 0.0 {
                        let firm = PART_WEIGHT * self.firmness / spots;
                        cost += firm * over * over;
                        share_db(
                            &self.transform,
                            &wave,
                            part,
                            Some((&mut turn, 2.0 * firm * over)),
                        );
                    }
                }
                for bin in FIRST_BIN..BINS {
                    let slope = sound[bin] * push[bin] + turn[bin];
                    for (input, mix) in voice.mix.iter().enumerate() {
                        pull[bin][spot * speakers + input] += slope * *mix;
                    }
                    if together {
                        pulls[bin] += push[bin];
                    }
                }
            }
        }

        let bins = (BINS - FIRST_BIN) as f64;
        for bin in FIRST_BIN..BINS {
            let row = &gains[bin];
            for spot in 0..self.spots {
                let room = &self.rooms[bin][spot * speakers..][..speakers];
                for input in 0..speakers {
                    let pull = pull[bin][spot * speakers + input];
                    for output in self.outputs(input, bin) {
                        slope[bin][input * speakers + output] += pull * room[output].conj();
                    }
                }
            }
            for input in 0..speakers {
                for output in self.outputs(input, bin) {
                    let pair = input * speakers + output;
                    slope[bin][pair] += into[bin][output] * (pulls[bin] * self.doubt[bin][output]);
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

    /// Mean level over some grid points in dB, and its slope over the power.
    fn level(&self, power: &[f64], points: &Range<usize>) -> (f64, Vec<f64>) {
        let mut slope = vec![0.0; BINS];
        let mut level = 0.0;
        let count = points.len() as f64;
        let smooth = self.smoother.smooth(power);
        for point in points.clone() {
            let (first, weights) = &self.smoother.weights[point];
            level += db(smooth[point]) / count;
            for (slope, weight) in slope[*first..].iter_mut().zip(weights) {
                *slope += DB_PER_LOG / smooth[point].max(1e-30) / count * weight;
            }
        }
        (level, slope)
    }

    /// Keeps the filters short where nothing else decides.
    fn ringing(&self, taps: &[f64], gradient: &mut [f64]) -> f64 {
        let mut cost = 0.0;
        for (taps, gradient) in taps.chunks(TAPS).zip(gradient.chunks_mut(TAPS)) {
            for (n, (x, slope)) in taps.iter().zip(gradient).enumerate() {
                let weight = 0.02 * (n.abs_diff(CENTRE) as f64 / TAPS as f64).powi(2);
                cost += weight * x * x;
                *slope += 2.0 * weight * x;
            }
        }
        cost
    }
}

/// What a seat hears over one second, within the corrected band.
fn wave(transform: &Transform, heard: &[Complex64]) -> Vec<f64> {
    let mut buffer = vec![Complex64::default(); RATE];
    for (bin, x) in heard.iter().enumerate() {
        buffer[bin] = x * band(bin);
    }
    transform.inverse_in_place(&mut buffer);
    buffer.iter().map(|x| 2.0 * x.re).collect()
}

/// Share of the energy in a part of the wave, in dB. Adds a weight times its slope over the
/// spectrum to `push`.
fn share_db(
    transform: &Transform,
    wave: &[f64],
    part: &Range<usize>,
    push: Option<(&mut [Complex64], f64)>,
) -> f64 {
    let energy = |wave: &[f64]| wave.iter().map(|x| x * x).sum::<f64>().max(1e-30);
    let (some, all) = (energy(&wave[part.clone()]), energy(wave));
    if let Some((push, weight)) = push {
        let mut buffer: Vec<Complex64> = wave
            .iter()
            .enumerate()
            .map(|(n, x)| {
                let inside = if part.contains(&n) { 1.0 / some } else { 0.0 };
                Complex64::from(x * (inside - 1.0 / all))
            })
            .collect();
        transform.forward_in_place(&mut buffer);
        for (bin, push) in push.iter_mut().enumerate() {
            *push += buffer[bin] * (2.0 * DB_PER_LOG * weight * band(bin));
        }
    }
    db(some / all)
}

/// Weight of a bin in the wave a seat hears.
fn band(bin: usize) -> f64 {
    step(bin as f64, 25.0, 35.0) * (1.0 - step(bin as f64, 290.0, 310.0))
}

/// The untouched sound, delayed to the centre tap.
pub(crate) fn untouched(bin: usize) -> Complex64 {
    Complex64::cis(-2.0 * PI * (bin * CENTRE) as f64 / RATE as f64)
}

/// Sound at one spot when all inputs play the same, through the filters or untouched and
/// delayed alike: `[Hz]`, 0 to [`BINS`] Hz.
pub(crate) fn played(room: &[Vec<Complex64>], taps: Option<&[f64]>) -> Vec<Complex64> {
    let speakers = room.len();
    let mut heard = vec![Complex64::default(); BINS];
    let transform = Transform::new(RATE);
    for (output, speaker) in room.iter().enumerate() {
        let mut gain: Vec<Complex64> = (0..BINS).map(untouched).collect();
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
    heard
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
            spare_db: [10.0; 4],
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
        for voice in &mut design.voices {
            voice.room_db = 3.0..4.0;
        }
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
