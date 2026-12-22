//! The replay engine driven directly: no sockets, no sleeping, so loop seams,
//! faults and determinism are checked over many loops in milliseconds.

use std::sync::Arc;

use softtuner::fault::{Clock, Fault, FaultPlan, Kind, Resume};
use softtuner::media::Media;
use softtuner::replay::{Replay, ReplayArgs, Step};
use softtuner::synth::{self, AUDIO_PID, Spec, VIDEO_PID};
use softtuner::ts::{self, PACKET};

const TICKS: u64 = 27_000_000;
const FRAME: f64 = 3003.0 / 90e3;

struct Fixture {
    media: Arc<Media>,
    spec: Spec,
    _dir: tempfile::TempDir,
}

fn fixture() -> Fixture {
    let spec = Spec::default();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("synth.ts");
    std::fs::write(&path, synth::build(&spec)).unwrap();
    Fixture {
        media: Arc::new(Media::open(&path).unwrap()),
        spec,
        _dir: dir,
    }
}

fn replay(f: &Fixture, plan: FaultPlan, broadcast_ticks: u64, tuner_secs: f64) -> Replay {
    plan.validate().unwrap();
    Replay::new(ReplayArgs {
        media: f.media.clone(),
        plan: Arc::new(plan),
        channel: 0,
        guide_number: "5.1",
        tuner_secs,
        broadcast_ticks,
        timestamp_offset: 0.0,
    })
}

#[derive(Default)]
struct Run {
    data: Vec<u8>,
    /// (when due, bytes) per send.
    sends: Vec<(u64, usize)>,
    silences: Vec<(u64, u64, Kind)>,
    dropped: u32,
    degraded_sends: usize,
}

/// Everything the engine would send in the connection's first `secs`.
fn run(r: &mut Replay, secs: f64) -> Run {
    let mut out = Run::default();
    loop {
        match r.next_step().unwrap() {
            Step::Send {
                at,
                data,
                dropped,
                degraded,
                ..
            } => {
                if at as f64 / TICKS as f64 >= secs {
                    return out;
                }
                assert!(data.len() <= 7 * PACKET && data.len() % PACKET == 0);
                out.sends.push((at, data.len()));
                out.data.extend_from_slice(&data);
                out.dropped += dropped;
                out.degraded_sends += usize::from(degraded);
            }
            Step::Silence { from, until, fault } => {
                out.silences.push((from, until, fault));
                if until as f64 / TICKS as f64 >= secs {
                    return out;
                }
            }
        }
    }
}

fn plan(seed: u64, faults: Vec<Fault>) -> FaultPlan {
    FaultPlan { seed, faults }
}

fn fault(kind: Kind, at: f64, set: impl FnOnce(&mut Fault)) -> Fault {
    let mut f = Fault::new(kind, at);
    f.clock = Clock::Stream;
    set(&mut f);
    f
}

#[test]
fn the_index_finds_the_loop_length_from_the_frames() {
    let f = fixture();
    let info = &f.media.info;
    assert_eq!(f.media.d90, f.spec.duration_90k());
    assert_eq!(info.duration_from, "video_pts");
    assert_eq!((info.pcr_pid, info.video_pid), (VIDEO_PID, Some(VIDEO_PID)));
    assert!(info.retimed_ms < 2.0, "{}", info.retimed_ms);
    assert!((info.bitrate as f64 - 1e6).abs() < 2e4, "{}", info.bitrate);
}

