//! Spot film padded to 30 fps: one frame in five repeats the one before it,
//! so motion steps 1-1-1-2. Re-encoding with `decimate` gives back even
//! 24 fps. Reads only the viewer's already published segments, like
//! [`super::picture`], and shares its one decoder slot.

use super::{Plan, Remux, memory, picture};
use media_core::launch::{self, Tool};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::AsyncReadExt;

const SAMPLE_TIMEOUT: Duration = Duration::from_secs(10);
const W: usize = 64;
const H: usize = 36;
const FRAME: usize = W * H;
/// About 20 s of 30 fps thumbnails; the window is at most ~13 s.
const LIMIT: u64 = (FRAME * 600) as u64;
/// Mean luma change per pixel between frames. Below this the picture is
/// too still to show a cadence.
const MOTION_FLOOR: f64 = 1.0;
/// Two film windows in a row before re-encoding.
const FILM_IN_A_ROW: u32 = 2;

#[derive(Debug, PartialEq)]
pub(super) enum Cadence {
    Film,
    Video,
}

/// Every frame, decoded on one thread to a tiny grayscale thumbnail.
pub(super) fn args(files: &[String]) -> Option<Vec<String>> {
    let input = launch::concat_operand(files)?;
    let args = [
        "-v",
        "error",
        "-nostdin",
        "-xerror",
        "-protocol_whitelist",
        "file,concat",
        "-threads",
        "1",
        "-filter_threads",
        "1",
        "-i",
        &input,
        "-map",
        "0:v:0",
        "-vf",
        "scale=64:36:flags=area,format=gray",
        "-fps_mode",
        "passthrough",
        "-c:v",
        "rawvideo",
        "-f",
        "rawvideo",
        "pipe:1",
    ]
    .map(String::from);
    Some(args.to_vec())
}

/// `Film` when one frame position in every five barely changes from the
/// frame before it while the other four move. `None` when there are too
/// few frames, the rate is not ~30 fps, or the picture is too still.
pub(super) fn classify(frames: &[u8], seconds: f64) -> Option<Cadence> {
    if frames.is_empty() || !frames.len().is_multiple_of(FRAME) || seconds <= 0.0 {
        return None;
    }
    let n = frames.len() / FRAME;
    if n < 100 || !(28.0..=31.0).contains(&(n as f64 / seconds)) {
        return None;
    }
    let thumbs: Vec<&[u8]> = frames.chunks_exact(FRAME).collect();
    let diffs: Vec<f64> = thumbs
        .windows(2)
        .map(|w| {
            let sum: u64 = w[0]
                .iter()
                .zip(w[1])
                .map(|(a, b)| u64::from(a.abs_diff(*b)))
                .sum();
            sum as f64 / FRAME as f64
        })
        .collect();
    let mut sum = [0.0; 5];
    let mut count = [0.0; 5];
    for (i, d) in diffs.iter().enumerate() {
        sum[i % 5] += d;
        count[i % 5] += 1.0;
    }
    let mean: Vec<f64> = (0..5).map(|k| sum[k] / count[k]).collect();
    let low = (0..5).min_by(|&a, &b| mean[a].total_cmp(&mean[b]))?;
    let others = (0..5).filter(|&k| k != low).map(|k| mean[k]).sum::<f64>() / 4.0;
    if others < MOTION_FLOOR {
        return None;
    }
    let cycles = diffs.chunks_exact(5);
    let total = cycles.len();
    let steady = cycles
        .filter(|c| (0..5).min_by(|&a, &b| c[a].total_cmp(&c[b])) == Some(low))
        .count();
    Some(if mean[low] <= 0.25 * others && steady * 5 >= total * 4 {
        Cadence::Film
    } else {
        Cadence::Video
    })
}

/// Seconds the playlist gives the chosen files.
fn seconds(playlist: &str, files: &[&str]) -> f64 {
    let mut prev = "";
    let mut total = 0.0;
    for line in playlist.lines().map(str::trim) {
        if files.contains(&line) {
            total += prev
                .strip_prefix("#EXTINF:")
                .and_then(|r| r.split(',').next())
                .and_then(|v| v.parse::<f64>().ok())
                .unwrap_or(0.0);
        }
        prev = line;
    }
    total
}

