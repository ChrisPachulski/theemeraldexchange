//! Skip-marker detection against a REAL ffmpeg.
//!
//! GATED behind the `requires-ffmpeg` cargo feature (off by default) so the
//! default `cargo test` stays hermetic:
//!
//!   cargo test -p media-core --features requires-ffmpeg --test marker_real_ffmpeg -- --nocapture
//!
//! It synthesizes a six-episode season with lavfi: every episode has its own
//! programme audio, the same 25 s theme after a cold open of a different
//! length, the same 30 s end theme before a 3 s tag of its own, and two
//! episodes open with clips of the episode before (a recap). Each episode is
//! encoded with a different codec, bitrate, sample rate and gain. Then the
//! whole background pass runs against a temporary database, and the
//! `marker-eval` binary runs over the same directory with the truth as its
//! reference. Every marker must land within 2 s of the truth.
//!
//! `MARKER_SYNTH_KEEP_DIR=<dir>` builds the season there and leaves it, for
//! running `marker-eval` by hand.
#![cfg(all(unix, feature = "requires-ffmpeg"))]

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use media_core::db::Db;
use media_core::marker_detect::Settings;
use media_core::marker_pass::{Pacing, run_pass};
use media_core::night::Gate;

const THEME_SECS: f64 = 25.0;
const END_THEME_SECS: f64 = 30.0;
const PROGRAMME_SECS: f64 = 130.0;
const TAG_SECS: f64 = 3.0;
const CLIP_SECS: f64 = 6.0;
/// Where in the previous episode's programme the recap clips come from.
const CLIPS_AT: [f64; 4] = [20.0, 50.0, 80.0, 105.0];

/// `(cold open seconds, opens with a recap, codec arguments, extension, gain)`.
const EPISODES: [(f64, bool, &[&str], &str, f64); 6] = [
    (
        4.0,
        false,
        &["-c:a", "aac", "-b:a", "128k", "-ar", "44100"],
        "m4a",
        1.0,
    ),
    (
        22.5,
        false,
        &["-c:a", "libmp3lame", "-b:a", "96k", "-ar", "44100"],
        "mp3",
        0.5,
    ),
    (
        9.3,
        false,
        &["-c:a", "libopus", "-b:a", "64k", "-ar", "48000"],
        "mkv",
        0.8,
    ),
    (
        8.0,
        true,
        &["-c:a", "ac3", "-b:a", "192k", "-ar", "48000"],
        "mkv",
        0.35,
    ),
    (30.2, false, &["-c:a", "flac", "-ar", "32000"], "flac", 1.0),
    (
        6.5,
        true,
        &["-c:a", "libvorbis", "-q:a", "3", "-ar", "48000", "-ac", "2"],
        "mkv",
        0.6,
    ),
];

