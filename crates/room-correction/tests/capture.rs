mod support;

use room_correction::{Layout, Problem, Responses, analyze_capture, period_samples};
use rustfft::{FftPlanner, num_complex::Complex64};
use support::{Phone, Room, record};

/// Complex bass spectrum per channel, 30 to 300 Hz.
fn bass(responses: &Responses) -> Vec<Vec<Complex64>> {
    let size = 1 << 16;
    let fft = FftPlanner::new().plan_fft_forward(size);
    responses
        .impulses
        .iter()
        .map(|impulse| {
            let mut x: Vec<Complex64> = impulse
                .iter()
                .map(|x| Complex64::from(f64::from(*x)))
                .collect();
            x.resize(size, Complex64::default());
            fft.process(&mut x);
            x[41..410].to_vec()
        })
        .collect()
}

/// Error relative to the truth in dB once one shared delay and gain are taken out, which only
/// works if all speakers came out on one clock.
fn error_db(truth: &Responses, found: &Responses) -> Vec<f64> {
    let (truth, found) = (bass(truth), bass(found));
    let aligned = |delay: f64| -> (Complex64, f64) {
        let turn =
            |bin: usize| Complex64::cis(-std::f64::consts::TAU * bin as f64 * delay / 65_536.0);
        let mut cross = Complex64::default();
        let mut power = 0.0;
        for (t, f) in truth.iter().zip(&found) {
            for (n, (t, f)) in t.iter().zip(f).enumerate() {
                cross += (t * turn(n + 41)).conj() * f;
                power += t.norm_sqr();
            }
        }
        (cross / power, cross.re)
    };
    let best = |from: f64, step: f64, count: i32| {
        (0..count)
            .map(|n| from + f64::from(n) * step)
            .max_by(|a, b| aligned(*a).1.total_cmp(&aligned(*b).1))
            .unwrap()
    };
    let coarse = best(-2_000.0, 20.0, 201);
    let delay = best(coarse - 20.0, 0.1, 401);
    let gain = aligned(delay).0.re;
    truth
        .iter()
        .zip(&found)
        .map(|(t, f)| {
            let mut wrong = 0.0;
            let mut power = 0.0;
            for (n, (t, f)) in t.iter().zip(f).enumerate() {
                let turn =
                    Complex64::cis(-std::f64::consts::TAU * (n + 41) as f64 * delay / 65_536.0);
                wrong += (f - t * turn * gain).norm_sqr();
                power += (t * gain).norm_sqr();
            }
            10.0 * (wrong / power).log10()
        })
        .collect()
}

fn scene(layout: Layout, seed: u64) -> Responses {
    let room = Room::random(layout, 1, seed);
    let at = room.spots(0, 1, 0.3, 5)[0];
    room.responses(at)
}

#[test]
fn recovers_every_speaker_on_one_clock_from_any_start() {
    for (n, layout) in Layout::ALL.into_iter().enumerate() {
        let truth = scene(layout, 11 + n as u64);
        let scenes: &[(f64, f64)] = match layout {
            Layout::Stereo => &[(0.0, 0.0), (0.13, 150.0), (0.55, -200.0), (0.93, 60.0)],
            _ => &[(0.13, 150.0), (0.55, -200.0)],
        };
        for &(start, drift_ppm) in scenes {
            let phone = Phone {
                start,
                drift_ppm,
                noise_db: -60.0,
                ..Phone::default()
            };
            let capture = analyze_capture(layout, &record(layout, &truth, &phone));
            assert_eq!(
                capture.problem, None,
                "{layout} from {start}: {:?}",
                capture.speakers
            );
            let errors = error_db(&truth, &capture.responses.unwrap());
            assert!(
                errors.iter().all(|e| *e < -28.0),
                "{layout} from {start} at {drift_ppm} ppm: {errors:.1?}"
            );
        }
    }
}

#[test]
fn accepts_the_shortest_recording_the_contract_allows() {
    let truth = scene(Layout::Stereo, 3);
    for start in 0..6 {
        let phone = Phone {
            start: f64::from(start) / 6.0,
            seconds: 1.25 * period_samples(Layout::Stereo) as f64 / 48_000.0,
            ..Phone::default()
        };
        let capture = analyze_capture(Layout::Stereo, &record(Layout::Stereo, &truth, &phone));
        assert_eq!(capture.problem, None, "start {start}");
    }
}

#[test]
fn names_what_is_wrong_with_a_recording() {
    let layout = Layout::Surround51;
    let truth = scene(layout, 4);
    let problem = |phone: Phone| analyze_capture(layout, &record(layout, &truth, &phone)).problem;

    for channel in [0, 3, 5] {
        assert_eq!(
            problem(Phone {
                mute: Some(channel),
                ..Phone::default()
            }),
            Some(Problem::MissingSpeaker),
            "channel {channel}"
        );
    }
    assert_eq!(
        problem(Phone {
            seconds: 20.0,
            ..Phone::default()
        }),
        Some(Problem::TooShort)
    );
    assert!(matches!(
        problem(Phone {
            noise_db: 12.0,
            ..Phone::default()
        }),
        Some(Problem::TooQuiet | Problem::NoTestSound)
    ));
    assert_eq!(
        problem(Phone {
            noise_db: 60.0,
            gain: 1e-3,
            ..Phone::default()
        }),
        Some(Problem::NoTestSound)
    );
    assert_eq!(
        analyze_capture(layout, &vec![0.0; 2_500_000]).problem,
        Some(Problem::TooQuiet)
    );

    let mut loud = record(layout, &truth, &Phone::default());
    let peak = loud.iter().fold(0.0_f32, |peak, x| peak.max(x.abs()));
    for x in &mut loud {
        *x = (*x / peak * 2.0).clamp(-1.0, 1.0);
    }
    assert_eq!(
        analyze_capture(layout, &loud).problem,
        Some(Problem::Clipped)
    );
}
