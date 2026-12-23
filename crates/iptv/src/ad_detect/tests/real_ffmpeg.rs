//! The real ffmpeg on PATH: synthetic ten-minute "broadcasts" built from
//! lavfi sources, decoded and analysed exactly as a recording is.
//!
//!   cargo test -p iptv --features requires-ffmpeg ad_detect
//!
//! What these are for: finding bugs in the plumbing (the two pipes, the
//! clocks of picture and sound, edge placement, the store and the route).
//! They are NOT a score. A drawn box is not a channel logo, a gradient is
//! not a programme and a sine melody is not an advertisement; passing here
//! says nothing about the targets on real recordings, and no threshold may
//! be tuned to make these pass. Real numbers come from `ad-eval` on
//! hand-labelled recordings.
//!
//! `AD_SYNTH_KEEP_DIR=<dir>` keeps the generated files and a `labels.csv`
//! there, to run `ad-eval` on them by hand.

use super::*;
use crate::ad_detect::eval;
use std::path::PathBuf;

#[derive(Clone, Copy)]
enum Pic {
    /// A programme scene: slow gradient with the logo box top-right.
    Prog(u32),
    /// An advertisement scene: fast radial gradient, no logo.
    Ad(u32),
    Black,
}

/// A broadcast under construction: the picture as a list of scenes, the
/// sound as one voice per stretch with silences cut into it.
#[derive(Default)]
struct Broadcast {
    at: f64,
    video: Vec<(Pic, f64)>,
    silences: Vec<(f64, f64)>,
    /// From this time on the sound is this seed's (None: programme, a fresh
    /// voice for every stretch between silences).
    voices: Vec<(f64, Option<u32>)>,
    scenes: u32,
    /// The labelled ad breaks.
    truth: Vec<(f64, f64)>,
}

impl Broadcast {
    fn scene(&mut self, pic: Pic, secs: f64) {
        self.video.push((pic, secs));
        self.at += secs;
    }

    /// Programme: one scene per length, hard cuts between, sound unbroken.
    fn programme(&mut self, scenes: &[f64]) {
        self.voices.push((self.at, None));
        for &secs in scenes {
            self.scenes += 1;
            self.scene(Pic::Prog(self.scenes), secs);
        }
    }

    /// One spot: two scenes, its own sound (the same for the same seed).
    fn ad(&mut self, seed: u32, secs: f64) {
        self.voices.push((self.at, Some(seed)));
        let first = ((secs * 0.4) / 0.04).round() * 0.04;
        self.scene(Pic::Ad(seed), first);
        self.scene(Pic::Ad(seed + 500), secs - first);
    }

    /// Black for `secs`, silent from `margin` before it to `margin` after.
    fn black(&mut self, secs: f64, margin: f64) {
        self.silences
            .push((self.at - margin, self.at + secs + margin));
        self.scene(Pic::Black, secs);
    }

    /// A silence of `secs` centred on the cut at the current position.
    fn silent_cut(&mut self, secs: f64) {
        self.silences
            .push((self.at - secs / 2.0, self.at + secs / 2.0));
    }

    fn video_source(pic: Pic) -> String {
        // Gradients are costly to draw: drawn small, scaled up, then the
        // logo is drawn sharp on the full picture.
        const DRAW: &str = "s=320x180:r=25";
        const UP: &str = "scale=640:360:flags=fast_bilinear";
        match pic {
            Pic::Prog(seed) => format!(
                "gradients={DRAW}:seed={seed}:speed=0.015:nb_colors=4:type=linear,{UP},\
                 drawbox=x=556:y=22:w=52:h=30:color=white@0.9:t=3,\
                 drawbox=x=570:y=32:w=24:h=10:color=white@0.9:t=fill,format=yuv420p"
            ),
            Pic::Ad(seed) => format!(
                "gradients={DRAW}:seed={}:speed=0.06:nb_colors=6:type=radial,{UP},format=yuv420p",
                seed + 1000
            ),
            Pic::Black => "color=c=black:s=640x360:r=25,format=yuv420p".into(),
        }
    }

