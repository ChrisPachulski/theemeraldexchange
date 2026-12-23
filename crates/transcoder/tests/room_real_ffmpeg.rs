//! Room correction through a REAL ffmpeg: the argv the service runs, decoded
//! again and measured. Gated and skipped like `real_ffmpeg.rs`; the numbers
//! print with `--nocapture`.

#![cfg(feature = "requires-ffmpeg")]

use std::f64::consts::TAU;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;

use media_core::room::{
    FilterMatrix, FirProbe, Layout, PlayableRoom, RoomMatrix, aac_kbps, float_wav,
};
use transcoder::args::{HwEncoder, ffmpeg_args};
use transcoder::plan::{AudioOp, SegmentFormat, SubtitleOp, TranscodePlan, VideoOp};

const RATE: usize = 48_000;

fn ffmpeg_bin() -> String {
    std::env::var("TRANSCODER_FFMPEG_BIN").unwrap_or_else(|_| "ffmpeg".into())
}

fn ffprobe_bin() -> String {
    std::env::var("TRANSCODER_FFPROBE_BIN").unwrap_or_else(|_| "ffprobe".into())
}

fn have_ffmpeg() -> bool {
    let ok = [ffmpeg_bin(), ffprobe_bin()].iter().all(|bin| {
        Command::new(bin)
            .arg("-version")
            .output()
            .is_ok_and(|o| o.status.success())
    });
    if !ok {
        eprintln!("SKIP: ffmpeg/ffprobe not runnable");
    }
    ok
}

fn run(args: &[String]) -> Vec<u8> {
    run_with(&ffmpeg_bin(), args)
}

fn run_with(bin: &str, args: &[String]) -> Vec<u8> {
    let out = Command::new(bin).args(args).output().unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{args:?}\n{err}");
    out.stdout
}

fn strings(args: &[&str]) -> Vec<String> {
    args.iter().map(|s| s.to_string()).collect()
}

/// A film with a keyframe every 2 s and each of `tracks` (channels, samples)
/// as a lossless audio track.
fn film(dir: &Path, seconds: usize, tracks: &[(usize, Vec<f32>)]) -> String {
    let mut args = strings(&["-v", "error", "-y", "-f", "lavfi", "-i"]);
    args.push(format!("testsrc=size=160x120:rate=24:duration={seconds}"));
    for (i, (channels, samples)) in tracks.iter().enumerate() {
        let wav = dir.join(format!("track{i}.wav"));
        std::fs::write(&wav, float_wav(*channels, samples)).unwrap();
        args.extend(["-i".into(), wav.to_string_lossy().into_owned()]);
    }
    args.extend(strings(&["-map", "0:v"]));
    for i in 0..tracks.len() {
        args.extend(["-map".into(), format!("{}:a", i + 1)]);
    }
    args.extend(strings(&[
        "-c:v",
        "libx264",
        "-preset",
        "ultrafast",
        "-pix_fmt",
        "yuv420p",
        "-g",
        "48",
        "-c:a",
        "pcm_f32le",
    ]));
    let out = dir.join("film.mkv").to_string_lossy().into_owned();
    args.push(out.clone());
    run(&args);
    out
}

fn plan(audio: AudioOp, extra_audio: Vec<(usize, AudioOp)>) -> TranscodePlan {
    TranscodePlan::Transcode {
        video: VideoOp::Copy,
        audio,
        subtitle: SubtitleOp::None,
        segment_format: SegmentFormat::MpegTs,
        audio_index: 0,
        extra_audio,
        alt_audio: Vec::new(),
        reason: "test".into(),
    }
}

/// The filters, ready for the ffmpeg under test: its `afir` is measured first,
/// as the service does.
fn room(layout: Layout, m: &FilterMatrix) -> Arc<PlayableRoom> {
    let probe = FirProbe::new(ffmpeg_bin());
    let gain = tokio::runtime::Runtime::new()
        .unwrap()
        .block_on(probe.gain())
        .expect("this ffmpeg can play a correction");
    println!("{gain:?}");
    Arc::new(PlayableRoom::new(RoomMatrix::new(layout, m).unwrap(), gain))
}

