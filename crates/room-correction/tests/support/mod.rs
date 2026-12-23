//! Simulated rooms and phones. They find bugs; they say nothing about real rooms.
#![allow(dead_code)]

use std::f64::consts::PI;

use room_correction::{Layout, Responses, SAMPLE_RATE, period};
use rustfft::{FftPlanner, num_complex::Complex64};

const RATE: f64 = SAMPLE_RATE as f64;
const SOUND: f64 = 343.0;
const FFT: usize = 1 << 16;

pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Self {
        Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1)
    }

    pub fn uniform(&mut self, low: f64, high: f64) -> f64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        low + (high - low) * ((self.0 >> 11) as f64 / (1_u64 << 53) as f64)
    }

    pub fn normal(&mut self) -> f64 {
        (0..12).map(|_| self.uniform(0.0, 1.0)).sum::<f64>() - 6.0
    }
}

type Point = [f64; 3];

struct Mode {
    order: [f64; 3],
    shift: [f64; 3],
    wavenumber: f64,
    damping: f64,
    norm: f64,
}

struct Speaker {
    at: Point,
    gain: f64,
    low_hz: f64,
    high_hz: f64,
}

/// A shoebox with uneven walls: eigenmodes with scattered frequencies, shapes and decays.
pub struct Room {
    size: Point,
    modes: Vec<Mode>,
    speakers: Vec<Speaker>,
    seats: Vec<Point>,
    seed: u64,
}

impl Room {
    pub fn random(layout: Layout, seats: usize, seed: u64) -> Self {
        let mut rng = Rng::new(seed);
        for _ in 0..10 {
            rng.normal();
        }
        let size = [
            rng.uniform(3.2, 5.5),
            rng.uniform(4.0, 7.0),
            rng.uniform(2.35, 2.9),
        ];
        let t60_low = rng.uniform(0.35, 0.8);
        let t60_high = rng.uniform(0.2, 0.45);
        let volume = size[0] * size[1] * size[2];
        let limit = 2.0 * PI * 750.0 / SOUND;
        let mut modes = Vec::new();
        let most: Vec<usize> = size.iter().map(|l| (limit * l / PI) as usize).collect();
        for x in 0..=most[0] {
            for y in 0..=most[1] {
                for z in 0..=most[2] {
                    let order = [x as f64, y as f64, z as f64];
                    let ideal = order
                        .iter()
                        .zip(&size)
                        .map(|(n, l)| (PI * n / l).powi(2))
                        .sum::<f64>()
                        .sqrt();
                    if ideal > limit {
                        continue;
                    }
                    let hz = ideal * SOUND / (2.0 * PI);
                    let t60 = t60_low + (t60_high - t60_low) * (hz / 300.0).min(1.0);
                    let axes = order.iter().filter(|n| **n > 0.0).count() as i32;
                    modes.push(Mode {
                        order,
                        shift: order.map(|n| if n > 0.0 { 0.12 * rng.normal() } else { 0.0 }),
                        wavenumber: ideal * (1.0 + 0.015 * rng.normal()),
                        damping: 6.91 / (t60 * rng.uniform(0.7, 1.4)) / SOUND,
                        norm: 4.0 * PI * 2.0_f64.powi(axes) / volume,
                    });
                }
            }
        }

        let [w, l, _] = size;
        let mut place = |x: f64, y: f64, z: f64| -> Point {
            [
                (x + 0.15 * rng.normal()).clamp(0.15, w - 0.15),
                (y + 0.15 * rng.normal()).clamp(0.15, l - 0.15),
                z + rng.uniform(-0.1, 0.2),
            ]
        };
        let spots: Vec<(Point, bool)> = match layout {
            Layout::Stereo => vec![
                (place(w * 0.25, 0.4, 0.9), false),
                (place(w * 0.75, 0.4, 0.9), false),
            ],
            _ => {
                let mut spots = vec![
                    (place(w * 0.2, 0.4, 0.9), false),
                    (place(w * 0.8, 0.4, 0.9), false),
                    (place(w * 0.5, 0.3, 0.6), false),
                    (place(w * 0.1, 0.4, 0.2), true),
                    (place(0.2, l * 0.7, 1.6), false),
                    (place(w - 0.2, l * 0.7, 1.6), false),
                ];
                if layout == Layout::Surround71 {
                    spots.push((place(w * 0.3, l - 0.2, 1.6), false));
                    spots.push((place(w * 0.7, l - 0.2, 1.6), false));
                }
                spots
            }
        };
        let seats = (0..seats)
            .map(|seat| {
                let across = (seat as f64 + 1.0) / (seats as f64 + 1.0);
                place(w * (0.15 + 0.7 * across), l * 0.65, 1.05)
            })
            .collect();
        let speakers = spots
            .into_iter()
            .map(|(at, sub)| Speaker {
                at,
                gain: 10.0_f64.powf(rng.uniform(-3.0, 3.0) / 20.0),
                low_hz: if sub {
                    rng.uniform(24.0, 35.0)
                } else {
                    rng.uniform(45.0, 95.0)
                },
                high_hz: if sub { 130.0 } else { 40_000.0 },
            })
            .collect();
        Room {
            size,
            modes,
            speakers,
            seats,
            seed,
        }
    }