    /// A two-part melody whose notes follow the seed and never repeat.
    fn sound_source(seed: u32) -> String {
        let (a, b) = (seed as f64 * 12.9898 + 1.7, seed as f64 * 78.233 + 0.3);
        format!(
            "aevalsrc='0.25*sin(2*PI*(300+110*floor(7*abs(sin(floor(t*4)*{a}+{b}))))*t)\
             +0.15*sin(2*PI*(900+130*floor(5*abs(sin(floor(t*3)*{b}+{a}))))*t)':s=22050"
        )
    }

    /// The sound as (source, seconds) pieces covering the whole picture.
    fn audio(&self) -> Vec<(String, f64)> {
        let mut silences = self.silences.clone();
        silences.sort_by(|a, b| a.0.total_cmp(&b.0));
        let mut out = Vec::new();
        let mut at = 0.0;
        let mut fresh = 9000;
        let mut voice = |out: &mut Vec<(String, f64)>, from: f64, to: f64| {
            if to - from < 0.01 {
                return;
            }
            let who = self.voices.iter().rev().find(|v| v.0 <= from + 0.5);
            let seed = who.and_then(|v| v.1).unwrap_or_else(|| {
                fresh += 1;
                fresh
            });
            out.push((Self::sound_source(seed), to - from));
        };
        for (a, b) in silences {
            let (a, b) = (a.max(0.0), b.min(self.at));
            voice(&mut out, at, a);
            out.push(("anullsrc=r=22050:cl=mono".into(), b - a));
            at = b;
        }
        voice(&mut out, at, self.at);
        out
    }

    /// Encode to `<dir>/<name>.ts` (H.264 with B-frames, AAC, MPEG-TS).
    fn encode(&self, dir: &std::path::Path, name: &str) -> PathBuf {
        let audio = self.audio();
        let total: f64 = audio.iter().map(|a| a.1).sum();
        assert!(
            (total - self.at).abs() < 0.01,
            "sound {total} vs picture {}",
            self.at
        );
        let mut cmd = std::process::Command::new("ffmpeg");
        cmd.args(["-hide_banner", "-loglevel", "error", "-nostdin"]);
        let mut graph = String::new();
        for (i, (pic, secs)) in self.video.iter().enumerate() {
            cmd.args(["-f", "lavfi", "-t", &format!("{secs:.3}"), "-i"]);
            cmd.arg(Self::video_source(*pic));
            graph.push_str(&format!("[{i}:v]"));
        }
        graph.push_str(&format!("concat=n={}:v=1:a=0[v];", self.video.len()));
        for (i, (source, secs)) in audio.iter().enumerate() {
            cmd.args(["-f", "lavfi", "-t", &format!("{secs:.4}"), "-i", source]);
            graph.push_str(&format!("[{}:a]", self.video.len() + i));
        }
        graph.push_str(&format!("concat=n={}:v=0:a=1[a]", audio.len()));
        let out = dir.join(format!("{name}.ts"));
        cmd.args(["-filter_complex", &graph, "-map", "[v]", "-map", "[a]"])
            .args([
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-g",
                "50",
                "-bf",
                "2",
                "-crf",
                "30",
            ])
            .args(["-threads", "2", "-c:a", "aac", "-b:a", "96k", "-ac", "1"])
            .args(["-f", "mpegts", "-y"])
            .arg(&out);
        let done = cmd.output().expect("ffmpeg on PATH");
        assert!(
            done.status.success(),
            "ffmpeg: {}",
            String::from_utf8_lossy(&done.stderr)
        );
        out
    }
}