#[test]
fn timestamps_and_counters_run_on_across_fifty_loops() {
    let f = fixture();
    let out = run(
        &mut replay(&f, FaultPlan::default(), 0, 0.0),
        50.0 * f.spec.duration_secs(),
    );
    let r = ts::analyze(&out.data);
    assert_eq!((r.sync_errors, r.cc_errors), (0, 0));
    // The PCR never steps back and never leaps: the seam looks like any other gap.
    assert!(r.min_pcr_step() > 0.0, "{}", r.min_pcr_step());
    assert!(r.max_pcr_step() < 0.06, "{}", r.max_pcr_step());
    // Every picture is exactly one frame after the one before, seams included.
    let video = &r.pts_steps[&VIDEO_PID];
    assert_eq!(video.len(), 50 * 30 - 1);
    assert!(video.iter().all(|d| (d - FRAME).abs() < 1e-9));
    // The audio does not fill the loop exactly (31.28 frames), so its seam step
    // differs from 32 ms by less than a frame, and only there.
    let audio = &r.pts_steps[&AUDIO_PID];
    assert_eq!(
        audio.iter().filter(|d| (*d - 0.032).abs() > 1e-9).count(),
        49
    );
    assert!(audio.iter().all(|d| *d > 0.0 && *d < 0.064));
    // The pictures themselves just go round.
    let frames = synth::frame_indices(&out.data);
    assert!(frames.windows(2).all(|w| w[1] == (w[0] + 1) % 30));
    // Paced from the PCR: sends are spread over the whole run at the mux rate.
    assert!(out.sends.windows(2).all(|w| w[1].0 >= w[0].0));
    let rate = out.data.len() as f64 * 8.0 / (50.0 * f.spec.duration_secs());
    assert!((rate - 1e6).abs() < 2e4, "{rate}");
    assert!(out.sends.iter().all(|(_, n)| *n <= 1316));
}

#[test]
fn a_viewer_joins_at_now_not_at_the_start_of_the_file() {
    let f = fixture();
    // 7.41 loops into the broadcast: frame 12 of 30 is on air.
    let b0 = (7.41 * f.spec.duration_secs() * TICKS as f64) as u64;
    let out = run(&mut replay(&f, FaultPlan::default(), b0, 0.0), 0.5);
    assert_eq!(
        out.sends[0].0 / (TICKS / 100),
        0,
        "the first packet is due at once"
    );
    let frames = synth::frame_indices(&out.data);
    assert_eq!(
        frames[0], 13,
        "the next frame to start after 0.41 of a 30-frame loop"
    );
    let first = ts::pid(&out.data[..PACKET]);
    assert!(
        !(first == VIDEO_PID && ts::pusi(&out.data[..PACKET])),
        "the join is wherever the mux is, not at a frame start"
    );
    // Two viewers of the same broadcast see the same timestamps for the same picture.
    let later = run(
        &mut replay(&f, FaultPlan::default(), b0 + TICKS / 10, 0.0),
        0.4,
    );
    let stamp = |data: &[u8], frame: u32| {
        data.chunks_exact(PACKET)
            .find(|p| synth::frame_index(p) == Some(frame))
            .and_then(ts::pts)
            .unwrap()
    };
    assert_eq!(stamp(&out.data, 20), stamp(&later.data, 20));
    // Loop 7's timestamps are the file's plus seven loop lengths.
    let original = stamp(&synth::build(&f.spec), 20);
    assert_eq!(stamp(&out.data, 20), original + 7 * f.spec.duration_90k());
}

#[test]
fn timestamps_wrap_at_33_bits_without_a_break() {
    let f = fixture();
    // Park the stream two seconds below the wrap.
    let first_pts = f.spec.first_pcr / 300;
    let offset = (ts::WRAP_90K - first_pts) as f64 / 90e3 - 2.0;
    let mut r = Replay::new(ReplayArgs {
        media: f.media.clone(),
        plan: Arc::new(FaultPlan::default()),
        channel: 0,
        guide_number: "5.1",
        tuner_secs: 0.0,
        broadcast_ticks: 0,
        timestamp_offset: offset,
    });
    let out = run(&mut r, 5.0);
    let pts: Vec<u64> = out
        .data
        .chunks_exact(PACKET)
        .filter(|p| ts::pid(p) == VIDEO_PID)
        .filter_map(ts::pts)
        .collect();
    assert!(pts.windows(2).any(|w| w[1] < w[0]), "the raw value wrapped");
    let r = ts::analyze(&out.data);
    assert!(
        r.pts_steps[&VIDEO_PID]
            .iter()
            .all(|d| (d - FRAME).abs() < 1e-9)
    );
    assert!(r.min_pcr_step() > 0.0 && r.max_pcr_step() < 0.06);
}