fn corrected(room: &Arc<PlayableRoom>, source_channels: i64) -> AudioOp {
    AudioOp::RoomCorrected {
        source_channels,
        bitrate_kbps: aac_kbps(room.layout()),
        room: room.clone(),
    }
}

/// Run the plan as a session does; returns its playlist.
fn play(dir: &Path, name: &str, film: &str, plan: &TranscodePlan, start_secs: u64) -> String {
    let session = dir.join(name);
    std::fs::create_dir_all(&session).unwrap();
    if let Some(room) = plan.room() {
        std::fs::write(session.join("room.wav"), room.impulse_wav()).unwrap();
    }
    let session = session.to_string_lossy();
    run(&ffmpeg_args(
        plan,
        film,
        &session,
        start_secs,
        HwEncoder::Cpu,
    ));
    format!("{session}/index.m3u8")
}

/// Channels of audio track `track`, one vector each. The ffmpeg beside ffprobe
/// decodes, so one build can be judged by another.
fn decode(playlist: &str, track: usize, channels: usize) -> Vec<Vec<f64>> {
    let map = format!("0:a:{track}");
    let bin = ffprobe_bin().replace("ffprobe", "ffmpeg");
    let raw = run_with(
        &bin,
        &strings(&[
            "-v",
            "error",
            "-i",
            playlist,
            "-map",
            &map,
            "-c:a",
            "pcm_f32le",
            "-f",
            "f32le",
            "-",
        ]),
    );
    let all: Vec<f64> = raw
        .chunks_exact(4)
        .map(|b| f64::from(f32::from_le_bytes(b.try_into().unwrap())))
        .collect();
    assert_eq!(all.len() % channels, 0);
    (0..channels)
        .map(|c| all.iter().skip(c).step_by(channels).copied().collect())
        .collect()
}

fn probe(playlist: &str, stream: &str, entry: &str) -> f64 {
    let out = Command::new(ffprobe_bin())
        .args(["-v", "error", "-select_streams", stream])
        .args(["-show_entries", &format!("stream={entry}")])
        .args(["-of", "default=nk=1:nw=1", playlist])
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    text.lines()
        .next()
        .and_then(|l| l.trim().parse().ok())
        .unwrap_or_else(|| panic!("ffprobe {stream} {entry}: {text}"))
}

/// Amplitude of the tone at `hz` in a one-second window from `at` seconds.
fn tone(x: &[f64], hz: f64, at: usize) -> f64 {
    let (mut re, mut im) = (0.0, 0.0);
    for (n, s) in x[at * RATE..(at + 1) * RATE].iter().enumerate() {
        let (sin, cos) = (TAU * hz * n as f64 / RATE as f64).sin_cos();
        re += s * cos;
        im += s * sin;
    }
    2.0 * re.hypot(im) / RATE as f64
}

const TONES: [f64; 6] = [40.0, 55.0, 70.0, 85.0, 100.0, 113.0];

fn tones(channels: usize, seconds: usize) -> Vec<f32> {
    (0..seconds * RATE)
        .flat_map(|n| {
            (0..channels)
                .map(move |c| (0.1 * (TAU * TONES[c] * n as f64 / RATE as f64).sin()) as f32)
        })
        .collect()
}

fn db(x: f64) -> f64 {
    20.0 * x.max(1e-9).log10()
}

/// A filter that peaks `latency` samples in and differs for every pair.
fn known(layout: Layout, taps: usize, latency: usize) -> FilterMatrix {
    let n = layout.channels();
    let mut m = FilterMatrix::identity(n, taps);
    m.latency_samples = latency;
    m.data.fill(0.0);
    for i in 0..n {
        for o in 0..n {
            let at = (i * n + o) * taps;
            if i == o {
                m.data[at + latency] = 0.5 + 0.05 * i as f32;
            } else if (i + o) % 2 == 1 {
                // A slow pulse: bass from one channel in another speaker.
                for t in 0..960 {
                    let w = (std::f64::consts::PI * t as f64 / 960.0).sin() * 0.0002;
                    m.data[at + latency + t] = (w * (1.0 + i as f64)) as f32;
                }
            }
        }
    }
    m
}