async fn sample(remux: &Remux, plan: &Plan, after: &mut Option<u64>) -> Option<Cadence> {
    let _permit = remux.0.picture_slot.try_acquire().ok()?;
    {
        let inner = remux.0.inner.lock().unwrap();
        let session = inner.sessions.get(&plan.session_id)?;
        if !inner.aux.is_empty() || session.last_seen.elapsed() > Duration::from_secs(45) {
            return None;
        }
    }
    let playlist = tokio::fs::read_to_string(&plan.manifest_path).await.ok()?;
    let (end, segments) = picture::window(&playlist, *after)?;
    *after = Some(end);
    let secs = seconds(&playlist, &segments);
    let files: Vec<_> = segments
        .iter()
        .map(|file| plan.dir.join(file).to_string_lossy().into_owned())
        .collect();
    if !memory::room_for(1) {
        return None;
    }
    let mut child = launch::command(Tool::Ffmpeg, &remux.0.ffmpeg, &args(&files)?)
        .ok()?
        .current_dir(&plan.dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .ok()?;
    let stdout = child.stdout.take()?;
    let frames = async {
        let mut bytes = Vec::new();
        if stdout.take(LIMIT).read_to_end(&mut bytes).await? as u64 == LIMIT {
            return Err(std::io::Error::other("oversized cadence sample"));
        }
        Ok(bytes)
    };
    tokio::select! {
        out = async { tokio::try_join!(frames, child.wait()) } => {
            let (frames, status) = out.ok()?;
            if !status.success() { return None; }
            classify(&frames, secs)
        }
        _ = memory::under_pressure() => None,
        _ = tokio::time::sleep(SAMPLE_TIMEOUT) => None,
    }
}

/// Resolves once two windows in a row show film padded to 30 fps. Polled
/// beside the current FFmpeg child; dropping it cancels a sample.
pub(super) async fn watch(remux: &Remux, plan: &Plan, resumed: bool) {
    let mut after = if resumed {
        tokio::fs::read_to_string(&plan.manifest_path)
            .await
            .ok()
            .and_then(|s| s.lines().rev().find_map(picture::sequence))
    } else {
        None
    };
    let mut film = 0;
    loop {
        tokio::time::sleep(remux.0.t.cadence_interval).await;
        match sample(remux, plan, &mut after).await {
            Some(Cadence::Film) => film += 1,
            Some(Cadence::Video) => film = 0,
            None => {}
        }
        if film >= FILM_IN_A_ROW && memory::room_for(2) {
            return;
        }
    }
}

/// Fuzz entry: frame-cadence classification of raw thumbnail bytes and the
/// playlist duration sum.
pub(super) fn fuzz(data: &[u8]) {
    let seconds_in = f64::from(data.first().copied().unwrap_or(0)) / 8.0;
    let _ = classify(data, seconds_in);
    // A length ffmpeg would really give: whole frames at ~30 fps.
    let n = 100 + data.len() % 64;
    let frames: Vec<u8> = data.iter().copied().cycle().take(FRAME * n).collect();
    if frames.len() == FRAME * n {
        let _ = classify(&frames, n as f64 / 30.0);
    }
    let text = String::from_utf8_lossy(data);
    let files: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|l| l.ends_with(".ts"))
        .take(20)
        .collect();
    let total = seconds(&text, &files);
    assert!(!total.is_nan() || text.contains("NaN") || text.contains("nan"));
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `n` thumbnails at 30 fps; with `repeat`, every fifth copies the last.
    fn clip(n: usize, repeat: bool, step: u8) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        let mut level = 0u8;
        for i in 0..n {
            if !(repeat && i % 5 == 4) {
                level = level.wrapping_add(step);
            }
            out.extend((0..FRAME).map(|p| level.wrapping_add((p % 7) as u8)));
        }
        out
    }

    #[test]
    fn a_repeated_fifth_frame_is_film_and_even_motion_is_not() {
        assert_eq!(classify(&clip(300, true, 6), 10.0), Some(Cadence::Film));
        assert_eq!(classify(&clip(300, false, 6), 10.0), Some(Cadence::Video));
    }

    #[test]
    fn still_short_or_off_rate_windows_decide_nothing() {
        assert_eq!(classify(&clip(300, true, 0), 10.0), None, "a still picture");
        assert_eq!(classify(&clip(60, true, 6), 2.0), None, "too few frames");
        assert_eq!(classify(&clip(300, true, 6), 5.0), None, "60 fps");
        assert_eq!(classify(&clip(300, true, 6)[1..], 10.0), None, "torn frame");
    }

    #[test]
    fn seconds_add_only_the_chosen_files() {
        let p = "#EXTM3U\n#EXTINF:2.5,\nseg_00001.ts\n#EXTINF:1.5,\nseg_00002.ts\n#EXTINF:9,\nseg_00003.ts\n";
        assert_eq!(seconds(p, &["seg_00001.ts", "seg_00002.ts"]), 4.0);
    }
    /// The fake ffmpeg answers a cadence sample (`-map 0:v:0`) with 10 s of
    /// thumbnails in which every fifth repeats the fourth (`$c/film.raw`,
    /// written by the test), and leaves `$c/sampled` behind.
    const FILM_SAMPLE: &str = r#"case "$*" in *"-map 0:v:0"*)
  touch "$c/sampled"; cat "$c/film.raw"; exit 0;;