/// Programme, a break of spots between short black and silent gaps, more
/// programme (with one fade to black that is not a break), a second break
/// that airs one spot again, programme.
fn classic() -> Broadcast {
    const GAP: f64 = 0.48;
    const MARGIN: f64 = 0.08;
    let mut b = Broadcast::default();
    let ad_break = |b: &mut Broadcast, spots: &[(u32, f64)]| {
        let start = b.at + GAP / 2.0;
        for &(seed, secs) in spots {
            b.black(GAP, MARGIN);
            // Spot and its black together are the spot length.
            b.ad(seed, secs - GAP);
        }
        b.truth.push((start, b.at + GAP / 2.0));
        b.black(GAP, MARGIN);
    };
    b.programme(&[40.0, 35.2, 44.8, 30.0]);
    ad_break(&mut b, &[(1, 15.0), (2, 30.0), (3, 15.0)]);
    b.programme(&[50.0, 28.4]);
    // A fade to black and back inside the programme.
    b.black(GAP, MARGIN);
    b.programme(&[61.6, 40.0]);
    ad_break(&mut b, &[(4, 30.0), (1, 15.0), (5, 30.0), (6, 15.0)]);
    b.programme(&[45.0, 38.0, 37.0]);
    b
}

/// The same shape with no black frame anywhere: every transition is a hard
/// cut in a quarter second of silence, and only the logo tells programme
/// from advertising.
fn no_black() -> Broadcast {
    const QUIET: f64 = 0.24;
    let mut b = Broadcast::default();
    let ad_break = |b: &mut Broadcast, spots: &[(u32, f64)]| {
        let start = b.at;
        for &(seed, secs) in spots {
            b.silent_cut(QUIET);
            b.ad(seed, secs);
        }
        b.truth.push((start, b.at));
        b.silent_cut(QUIET);
    };
    b.programme(&[40.0, 35.2, 44.8, 30.0]);
    ad_break(&mut b, &[(1, 15.0), (2, 30.0), (3, 15.0), (7, 30.0)]);
    b.programme(&[50.0, 28.4]);
    // A scene change in a pause, inside the programme.
    b.silent_cut(QUIET);
    b.programme(&[61.6, 40.0]);
    ad_break(&mut b, &[(4, 30.0), (1, 15.0), (5, 15.0)]);
    b.programme(&[45.0, 38.0, 37.0]);
    b
}

/// Ten minutes of "sport": no advertising, a camera cut every few seconds,
/// a brief silence at many of them, the logo up throughout. Three shots in
/// a row are spot lengths between silent cuts, on purpose.
fn sport() -> Broadcast {
    let mut b = Broadcast::default();
    let mut r = crate::ad_detect::logo::tests::rng(2026);
    while b.at < 400.0 {
        let secs = ((2.0 + r() * 23.0) / 0.04).round() * 0.04;
        b.programme(&[secs]);
        if r() < 0.4 {
            b.silent_cut(0.2 + (r() * 5.0).round() * 0.04);
        }
    }
    for secs in [15.0, 30.0, 15.0] {
        b.silent_cut(0.24);
        b.programme(&[secs]);
    }
    b.silent_cut(0.24);
    while b.at < 600.0 {
        let secs = ((2.0 + r() * 23.0) / 0.04).round() * 0.04;
        b.programme(&[secs]);
        if r() < 0.4 {
            b.silent_cut(0.2 + (r() * 5.0).round() * 0.04);
        }
    }
    b
}

struct Made {
    file: PathBuf,
    truth: Vec<(f64, f64)>,
    _dir: Option<tempfile::TempDir>,
}

/// Encode a broadcast, into AD_SYNTH_KEEP_DIR (with its labels) when set.
fn make(name: &str, b: Broadcast) -> Made {
    let keep = std::env::var_os("AD_SYNTH_KEEP_DIR").map(PathBuf::from);
    let tmp = keep.is_none().then(|| tempfile::tempdir().unwrap());
    let dir = keep
        .clone()
        .unwrap_or_else(|| tmp.as_ref().unwrap().path().to_path_buf());
    std::fs::create_dir_all(&dir).unwrap();
    let started = std::time::Instant::now();
    let file = b.encode(&dir, name);
    eprintln!(
        "SYNTHETIC {name}: encoded in {:.0} s",
        started.elapsed().as_secs_f64()
    );
    if keep.is_some() {
        use std::io::Write;
        let mut labels = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join("labels.csv"))
            .unwrap();
        if b.truth.is_empty() {
            writeln!(labels, "{name}.ts,,").unwrap();
        }
        for (a, z) in &b.truth {
            writeln!(labels, "{name}.ts,{a:.3},{z:.3}").unwrap();
        }
    }
    Made {
        file,
        truth: b.truth,
        _dir: tmp,
    }
}