fn ffmpeg(args: &[&str]) {
    let out = Command::new("ffmpeg")
        .args(["-nostdin", "-v", "error", "-y"])
        .args(args)
        .output()
        .expect("ffmpeg must be on PATH for the requires-ffmpeg tests");
    assert!(
        out.status.success(),
        "ffmpeg {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// `secs` of audio that moves like programme: two voices of pseudo-random
/// notes (four and three a second) picked by `seed`, over a little noise.
fn synth(path: &Path, seed: u32, secs: f64) {
    let voice = |rate: u32, salt: u32| {
        format!(
            "sin(2*PI*t*(300+1400*abs(mod(sin(floor(t*{rate})*12.9898+{})*43758.5453,1))))",
            seed * 7 + salt
        )
    };
    let expr = format!(
        "0.35*{}+0.2*{}+0.01*(random(0)-0.5)",
        voice(4, 1),
        voice(3, 2)
    );
    ffmpeg(&[
        "-f",
        "lavfi",
        "-i",
        &format!("aevalsrc='{expr}':s=22050:d={secs}"),
        "-c:a",
        "pcm_s16le",
        path.to_str().unwrap(),
    ]);
}

struct Truth {
    path: PathBuf,
    recap: Option<(f64, f64)>,
    intro: (f64, f64),
    credits_start: f64,
}

/// Build the season under `root`; returns each episode's file and truth.
fn build_season(root: &Path, work: &Path) -> Vec<Truth> {
    let season = root.join("Synth Show").join("Season 01");
    std::fs::create_dir_all(&season).unwrap();
    let wav = |name: String| work.join(name).to_str().unwrap().to_string();
    synth(Path::new(&wav("theme.wav".into())), 1, THEME_SECS);
    synth(Path::new(&wav("end.wav".into())), 2, END_THEME_SECS);
    let mut truths = Vec::new();
    for (i, (cold, recap, codec, ext, gain)) in EPISODES.iter().enumerate() {
        let n = i as u32;
        synth(Path::new(&wav(format!("cold{i}.wav"))), 100 + n, *cold);
        synth(
            Path::new(&wav(format!("prog{i}.wav"))),
            200 + n,
            PROGRAMME_SECS,
        );
        synth(Path::new(&wav(format!("tag{i}.wav"))), 300 + n, TAG_SECS);
        let mut args: Vec<String> = Vec::new();
        let mut parts = 0;
        if *recap {
            for at in CLIPS_AT {
                args.extend([
                    "-ss".into(),
                    at.to_string(),
                    "-t".into(),
                    CLIP_SECS.to_string(),
                ]);
                args.extend(["-i".into(), wav(format!("prog{}.wav", i - 1))]);
                parts += 1;
            }
        }
        for name in [
            format!("cold{i}.wav"),
            "theme.wav".into(),
            format!("prog{i}.wav"),
            "end.wav".into(),
            format!("tag{i}.wav"),
        ] {
            args.extend(["-i".into(), wav(name)]);
            parts += 1;
        }
        let inputs: String = (0..parts).map(|p| format!("[{p}:a]")).collect();
        args.extend([
            "-filter_complex".into(),
            format!("{inputs}concat=n={parts}:v=0:a=1,volume={gain}[a]"),
            "-map".into(),
            "[a]".into(),
        ]);
        args.extend(codec.iter().map(|s| s.to_string()));
        let path = season.join(format!("Synth Show - S01E{:02}.{ext}", i + 1));
        args.push(path.to_str().unwrap().to_string());
        ffmpeg(&args.iter().map(String::as_str).collect::<Vec<_>>());
        let recap_secs = if *recap {
            CLIP_SECS * CLIPS_AT.len() as f64
        } else {
            0.0
        };
        let intro_start = recap_secs + cold;
        truths.push(Truth {
            path,
            recap: recap.then_some((0.0, recap_secs)),
            intro: (intro_start, intro_start + THEME_SECS),
            credits_start: intro_start + THEME_SECS + PROGRAMME_SECS,
        });
    }
    truths
}

fn probe_secs(path: &Path) -> f64 {
    let out = Command::new("ffprobe")
        .args(["-v", "error", "-show_entries", "format=duration"])
        .args(["-of", "default=noprint_wrappers=1:nokey=1"])
        .arg(path)
        .output()
        .expect("ffprobe on PATH");
    String::from_utf8_lossy(&out.stdout).trim().parse().unwrap()
}

type MarkerRow = (String, i64, i64, i64, i64, String);

#[tokio::test(flavor = "multi_thread")]
async fn a_synthesized_season_gets_every_marker_within_two_seconds() {
    let keep = std::env::var_os("MARKER_SYNTH_KEEP_DIR").map(PathBuf::from);
    let temp = tempfile::tempdir().unwrap();
    let root = keep.clone().unwrap_or_else(|| temp.path().join("library"));
    let work = temp.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    let truths = build_season(&root, &work);

    // The library as the scanner would have indexed it.
    let db = Db::connect(temp.path().join("media.db").to_str().unwrap())
        .await
        .unwrap();
    let show = sqlx::query("INSERT INTO shows (title, added_at) VALUES ('Synth Show', 't')")
        .execute(&db.pool)
        .await
        .unwrap()
        .last_insert_rowid();
    let mut episode_ids = Vec::new();
    let mut durations = Vec::new();
    for (i, truth) in truths.iter().enumerate() {
        let secs = probe_secs(&truth.path);
        durations.push(secs);
        let file = sqlx::query(
            "INSERT INTO media_files (path, size_bytes, mtime, duration_secs, \
             audio_tracks_json, subtitle_tracks_json, scanned_at) \
             VALUES (?, ?, 'm1', ?, '[]', '[]', 't')",
        )
        .bind(truth.path.to_str().unwrap())
        .bind(std::fs::metadata(&truth.path).unwrap().len() as i64)
        .bind(secs as i64)
        .execute(&db.pool)
        .await
        .unwrap()
        .last_insert_rowid();
        let episode = sqlx::query(
            "INSERT INTO episodes (show_id, season, episode, file_id) VALUES (?, 1, ?, ?)",
        )
        .bind(show)
        .bind(i as i64 + 1)
        .bind(file)
        .execute(&db.pool)
        .await
        .unwrap()
        .last_insert_rowid();
        episode_ids.push(episode);
    }

    let pacing = Pacing {
        pace: Duration::ZERO,
        scan_poll: Duration::from_millis(10),
    };
    let started = std::time::Instant::now();
    let report = run_pass(
        &db,
        "ffmpeg",
        &AtomicBool::new(false),
        pacing,
        Settings::default(),
        &Gate::open(),
    )
    .await;
    eprintln!(
        "pass: {report:?} in {:.1}s",
        started.elapsed().as_secs_f64()
    );
    assert_eq!(
        (report.candidates, report.fingerprinted, report.judged),
        (6, 6, 6),
        "{report:?}"
    );
    assert_eq!(
        (report.intro, report.credits, report.recap),
        (6, 6, 2),
        "{report:?}"
    );

    let mut reference = String::from("path,marker_type,start_secs,end_secs\n");
    let mut worst = 0.0f64;
    for (i, truth) in truths.iter().enumerate() {
        let rows: Vec<MarkerRow> = sqlx::query_as(
            "SELECT marker_type, start_ms, end_ms, start_secs, end_secs, source FROM media_markers \
             WHERE media_kind = 'episode' AND media_id = ? ORDER BY marker_type",
        )
        .bind(episode_ids[i])
        .fetch_all(&db.pool)
        .await
        .unwrap();
        let mut expected = vec![
            ("credits", truth.credits_start, durations[i]),
            ("intro", truth.intro.0, truth.intro.1),
        ];
        if let Some((start, end)) = truth.recap {
            expected.push(("recap", start, end));
        }
        assert_eq!(
            rows.iter().map(|r| r.0.as_str()).collect::<Vec<_>>(),
            expected.iter().map(|e| e.0).collect::<Vec<_>>(),
            "episode {}",
            i + 1
        );
        for (row, (kind, start, end)) in rows.iter().zip(&expected) {
            let (found_start, found_end) = (row.1 as f64 / 1000.0, row.2 as f64 / 1000.0);
            let (start_error, end_error) = ((found_start - start).abs(), (found_end - end).abs());
            eprintln!(
                "E{:02} {kind:<7} truth {start:7.2}-{end:7.2}  found {found_start:7.2}-{found_end:7.2}  \
                 off {start_error:.2} / {end_error:.2}",
                i + 1
            );
            assert!(
                start_error <= 2.0 && end_error <= 2.0,
                "episode {} {kind}: found {found_start}-{found_end}, truth {start}-{end}",
                i + 1
            );
            worst = worst.max(start_error).max(end_error);
            assert_eq!(row.5, "detected");
            assert_eq!(row.3, (row.1 as f64 / 1000.0).round() as i64);
            reference.push_str(&format!(
                "\"{}\",{kind},{start},{end}\n",
                truth.path.display()
            ));
        }
    }
    eprintln!("worst edge error through the pass: {worst:.2}s");

    // The same season through the evaluation binary, scored against the truth.
    let reference_csv = temp.path().join("reference.csv");
    std::fs::write(&reference_csv, &reference).unwrap();
    if let Some(dir) = &keep {
        std::fs::write(dir.join("reference.csv"), &reference).unwrap();
    }
    let json = temp.path().join("eval.json");
    let status = Command::new(env!("CARGO_BIN_EXE_marker-eval"))
        .arg("--dir")
        .arg(&root)
        .arg("--reference")
        .arg(&reference_csv)
        .arg("--json")
        .arg(&json)
        .status()
        .unwrap();
    assert!(status.success());
    let eval: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&json).unwrap()).unwrap();
    assert_eq!(eval["episodes"], 6);
    for (kind, count) in [("intro", 6), ("credits", 6), ("recap", 2)] {
        let t = &eval["types"][kind];
        assert_eq!(t["reference"], count, "{kind}: {t}");
        assert_eq!(t["within_2s"], count, "{kind}: {t}");
        assert_eq!(t["detected_without_reference"], 0, "{kind}: {t}");
        assert!(t["start_error"]["p95_secs"].as_f64().unwrap() <= 2.0);
        assert!(t["end_error"]["p95_secs"].as_f64().unwrap() <= 2.0);
    }
    assert_eq!(eval["misses"].as_array().unwrap().len(), 0);
    assert!(eval["cost"]["stored_bytes_per_episode"].as_u64().unwrap() > 0);
}