esac
"#;

    /// Publishes six 2 s segments, then six newer ones once the first sample
    /// has started (its window was read before it was spawned), then runs
    /// like LIVE. Publishing the second window on a timer raced the watcher:
    /// a first sample later than the timer saw only the newer window, no
    /// second one ever came, and the channel was never found to be film.
    const TWO_WINDOWS: &str = r#"w() { printf '#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:%s\n' "$1" > index.m3u8.tmp
  for i in $(seq "$1" "$2"); do n=$(printf 'seg_%05d.ts' "$i"); printf x > "$n"; printf '#EXTINF:2.0,\n%s\n' "$n" >> index.m3u8.tmp; done
  mv index.m3u8.tmp index.m3u8; }
w 0 5
( n=0; while [ ! -e "$c/sampled" ] && [ -d "$c" ] && [ $n -lt 1200 ]; do sleep 0.05; n=$((n+1)); done
  w 6 11 ) >/dev/null 2>&1 &
"#;

    /// A channel on an early start keeps the short probe through this restart.
    /// When that misses a track, the longer one continues the playlist the
    /// viewer is playing from.
    #[tokio::test]
    async fn a_late_track_after_the_film_restart_keeps_the_playlist() {
        use super::super::Timings;
        use super::super::tests::{Fake, LIVE, remux_with, until};
        let fake = Fake::new(&format!("{FILM_SAMPLE}{TWO_WINDOWS}{LIVE}"));
        fake.again(&format!(
            "{FILM_SAMPLE}case \"$*\" in *'-analyzeduration 1M'*) \
             echo \"Input #0, mpegts, from 'x':\" >&2\n\
             echo '  Stream #0:0[0x100]: Video: h264 (High), yuv420p, 768x432, 30 fps' >&2\n\
             echo 'Stream mapping:' >&2;; esac\n{LIVE}"
        ));
        std::fs::write(fake.dir.path().join("ctl/film.raw"), clip(300, true, 6)).unwrap();
        let t = Timings {
            cadence_interval: Duration::from_millis(300),
            ..Timings::default()
        };
        let r = remux_with(fake, &[], t);
        r.remux.earn("83");
        let s = r
            .remux
            .start("83", "plex:test", "https://x/y.ts", false)
            .unwrap()
            .unwrap();
        // Stands for a segment the viewer still needs; the fake never writes it.
        let watched = s.dir.join("watched.ts");
        std::fs::write(&watched, "x").unwrap();
        // The probe and hls_flags of each launch that writes a playlist.
        let runs = || -> Vec<(String, String)> {
            let after = |a: &[String], flag: &str| {
                a.iter().position(|x| x == flag).map(|i| a[i + 1].clone())
            };
            let run = |a: Vec<String>| {
                let flags = after(&a, "-hls_flags")?;
                Some((after(&a, "-analyzeduration")?, flags))
            };
            r.fake.argvs().into_iter().filter_map(run).collect()
        };
        until("the longer probe", || runs().len() == 3).await;
        let runs = runs();
        assert_eq!((&*runs[0].0, &*runs[1].0, &*runs[2].0), ("1M", "1M", "10M"));
        assert!(runs[2].1.ends_with("discont_start"), "marked seam");
        assert!(watched.exists(), "the viewer's segments");
        r.remux.stop(&s.session_id, "test");
    }

    #[tokio::test]
    async fn padded_film_relaunches_in_place_with_decimate_and_is_remembered() {
        use super::super::Timings;
        use super::super::tests::{Fake, LIVE, remux_with, until};
        let fake = Fake::new(&format!("{FILM_SAMPLE}{TWO_WINDOWS}{LIVE}"));
        fake.again(&format!("{FILM_SAMPLE}{LIVE}"));
        std::fs::write(fake.dir.path().join("ctl/film.raw"), clip(300, true, 6)).unwrap();
        let t = Timings {
            cadence_interval: Duration::from_millis(300),
            ..Timings::default()
        };
        let r = remux_with(fake, &[], t);
        let launches = |r: &super::super::tests::R| -> Vec<Vec<String>> {
            r.fake
                .argvs()
                .into_iter()
                .filter(|a| a.iter().any(|x| x == "-hls_segment_filename"))
                .collect()
        };
        let vf = |argv: &[String]| -> String {
            let i = argv.iter().position(|a| a == "-vf").unwrap();
            argv[i + 1].clone()
        };
        let s = r
            .remux
            .start("70", "plex:test", "https://x/y.ts", false)
            .unwrap()
            .unwrap();
        until("the decimating relaunch", || launches(&r).len() == 2).await;
        let all = launches(&r);
        assert!(
            all[0].contains(&"copy".to_string()),
            "starts on the copy path"
        );
        assert_eq!(vf(&all[1]), "decimate=cycle=5,scale=-2:min(1080\\,ih)");
        assert!(
            all[1].iter().any(|a| a.ends_with("discont_start")),
            "same playlist, marked seam"
        );
        assert!(
            r.remux.is_active(&s.session_id),
            "the viewer keeps the session"
        );
        assert!(r.remux.is_film("70") && !r.remux.is_film("71"));
        assert!(!r.remux.needs_reencode("70"), "film is not a codec verdict");

        r.remux.stop(&s.session_id, "test");
        until("the old child to exit", || {
            !r.remux.is_active(&s.session_id)
        })
        .await;
        r.remux
            .start("70", "plex:test", "https://x/y.ts", false)
            .unwrap()
            .unwrap();
        until("the next tune", || launches(&r).len() == 3).await;
        assert_eq!(
            vf(&launches(&r)[2]),
            "decimate=cycle=5,scale=-2:min(1080\\,ih)",
            "later tunes start decimated"
        );
    }

    #[cfg(feature = "requires-ffmpeg")]
    #[test]
    fn real_ffmpeg_tells_padded_film_from_true_30_fps() {
        use std::process::Command;
        let probe = |source: &str| {
            let dir = tempfile::tempdir().unwrap();
            let status = Command::new("ffmpeg")
                .current_dir(dir.path())
                .args(["-v", "error", "-nostdin", "-f", "lavfi", "-i", source])
                .args([
                    "-t",
                    "12",
                    "-vf",
                    "fps=30000/1001",
                    "-c:v",
                    "libx264",
                    "-pix_fmt",
                    "yuv420p",
                ])
                .args([
                    "-preset",
                    "ultrafast",
                    "-g",
                    "30",
                    "-threads",
                    "1",
                    "-f",
                    "hls",
                    "-hls_time",
                    "2",
                ])
                .args(["-hls_list_size", "40", "-hls_flags", "omit_endlist"])
                .args(["-hls_segment_filename", "seg_%05d.ts", "index.m3u8"])
                .status()
                .unwrap();
            assert!(status.success());
            let playlist = std::fs::read_to_string(dir.path().join("index.m3u8")).unwrap();
            let (_, files) = picture::window(&playlist, None).unwrap();
            let secs = seconds(&playlist, &files);
            let paths: Vec<_> = files
                .iter()
                .map(|s| dir.path().join(s).display().to_string())
                .collect();
            let out = Command::new("ffmpeg")
                .args(args(&paths).unwrap())
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            classify(&out.stdout, secs)
        };
        // 24 fps film made 30 fps the way the provider does it.
        assert_eq!(
            probe("testsrc2=size=320x180:rate=24000/1001"),
            Some(Cadence::Film)
        );
        assert_eq!(
            probe("testsrc2=size=320x180:rate=30000/1001"),
            Some(Cadence::Video)
        );
    }
}