fn run(made: &Made, library: &Library, id: &str) -> Analysis {
    let opts = DecodeOpts::new("ffmpeg", Duration::from_secs(170));
    analyse(&made.file, &opts, library, id, &Params::default()).unwrap()
}

/// Print the synthetic numbers (not a score; see the top of the file).
fn report(name: &str, made: &Made, a: &Analysis) -> eval::Score {
    let predicted: Vec<(f64, f64)> = a
        .detection
        .breaks
        .iter()
        .map(|b| (b.start_secs, b.end_secs))
        .collect();
    let s = eval::score(&made.truth, &predicted, a.duration_secs);
    let hours = a.duration_secs / 3600.0;
    eprintln!(
        "SYNTHETIC {name}: {:.0} s, found {:?}% of ad seconds, {:.2} programme s/h marked, \
         edge errors {:?}, breaks {:?}, rejected {}, cpu {:.1} s/h, wall {:.1} s/h, \
         features {:.1} MB, ffmpeg peak {} MB",
        a.duration_secs,
        s.ad_found_pct,
        s.programme_marked_per_hour,
        s.edge_errors,
        predicted,
        a.detection.rejected.len(),
        a.stats.cpu_secs / hours,
        a.stats.wall_secs / hours,
        a.feature_bytes as f64 / 1048576.0,
        a.stats.child_peak_kb / 1024,
    );
    s
}