#[test]
fn packet_loss_drops_the_asked_share_inside_its_window_only() {
    let f = fixture();
    let loss = fault(Kind::PacketLoss, 1.0, |x| {
        x.duration = Some(2.0);
        x.fraction = Some(0.1);
    });
    let clean = run(&mut replay(&f, FaultPlan::default(), 0, 0.0), 4.0);
    let out = run(&mut replay(&f, plan(1, vec![loss]), 0, 0.0), 4.0);
    let total = clean.data.len() / PACKET;
    let in_window = total / 2;
    assert_eq!(out.data.len() / PACKET + out.dropped as usize, total);
    let share = f64::from(out.dropped) / in_window as f64;
    assert!((0.07..0.13).contains(&share), "{share}");
    assert!(
        ts::analyze(&out.data).cc_errors > 20,
        "loss shows as continuity breaks"
    );
    // Before the window the stream is byte-identical to a clean one.
    let before: usize = out
        .sends
        .iter()
        .filter(|(at, _)| *at < TICKS)
        .map(|(_, n)| n)
        .sum();
    assert_eq!(out.data[..before], clean.data[..before]);
    assert_eq!(ts::analyze(&out.data[..before]).cc_errors, 0);
    let degraded: Vec<bool> = out
        .sends
        .iter()
        .map(|(at, _)| (TICKS..3 * TICKS).contains(at))
        .collect();
    assert_eq!(out.degraded_sends, degraded.iter().filter(|d| **d).count());
}

#[test]
fn a_burst_takes_out_a_run_of_packets() {
    let f = fixture();
    let loss = fault(Kind::PacketLoss, 0.0, |x| {
        x.fraction = Some(0.05);
        x.burst = Some(40);
    });
    let out = run(&mut replay(&f, plan(9, vec![loss]), 0, 0.0), 6.0);
    assert!(out.dropped >= 80);
    // 40 packets in a row are several whole writes: some sends vanish entirely.
    assert!(out.sends.iter().any(|(_, n)| *n == 0));
}

#[test]
fn the_same_seed_gives_the_same_bytes_and_another_seed_does_not() {
    let f = fixture();
    let faults = || {
        vec![
            fault(Kind::PacketLoss, 0.2, |x| {
                x.duration = Some(1.5);
                x.fraction = Some(0.05);
                x.burst = Some(3);
            }),
            fault(Kind::Stall, 2.0, |x| x.duration = Some(0.5)),
            fault(Kind::ClockJump, 3.0, |x| x.seconds = Some(-4.0)),
        ]
    };
    let a = run(&mut replay(&f, plan(42, faults()), 0, 0.0), 4.0);
    let b = run(&mut replay(&f, plan(42, faults()), 0, 0.0), 4.0);
    assert_eq!(a.data, b.data);
    assert_eq!((&a.sends, &a.silences), (&b.sends, &b.silences));
    let c = run(&mut replay(&f, plan(43, faults()), 0, 0.0), 4.0);
    assert_ne!(a.data, c.data);
    assert_eq!(a.silences, c.silences, "only the loss pattern is seeded");
}

#[test]
fn a_stall_goes_silent_then_resumes_at_now_or_where_it_stopped() {
    let f = fixture();
    let stall = |resume| {
        fault(Kind::Stall, 1.0, move |x| {
            x.duration = Some(1.5);
            x.resume = Some(resume);
        })
    };
    // skip: the broadcast moved on, so the PCR leaps by the length of the stall.
    let out = run(
        &mut replay(&f, plan(0, vec![stall(Resume::Skip)]), 0, 0.0),
        4.0,
    );
    assert_eq!(out.silences.len(), 1);
    let (from, until, kind) = out.silences[0];
    assert_eq!(kind, Kind::Stall);
    assert!((from as f64 / 27e6 - 1.0).abs() < 0.02 && (until as f64 / 27e6 - 2.5).abs() < 0.001);
    assert!(
        !out.sends.iter().any(|(at, _)| (from..until).contains(at)),
        "nothing is due inside it"
    );
    let r = ts::analyze(&out.data);
    assert_eq!(r.pcr_steps.iter().filter(|d| **d > 0.1).count(), 1);
    assert!(
        (r.max_pcr_step() - 1.5).abs() < 0.07,
        "{}",
        r.max_pcr_step()
    );

    // continue: the same pictures arrive, 1.5 s late; the stream itself is unbroken.
    let out = run(
        &mut replay(&f, plan(0, vec![stall(Resume::Continue)]), 0, 0.0),
        4.0,
    );
    assert_eq!(out.silences.len(), 1);
    let r = ts::analyze(&out.data);
    assert_eq!(r.cc_errors, 0);
    assert!(r.max_pcr_step() < 0.06);
    let gap = out.sends.windows(2).map(|w| w[1].0 - w[0].0).max().unwrap();
    assert!((gap as f64 / 27e6 - 1.5).abs() < 0.02);
    assert!(
        (r.pcr_span - 2.5).abs() < 0.05,
        "4 s of wall clock carried 2.5 s of stream"
    );
}