fn response(filter: &[f32], hz: f64) -> f64 {
    let (mut re, mut im) = (0.0, 0.0);
    for (n, h) in filter.iter().enumerate() {
        let (sin, cos) = (TAU * hz * n as f64 / RATE as f64).sin_cos();
        re += f64::from(*h) * cos;
        im += f64::from(*h) * sin;
    }
    re.hypot(im)
}

#[test]
fn a_known_matrix_gives_its_response_in_every_speaker() {
    if !have_ffmpeg() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let film = film(tmp.path(), 6, &[(6, tones(6, 6))]);
    let m = known(Layout::Surround51, 4096, 1024);
    let room = room(Layout::Surround51, &m);
    let list = play(
        tmp.path(),
        "s",
        &film,
        &plan(corrected(&room, 6), Vec::new()),
        0,
    );
    let out = decode(&list, 0, 6);
    let mut worst: f64 = 0.0;
    for (i, hz) in TONES.into_iter().enumerate() {
        for (o, speaker) in out.iter().enumerate() {
            let want = db(response(m.filter(i, o), hz));
            let got = db(tone(speaker, hz, 3) / 0.1);
            if want > -40.0 {
                worst = worst.max((got - want).abs());
                assert!((got - want).abs() < 0.3, "{i}->{o}: {got:.2} for {want:.2}");
            } else {
                assert!(got < -40.0, "{i}->{o}: {got:.2} dB should be silent");
            }
        }
    }
    println!("known 6x6 matrix: worst level error {worst:.3} dB");
}

#[test]
fn an_identity_matrix_costs_no_more_than_the_codec() {
    if !have_ffmpeg() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    // Programme-like: decaying notes on every channel, over faint noise.
    let mut seed = 1u32;
    let mut noise = move || {
        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        f64::from(seed >> 8) / f64::from(1u32 << 24) - 0.5
    };
    let source: Vec<f32> = (0..8 * RATE)
        .flat_map(|n| (0..6).map(move |c| (n, c)))
        .map(|(n, c)| {
            let t = (n % (RATE / 2)) as f64 / RATE as f64;
            let hz = if c == 3 { 50.0 } else { 220.0 * (c + 1) as f64 };
            (0.2 * (-6.0 * t).exp() * (TAU * hz * t).sin() + 0.002 * noise()) as f32
        })
        .collect();
    let film = film(tmp.path(), 8, &[(6, source.clone())]);

    let mut m = FilterMatrix::identity(6, 2048);
    m.data.rotate_right(700);
    m.latency_samples = 700;
    let room = room(Layout::Surround51, &m);
    let ours = play(
        tmp.path(),
        "s",
        &film,
        &plan(corrected(&room, 6), Vec::new()),
        0,
    );
    let plain = tmp.path().join("plain.ts").to_string_lossy().into_owned();
    run(&strings(&[
        "-v", "error", "-i", &film, "-map", "0:a", "-c:a", "aac", "-b:a", "512k", &plain,
    ]));

    // Both start with the AAC encoder's 1024 priming samples.
    let error = |list: &str| -> f64 {
        let out = decode(list, 0, 6);
        let (mut e, mut s) = (0.0, 0.0);
        for (c, x) in out.iter().enumerate() {
            for n in RATE..6 * RATE {
                let want = f64::from(source[n * 6 + c]);
                e += (x[n + 1024] - want).powi(2);
                s += want * want;
            }
        }
        10.0 * (e / s).log10()
    };
    let (ours, plain) = (error(&ours), error(&plain));
    println!("identity: error {ours:.1} dB, AAC alone {plain:.1} dB");
    assert!(ours < plain + 1.0 && ours < -20.0, "{ours} vs {plain}");
}