    /// Gives every speaker the same second-order roll-off, 10 dB down at `hz` in the open.
    pub fn with_roll_off(mut self, hz: f64) -> Self {
        for speaker in &mut self.speakers {
            speaker.low_hz = hz / 0.552;
        }
        self
    }

    /// Positions around one seat, `spread` metres apart from it.
    pub fn spots(&self, seat: usize, count: usize, spread: f64, seed: u64) -> Vec<Point> {
        let mut rng = Rng::new(seed ^ (self.seed << 20) ^ ((seat as u64) << 40) | 1);
        (0..10).for_each(|_| {
            rng.normal();
        });
        (0..count)
            .map(|_| {
                let seat = self.seats[seat];
                [0, 1, 2].map(|axis| {
                    let reach = if axis == 2 { 0.4 * spread } else { spread };
                    (seat[axis] + rng.uniform(-reach, reach)).clamp(0.1, self.size[axis] - 0.1)
                })
            })
            .collect()
    }

    pub fn seats(&self) -> usize {
        self.seats.len()
    }

    /// True impulse responses of every speaker at one position.
    pub fn responses(&self, at: Point) -> Responses {
        let mut planner = FftPlanner::new();
        let forward = planner.plan_fft_forward(FFT);
        let inverse = planner.plan_fft_inverse(FFT);
        let bin_hz = RATE / FFT as f64;
        let impulses = self
            .speakers
            .iter()
            .enumerate()
            .map(|(index, speaker)| {
                let distance = (0..3)
                    .map(|axis| (speaker.at[axis] - at[axis]).powi(2))
                    .sum::<f64>()
                    .sqrt()
                    .max(0.3);
                let shapes: Vec<(f64, &Mode)> = self
                    .modes
                    .iter()
                    .map(|mode| {
                        let shape = (0..3)
                            .map(|axis| {
                                let k = PI * mode.order[axis] / self.size[axis];
                                (k * speaker.at[axis] + mode.shift[axis]).cos()
                                    * (k * at[axis] + mode.shift[axis]).cos()
                            })
                            .product::<f64>();
                        (shape * mode.norm, mode)
                    })
                    .collect();

                // Above the modes: the direct sound and a decaying noise tail.
                let mut rng = Rng::new(
                    self.seed * 31 + index as u64 * 7 + (at[0] * 1e4) as u64 + (at[1] * 1e7) as u64,
                );
                let mut late = vec![Complex64::default(); FFT];
                let arrival = distance / SOUND * RATE;
                late[arrival as usize].re = 1.0 / distance;
                let tail = arrival as usize + 100..FFT / 3;
                for (n, slot) in tail.clone().zip(&mut late[tail]) {
                    let t = n as f64 / RATE;
                    slot.re = 0.02 * rng.normal() * (-6.91 * t / 0.35).exp();
                }
                forward.process(&mut late);

                let mut spectrum = vec![Complex64::default(); FFT];
                for bin in 1..FFT / 2 {
                    let hz = bin as f64 * bin_hz;
                    let k = 2.0 * PI * hz / SOUND;
                    let blend = ((hz - 450.0) / 150.0).clamp(0.0, 1.0);
                    let mut value = late[bin] * blend;
                    if blend < 1.0 {
                        let modal: Complex64 = shapes
                            .iter()
                            .map(|(shape, mode)| {
                                shape
                                    / Complex64::new(
                                        mode.wavenumber.powi(2) - k * k,
                                        2.0 * k * mode.damping,
                                    )
                            })
                            .sum();
                        value += modal * (1.0 - blend);
                    }
                    let high_pass = {
                        let s = Complex64::new(0.0, hz / speaker.low_hz);
                        s * s / (s * s + s * 1.2 + 1.0)
                    };
                    let low_pass = {
                        let s = Complex64::new(0.0, hz / speaker.high_hz);
                        let once = 1.0 / (s * s + s * std::f64::consts::SQRT_2 + 1.0);
                        once * once
                    };
                    spectrum[bin] = value * high_pass * low_pass * speaker.gain;
                    spectrum[FFT - bin] = spectrum[bin].conj();
                }
                inverse.process(&mut spectrum);
                spectrum[..36_000]
                    .iter()
                    .map(|x| (x.re / FFT as f64) as f32)
                    .collect()
            })
            .collect();
        Responses { impulses }
    }
}