#[test]
fn a_clock_jump_moves_every_timestamp_and_nothing_else() {
    let f = fixture();
    for seconds in [7.0, -3.0] {
        let jump = fault(Kind::ClockJump, 1.0, |x| x.seconds = Some(seconds));
        let clean = run(&mut replay(&f, FaultPlan::default(), 0, 0.0), 2.0);
        let out = run(&mut replay(&f, plan(0, vec![jump]), 0, 0.0), 2.0);
        let r = ts::analyze(&out.data);
        assert_eq!(r.cc_errors, 0, "the packets are all there");
        assert_eq!(out.data.len(), clean.data.len());
        let odd: Vec<f64> = r
            .pcr_steps
            .iter()
            .copied()
            .filter(|d| !(0.0..0.06).contains(d))
            .collect();
        assert_eq!(odd.len(), 1);
        assert!((odd[0] - seconds).abs() < 0.05, "{odd:?}");
        let video: Vec<f64> = r.pts_steps[&VIDEO_PID]
            .iter()
            .copied()
            .filter(|d| (d - FRAME).abs() > 1e-9)
            .collect();
        assert_eq!(video.len(), 1);
        assert!(
            (video[0] - (seconds + FRAME)).abs() < 1e-6,
            "PTS and PCR jump together: {video:?}"
        );
        assert_eq!(
            synth::frame_indices(&out.data),
            synth::frame_indices(&clean.data)
        );
    }
}

#[test]
fn tuner_clock_faults_land_relative_to_when_the_viewer_joined() {
    let f = fixture();
    let mut stall = Fault::new(Kind::Stall, 10.0);
    stall.duration = Some(1.0);
    let mut jump = Fault::new(Kind::ClockJump, 5.0);
    jump.seconds = Some(100.0);
    let p = plan(0, vec![stall, jump]);
    // Joined 9.5 s after the tuner started: the stall is 0.5 s away, the jump is history.
    let out = run(&mut replay(&f, p.clone(), 0, 9.5), 2.0);
    let (from, until, _) = out.silences[0];
    assert!((from as f64 / 27e6 - 0.5).abs() < 0.02 && (until as f64 / 27e6 - 1.5).abs() < 0.001);
    let first_pcr = out.data.chunks_exact(PACKET).find_map(ts::pcr).unwrap();
    assert!(
        first_pcr >= f.spec.first_pcr + 100 * TICKS,
        "a jump before the join is already in force"
    );
    // Joined mid-stall: silent until it ends.
    let out = run(&mut replay(&f, p.clone(), 0, 10.4), 1.0);
    assert_eq!(out.silences[0].0, 0);
    assert!((out.silences[0].1 as f64 / 27e6 - 0.6).abs() < 0.001);
    // Joined after it: untouched.
    assert!(run(&mut replay(&f, p, 0, 11.5), 1.0).silences.is_empty());
    // A fault for another channel is not this channel's business.
    let mut other = Fault::new(Kind::Stall, 0.0);
    other.duration = Some(5.0);
    other.channel = Some("9.9".into());
    assert!(
        run(&mut replay(&f, plan(0, vec![other]), 0, 0.0), 1.0)
            .silences
            .is_empty()
    );
}