#[tokio::test(flavor = "multi_thread")]
async fn breaks_between_black_gaps_are_found_stored_and_served() {
    let made = tokio::task::spawn_blocking(|| make("classic", classic()))
        .await
        .unwrap();
    // The service path: two finished recordings of this file. The worker
    // analyses one after the other; the second hears the first one's spots
    // in the library.
    let app = app().await;
    let mut ids = Vec::new();
    for (id, stop) in [
        ("first", "2026-06-17T13:00:00.000Z"),
        ("second", "2026-06-17T14:00:00.000Z"),
    ] {
        completed_over(&app.pool, id, stop, made.file.to_str().unwrap()).await;
        ids.push(id.to_string());
    }
    let worker = spawn_worker(
        app.pool.clone(),
        "ffmpeg".into(),
        Duration::from_secs(170),
        Params::default(),
        Arc::new(|| false),
        Duration::from_secs(300),
    );
    for _ in 0..1700 {
        if state_row(&app.pool, &ids[1]).await.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    worker.stop().await;
    let mut details = Vec::new();
    for id in &ids {
        assert_eq!(
            state_row(&app.pool, id).await,
            Some(("done".into(), None, RULE_VERSION, 2)),
        );
        let items = app.items(id).await;
        assert_eq!(items.len(), 2);
        let mut predicted = Vec::new();
        for (item, &(start, end)) in items.iter().zip(&made.truth) {
            assert_eq!(item["marker_type"], "ad");
            assert_eq!(item["source"], "detected");
            assert!(item["confidence"].as_f64().unwrap() >= 0.8);
            let secs = |k: &str| item[k].as_i64().unwrap() as f64 / 1000.0;
            assert!((secs("start_ms") - start).abs() <= 0.5, "{item} vs {start}");
            assert!((secs("end_ms") - end).abs() <= 0.5, "{item} vs {end}");
            predicted.push((secs("start_ms"), secs("end_ms")));
        }
        let (detail, cpu, wall, duration): (String, f64, f64, i64) = sqlx::query_as(
            "SELECT detail, cpu_secs, wall_secs, duration_ms FROM recording_ad_state WHERE recording_id = ?",
        )
        .bind(id)
        .fetch_one(&app.pool)
        .await
        .unwrap();
        let s = eval::score(&made.truth, &predicted, duration as f64 / 1000.0);
        eprintln!(
            "SYNTHETIC classic (worker, debug build): found {:?}% of ad seconds, {:.2} programme \
             s/h marked, edge errors {:?}, cpu {cpu:.1} s, wall {wall:.1} s for {duration} ms",
            s.ad_found_pct, s.programme_marked_per_hour, s.edge_errors
        );
        assert!(s.programme_secs_marked < 1.0, "{s:?}");
        details.push(serde_json::from_str::<Value>(&detail).unwrap());
    }
    assert_eq!(
        details[0]["has_logo"], true,
        "the drawn logo was not learned"
    );
    // The fade to black inside the programme is a cut point, not a break.
    assert!(details[0]["cut_points"].as_i64().unwrap() >= 10);
    assert_eq!(details[0]["rejected"], json!([]));
    for b in details[0]["breaks"].as_array().unwrap() {
        // Spot 1 airs in both breaks: heard again inside the recording.
        assert!(b["evidence"]["self_repeat"].as_f64().unwrap() > 0.1, "{b}");
        assert_eq!(b["evidence"]["library_repeat"], 0.0);
        assert_eq!(b["evidence"]["start_kind"], "black_silence");
    }
    // Every spot of the first recording went into the library and was heard
    // in the second, which therefore stored none of its own.
    let prints: Vec<(String, i64)> =
        sqlx::query_as("SELECT recording_id, seen_count FROM ad_audio_prints ORDER BY id")
            .fetch_all(&app.pool)
            .await
            .unwrap();
    assert_eq!(prints, vec![(ids[0].clone(), 1); 7]);
    for b in details[1]["breaks"].as_array().unwrap() {
        assert!(
            b["evidence"]["library_repeat"].as_f64().unwrap() > 0.8,
            "{b}"
        );
    }
    // The recording was only read.
    assert!(std::fs::metadata(&made.file).unwrap().len() > 1_000_000);
}

/// Without black to go by the detector sits near its limits, and the same
/// synthesis gives different finds from run to run (all of both breaks, a
/// break 15 s short, one break missed: CI, 2026-12-23). So this holds it to
/// what must never vary: it finds something, and marks advertising only.
#[test]
fn breaks_with_no_black_frames_never_mark_the_programme() {
    let made = make("no_black", no_black());
    let a = run(&made, &Library::default(), "no_black");
    let s = report("no_black", &made, &a);
    assert!(!a.detection.breaks.is_empty(), "{:#?}", a.detection);
    for b in &a.detection.breaks {
        assert!(b.confidence >= 0.8);
        assert!(
            made.truth
                .iter()
                .any(|&(start, end)| b.start_secs >= start - 0.5 && b.end_secs <= end + 0.5),
            "{b:#?} is not inside {:?}",
            made.truth
        );
    }
    assert!(s.programme_secs_marked < 1.0, "{s:?}");
    assert!(a.detection.has_logo);
    // Ten minutes of features is a megabyte or two.
    assert!(a.feature_bytes < 3 * 1024 * 1024, "{}", a.feature_bytes);
    for b in &a.detection.breaks {
        assert_ne!(b.evidence.start_kind, CutKind::BlackSilence);
        assert!(b.evidence.logo_off.unwrap() > 0.9, "{:?}", b.evidence);
    }
}

#[test]
fn sport_with_cuts_and_silences_but_no_ads_gets_no_marker() {
    let made = make("sport", sport());
    let a = run(&made, &Library::default(), "sport");
    report("sport", &made, &a);
    assert!(a.detection.breaks.is_empty(), "{:#?}", a.detection.breaks);
    // It was looked at: the silent cuts are cut points and the logo is seen.
    assert!(a.detection.cut_points >= 8, "{}", a.detection.cut_points);
    assert!(a.detection.has_logo);
}