pub struct Phone {
    /// Where in the period the recording starts, 0..1.
    pub start: f64,
    pub seconds: f64,
    /// How much faster the phone's clock runs than the TV's, in parts per million.
    pub drift_ppm: f64,
    /// Bass-heavy room noise relative to the sweeps.
    pub noise_db: f64,
    pub gain: f64,
    /// Leaves one speaker silent.
    pub mute: Option<usize>,
    pub seed: u64,
}

impl Default for Phone {
    fn default() -> Self {
        Phone {
            start: 0.37,
            seconds: 0.0,
            drift_ppm: 40.0,
            noise_db: -45.0,
            gain: 0.5,
            mute: None,
            seed: 1,
        }
    }
}

fn cyclic_convolution(signal: &[f32], impulse: &[f32]) -> Vec<f64> {
    let size = (signal.len() + impulse.len()).next_power_of_two();
    let mut planner = FftPlanner::new();
    let forward = planner.plan_fft_forward(size);
    let spectrum = |x: &[f32]| {
        let mut buffer: Vec<Complex64> = x.iter().map(|x| Complex64::from(f64::from(*x))).collect();
        buffer.resize(size, Complex64::default());
        forward.process(&mut buffer);
        buffer
    };
    let mut product: Vec<Complex64> = spectrum(signal)
        .iter()
        .zip(spectrum(impulse))
        .map(|(a, b)| a * b / size as f64)
        .collect();
    planner.plan_fft_inverse(size).process(&mut product);
    let mut out = vec![0.0; signal.len()];
    for (n, x) in product.iter().enumerate() {
        out[n % signal.len()] += x.re;
    }
    out
}

/// What a phone at one spot records while the programme loops.
pub fn record(layout: Layout, responses: &Responses, phone: &Phone) -> Vec<f32> {
    let channels = period(layout);
    let len = channels[0].len();
    let mut heard = vec![0.0; len];
    for (index, (channel, impulse)) in channels.iter().zip(&responses.impulses).enumerate() {
        if phone.mute != Some(index) {
            for (sum, x) in heard.iter_mut().zip(cyclic_convolution(channel, impulse)) {
                *sum += x;
            }
        }
    }
    let level = (heard.iter().map(|x| x * x).sum::<f64>() / len as f64).sqrt();
    let noise = level * 10.0_f64.powf(phone.noise_db / 20.0);
    let mut rng = Rng::new(phone.seed + 77);
    let mut rumble = 0.0;
    let seconds = if phone.seconds > 0.0 {
        phone.seconds
    } else {
        room_correction::record_seconds(layout)
    };
    let pace = 1.0 / (1.0 + phone.drift_ppm * 1e-6);
    (0..(seconds * RATE) as usize)
        .map(|n| {
            let at = phone.start * len as f64 + n as f64 * pace;
            let base = at.floor();
            let x = at - base;
            let y = |k: i64| heard[(base as i64 + k).rem_euclid(len as i64) as usize];
            let (a, b, c, d) = (y(-1), y(0), y(1), y(2));
            let value = b + 0.5
                * x
                * (c - a + x * (2.0 * a - 5.0 * b + 4.0 * c - d + x * (3.0 * (b - c) + d - a)));
            rumble = 0.995 * rumble + 0.1 * rng.normal();
            ((value + noise * 0.7 * (rumble + rng.normal())) * phone.gain) as f32
        })
        .collect()
}