#[test]
fn slow_lock_is_silence_first_then_the_broadcast_as_it_is_by_then() {
    let f = fixture();
    let lock = fault(Kind::SlowLock, 0.0, |x| x.delay_ms = Some(700));
    let mut r = replay(&f, plan(0, vec![lock]), 0, 0.0);
    assert_eq!(
        r.lock_delay(),
        Some((std::time::Duration::from_millis(700), false))
    );
    let out = run(&mut r, 1.5);
    assert_eq!(out.silences, [(0, 700 * 27_000, Kind::SlowLock)]);
    assert!(out.sends[0].0 >= 700 * 27_000 && out.sends[0].0 < 720 * 27_000);
    assert_eq!(
        synth::frame_indices(&out.data)[0],
        21,
        "0.7 s into a 30-frame second"
    );

    // On the tuner clock it applies to connects inside its window only.
    let mut windowed = Fault::new(Kind::SlowLock, 5.0);
    windowed.delay_ms = Some(300);
    windowed.duration = Some(2.0);
    let p = plan(0, vec![windowed]);
    assert!(replay(&f, p.clone(), 0, 4.0).lock_delay().is_none());
    assert!(replay(&f, p.clone(), 0, 6.0).lock_delay().is_some());
    assert!(replay(&f, p, 0, 7.5).lock_delay().is_none());
}

#[test]
fn a_file_whose_mux_outlasts_its_frames_is_squeezed_not_cut() {
    // 30 frames of video in a mux that keeps going (nulls) for 50 ms more.
    let spec = Spec::default();
    let mut data = synth::build(&spec);
    let total = data.len() / PACKET + 33;
    let null = {
        let mut p = [0xFFu8; PACKET];
        p[..4].copy_from_slice(&[0x47, 0x1F, 0xFF, 0x10]);
        p
    };
    for _ in 0..33 {
        data.extend_from_slice(&null);
    }
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("long.ts");
    std::fs::write(&path, &data).unwrap();
    let media = Arc::new(Media::open(&path).unwrap());
    assert_eq!(
        media.d90,
        spec.duration_90k(),
        "the loop is still a whole number of frames"
    );
    assert_eq!(media.len(), total, "every packet is kept");
    assert!(
        (45.0..55.0).contains(&media.info.retimed_ms),
        "{}",
        media.info.retimed_ms
    );
    let f = Fixture {
        media,
        spec,
        _dir: dir,
    };
    let out = run(
        &mut replay(&f, FaultPlan::default(), 0, 0.0),
        10.0 * f.spec.duration_secs(),
    );
    assert_eq!(out.data.len() / PACKET, 10 * total);
    let r = ts::analyze(&out.data);
    assert_eq!(r.cc_errors, 0);
    assert!(
        r.min_pcr_step() > 0.0 && r.max_pcr_step() < 0.1,
        "the PCR still only goes forward"
    );
    assert!(
        r.pts_steps[&VIDEO_PID]
            .iter()
            .all(|d| (d - FRAME).abs() < 1e-9)
    );
    assert!((r.pcr_span - 10.0 * f.spec.duration_secs()).abs() < 0.1);

    // A mux far longer than its pictures loops on its own clock instead.
    for _ in 0..100 {
        data.extend_from_slice(&null);
    }
    std::fs::write(&path, &data).unwrap();
    let media = Media::open(&path).unwrap();
    assert_eq!(media.info.duration_from, "pcr");
    assert!(
        (media.info.duration_secs - 1.2).abs() < 0.01,
        "{}",
        media.info.duration_secs
    );

    // Not a transport stream, and a stream with no clock, are refused with a reason.
    std::fs::write(&path, b"hello, this is not video").unwrap();
    assert!(
        Media::open(&path)
            .err()
            .unwrap()
            .contains("not an MPEG transport stream")
    );
    std::fs::write(&path, null.repeat(50)).unwrap();
    assert!(
        Media::open(&path)
            .err()
            .unwrap()
            .contains("fewer than two PCRs")
    );
}