/// Seconds from the first video frame to the click nearest `near`.
fn click_after_video(list: &str, channels: usize, near: f64) -> f64 {
    let start = probe(list, "a:0", "start_time") - probe(list, "v:0", "start_time");
    let x = &decode(list, 0, channels)[0];
    let mid = ((near - start) * RATE as f64) as usize;
    let from = mid.saturating_sub(RATE);
    let window = &x[from..(mid + RATE).min(x.len())];
    let peak = window
        .iter()
        .enumerate()
        .max_by(|a, b| a.1.abs().total_cmp(&b.1.abs()))
        .unwrap()
        .0;
    start + (from + peak) as f64 / RATE as f64
}

#[test]
fn sound_stays_in_sync_from_the_start_and_after_a_seek() {
    if !have_ffmpeg() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let mut clicks = vec![0.0f32; 20 * RATE * 6];
    for second in [5usize, 15] {
        for c in 0..6 {
            clicks[second * RATE * 6 + c] = 0.8;
        }
    }
    let film = film(tmp.path(), 20, &[(6, clicks)]);
    let mut m = FilterMatrix::identity(6, 16_384);
    m.data.rotate_right(4096);
    m.latency_samples = 4096;
    let surround = room(Layout::Surround51, &m);
    let mut m = FilterMatrix::identity(2, 16_384);
    m.data.rotate_right(4096);
    m.latency_samples = 4096;
    let stereo = room(Layout::Stereo, &m);

    // 8 is on a keyframe (every 2 s), 9 is not.
    for (start, near) in [(0u64, 5.0), (8, 7.0), (9, 7.0)] {
        let measure = |name: &str, op: AudioOp, channels| {
            let name = format!("{name}{start}");
            let list = play(tmp.path(), &name, &film, &plan(op, Vec::new()), start);
            click_after_video(&list, channels, near)
        };
        let before = measure("before", AudioOp::EncodeAac { bitrate_kbps: 256 }, 2);
        for (what, op, channels) in [
            ("5.1", corrected(&surround, 6), 6),
            ("2.0", corrected(&stereo, 6), 2),
        ] {
            let after = measure(what, op, channels);
            println!(
                "start {start}: click {before:.4} s after the first frame, corrected {what} \
                 {after:.4} s ({:+.3} ms)",
                (after - before) * 1000.0
            );
            assert!((after - before).abs() < 0.001, "{after} vs {before}");
        }
    }
}

/// A dub that begins 3 s into the film. Without sound in the first segment
/// hls.js builds a player with no audio and dies when some turns up.
#[test]
fn a_track_that_starts_late_has_sound_from_the_first_segment() {
    if !have_ffmpeg() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let whole = film(tmp.path(), 8, &[(2, tones(2, 5))]);
    let late = tmp.path().join("late.mkv").to_string_lossy().into_owned();
    run(&strings(&[
        "-v",
        "error",
        "-y",
        "-i",
        &whole,
        "-itsoffset",
        "3",
        "-i",
        &whole,
        "-map",
        "0:v",
        "-map",
        "1:a",
        "-c",
        "copy",
        &late,
    ]));
    let room = room(Layout::Stereo, &FilterMatrix::identity(2, 64));
    let list = play(
        tmp.path(),
        "s",
        &late,
        &plan(corrected(&room, 2), Vec::new()),
        0,
    );
    let first = tmp.path().join("s/seg_00000.ts");
    let first = first.to_str().unwrap();
    let gap = probe(first, "a:0", "start_time") - probe(first, "v:0", "start_time");
    assert!(gap.abs() < 0.2, "sound starts {gap:.3} s after the picture");
    let left = &decode(&list, 0, 2)[0];
    assert!(tone(left, TONES[0], 1) < 0.001, "silence before the track");
    assert!((tone(left, TONES[0], 5) / 0.1 - 1.0).abs() < 0.05);
}

