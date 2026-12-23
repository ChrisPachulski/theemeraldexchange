mod support;

use room_correction::{Layout, Measurement, analyze_capture, solve};
use rustfft::{FftPlanner, num_complex::Complex64};
use support::{Phone, Room, record};

const BIN_HZ: f64 = 48_000.0 / 65_536.0;

/// Gain into each speaker with all inputs playing the same, in dB over its level at 5 kHz.
fn gains_db(filters: &room_correction::FilterMatrix) -> Vec<Vec<f64>> {
    let fft = FftPlanner::new().plan_fft_forward(65_536);
    let spectrum = |input: usize, output: usize| -> Vec<f64> {
        let mut x: Vec<Complex64> = filters
            .filter(input, output)
            .iter()
            .map(|x| Complex64::from(f64::from(*x)))
            .collect();
        x.resize(65_536, Complex64::default());
        fft.process(&mut x);
        x.iter().map(|x| x.norm()).collect()
    };
    (0..filters.outputs)
        .map(|output| {
            let level = spectrum(output, output)[(5_000.0 / BIN_HZ) as usize];
            let all: Vec<Vec<f64>> = (0..filters.inputs).map(|i| spectrum(i, output)).collect();
            (0..32_768)
                .map(|bin| 20.0 * (all.iter().map(|x| x[bin]).sum::<f64>() / level).log10())
                .collect()
        })
        .collect()
}

#[test]
fn a_speaker_is_never_boosted_below_its_true_roll_off() {
    let layout = Layout::Stereo;
    let true_edge_hz = 70.0;
    let mut corrected = 0;
    for seed in [3, 8, 21] {
        let room = Room::random(layout, 2, seed).with_roll_off(true_edge_hz);
        let mut measurements = Vec::new();
        for seat in 0..2 {
            for (spot, at) in room.spots(seat, 2, 0.25, 5).into_iter().enumerate() {
                let n = (seat * 2 + spot) as u64;
                let phone = Phone {
                    start: 0.21 * (n + 1) as f64,
                    drift_ppm: 35.0 * n as f64 - 60.0,
                    seed: n + 1,
                    ..Phone::default()
                };
                let capture = analyze_capture(layout, &record(layout, &room.responses(at), &phone));
                assert_eq!(capture.problem, None);
                measurements.push(Measurement {
                    seat: seat as u32 + 1,
                    spot: spot as u32 + 1,
                    responses: capture.responses.unwrap(),
                });
            }
        }
        let solution = solve(layout, &measurements).unwrap();
        corrected += u32::from(solution.report.corrects);
        for (speaker, gains) in gains_db(&solution.filters).iter().enumerate() {
            let worst = gains[1..(true_edge_hz / BIN_HZ) as usize]
                .iter()
                .copied()
                .fold(f64::NEG_INFINITY, f64::max);
            assert!(worst <= 0.2, "room {seed} speaker {speaker}: {worst:.2} dB");
        }
    }
    assert!(
        corrected > 0,
        "nothing was corrected, so nothing was tested"
    );
}

/// The other answer, for speakers without deep bass, is tested where captures are served. These
/// simulated rooms are airtight, which lifts the lowest bass of any speaker far more than real
/// ones do.
#[test]
fn deep_bass_is_never_written_off_from_one_recording() {
    let layout = Layout::Stereo;
    for seed in 1..=8 {
        let room = Room::random(layout, 1, seed).with_roll_off(28.0);
        let at = room.spots(0, 1, 0.5, 9)[0];
        let heard = record(layout, &room.responses(at), &Phone::default());
        let capture = analyze_capture(layout, &heard);
        assert_eq!(capture.problem, None);
        assert!(
            !capture.little_to_gain,
            "room {seed}: {:?}",
            capture.speakers
        );
    }
}