#[test]
fn every_source_layout_reaches_the_right_speakers() {
    if !have_ffmpeg() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    // 5.1 and stereo in one film, through a 5.1 and a 2.0 profile.
    let film = film(tmp.path(), 5, &[(6, tones(6, 5)), (2, tones(2, 5))]);
    let identity = |layout: Layout| room(layout, &FilterMatrix::identity(layout.channels(), 64));
    for layout in [Layout::Surround51, Layout::Stereo] {
        let room = identity(layout);
        let both = plan(corrected(&room, 6), vec![(1, corrected(&room, 2))]);
        let list = play(tmp.path(), &format!("in{layout}"), &film, &both, 0);
        let n = layout.channels();
        let film_track = decode(&list, 0, n);
        let stereo_track = decode(&list, 1, n);
        for o in 0..n {
            for (i, hz) in TONES.into_iter().enumerate() {
                let got = tone(&film_track[o], hz, 2) / 0.1;
                let fold = std::f64::consts::FRAC_1_SQRT_2;
                let want = match (layout, i, o) {
                    (Layout::Stereo, 3, _) => 0.0,
                    (Layout::Stereo, 2, _) => fold,
                    (Layout::Stereo, _, _) if i % 2 != o => 0.0,
                    (Layout::Stereo, 4 | 5, _) => fold,
                    _ => f64::from(u8::from(i == o)),
                };
                assert!((got - want).abs() < 0.02, "{layout} {i}->{o}: {got:.3}");
                if i < 2 {
                    let got = tone(&stereo_track[o], hz, 2) / 0.1;
                    let want = f64::from(u8::from(i == o));
                    assert!((got - want).abs() < 0.02, "stereo {i}->{o}: {got:.3}");
                }
            }
        }
    }
}

#[test]
fn a_loud_mix_is_held_below_full_scale() {
    if !have_ffmpeg() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let loud: Vec<f32> = tones(6, 4).iter().map(|s| s * 9.0).collect();
    let film = film(tmp.path(), 4, &[(6, loud)]);
    let m = FilterMatrix::identity(2, 64);
    let room = room(Layout::Stereo, &m);
    let list = play(
        tmp.path(),
        "s",
        &film,
        &plan(corrected(&room, 6), Vec::new()),
        0,
    );
    let peak = decode(&list, 0, 2)
        .iter()
        .flatten()
        .fold(0.0f64, |p, s| p.max(s.abs()));
    println!("5.1 at -1 dBFS per channel folded to 2.0: peak {peak:.3}");
    assert!(peak < 1.0, "{peak}");
}

/// ffmpeg 5.1's limiter returns garbage once it limits three or more channels
/// at a time. Every speaker is driven 3 dB over full scale here.
#[test]
fn limiting_a_surround_mix_keeps_every_speaker_clean() {
    if !have_ffmpeg() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let film = film(tmp.path(), 5, &[(6, tones(6, 5))]);
    let mut m = FilterMatrix::identity(6, 64);
    m.data.iter_mut().for_each(|t| *t *= 14.0);
    let room = room(Layout::Surround51, &m);
    let list = play(
        tmp.path(),
        "s",
        &film,
        &plan(corrected(&room, 6), Vec::new()),
        0,
    );
    let mut dirt = 0.0f64;
    for (c, x) in decode(&list, 0, 6).iter().enumerate() {
        let level = tone(x, TONES[c], 2);
        // Between the ends: AAC rings where a tone starts at full level.
        let steady = &x[RATE / 2..4 * RATE];
        let peak = steady.iter().fold(0.0f64, |p, s| p.max(s.abs()));
        let power = x[2 * RATE..3 * RATE].iter().map(|s| s * s).sum::<f64>() / RATE as f64;
        let rest = (power / (level * level / 2.0) - 1.0).max(0.0).sqrt();
        dirt = dirt.max(rest);
        assert!(
            peak < 0.95 && level > 0.7,
            "{c}: level {level}, peak {peak}"
        );
        assert!(rest < 0.15, "{c}: {rest:.3} of the level is something else");
    }
    println!(
        "5.1 limited by 3 dB: at most {:.1}% distortion",
        dirt * 100.0
    );
}
