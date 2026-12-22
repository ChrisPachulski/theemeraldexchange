//! Generator for the multi-subtitle fixture the real-ffmpeg subtitle suites
//! share: a short H.264 + AAC Matroska with three SubRip streams in different
//! languages (one forced, one SDH) and one ASS stream. Built with the real
//! ffmpeg on the box, so nothing binary is committed.

#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::process::Command;

pub fn ffmpeg_bin() -> String {
    std::env::var("TRANSCODER_FFMPEG_BIN").unwrap_or_else(|_| "ffmpeg".to_string())
}

pub fn ffprobe_bin() -> String {
    if let Ok(explicit) = std::env::var("TRANSCODER_FFPROBE_BIN") {
        return explicit;
    }
    let ff = ffmpeg_bin();
    match Path::new(&ff).parent() {
        Some(parent) if parent.join("ffprobe").exists() => {
            parent.join("ffprobe").to_string_lossy().into_owned()
        }
        _ => "ffprobe".to_string(),
    }
}

/// True when both tools run; the suites SKIP (print why) otherwise.
pub fn tools_present() -> bool {
    let ok = [ffmpeg_bin(), ffprobe_bin()].iter().all(|bin| {
        Command::new(bin)
            .arg("-version")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    });
    if !ok {
        eprintln!("SKIP: ffmpeg/ffprobe not runnable on this host");
    }
    ok
}

/// One subtitle stream of the fixture and the cues it must yield.
pub struct FixtureTrack {
    pub language: &'static str,
    pub title: Option<&'static str>,
    pub forced: bool,
    pub ass: bool,
    /// `(start_ms, end_ms, text)` in file order.
    pub cues: Vec<(u64, u64, String)>,
}

/// The four subtitle streams, in container order (stream indices 2..=5).
pub fn tracks(duration_secs: u64) -> Vec<FixtureTrack> {
    let every = |step_ms: u64, label: &str| -> Vec<(u64, u64, String)> {
        (0..)
            .map(|i| 1_000 + i * step_ms)
            .take_while(|start| start + 1_500 < duration_secs * 1_000)
            .enumerate()
            .map(|(i, start)| (start, start + 1_500, format!("{label} {i}")))
            .collect()
    };
    vec![
        FixtureTrack {
            language: "eng",
            title: None,
            forced: false,
            ass: false,
            cues: every(2_500, "English line"),
        },
        FixtureTrack {
            language: "spa",
            title: Some("Forzados"),
            forced: true,
            ass: false,
            cues: every(9_000, "Letrero"),
        },
        FixtureTrack {
            language: "fre",
            title: Some("Français SDH"),
            forced: false,
            ass: false,
            cues: every(3_000, "[musique] Ligne"),
        },
        FixtureTrack {
            language: "ger",
            title: Some("Deutsch"),
            forced: false,
            ass: true,
            cues: every(4_000, "Deutsche Zeile"),
        },
    ]
}

fn srt_time(ms: u64) -> String {
    format!(
        "{:02}:{:02}:{:02},{:03}",
        ms / 3_600_000,
        ms / 60_000 % 60,
        ms / 1_000 % 60,
        ms % 1_000
    )
}

fn ass_time(ms: u64) -> String {
    format!(
        "{}:{:02}:{:02}.{:02}",
        ms / 3_600_000,
        ms / 60_000 % 60,
        ms / 1_000 % 60,
        ms % 1_000 / 10
    )
}

fn write_track(dir: &Path, n: usize, track: &FixtureTrack) -> PathBuf {
    if track.ass {
        let mut doc = String::from(
            "[Script Info]\nScriptType: v4.00+\nPlayResX: 384\nPlayResY: 288\n\n\
             [V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, \
             OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, \
             Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, \
             Encoding\nStyle: Default,Arial,16,&Hffffff,&Hffffff,&H0,&H0,0,0,0,0,100,100,0,0,1,1,\
             0,2,10,10,10,1\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, \
             MarginR, MarginV, Effect, Text\n",
        );
        for (start, end, text) in &track.cues {
            doc.push_str(&format!(
                "Dialogue: 0,{},{},Default,,0,0,0,,{{\\i1}}{text}{{\\i0}}\n",
                ass_time(*start),
                ass_time(*end)
            ));
        }
        let path = dir.join(format!("sub{n}.ass"));
        std::fs::write(&path, doc).unwrap();
        path
    } else {
        let mut doc = String::new();
        for (i, (start, end, text)) in track.cues.iter().enumerate() {
            doc.push_str(&format!(
                "{}\n{} --> {}\n{text}\n\n",
                i + 1,
                srt_time(*start),
                srt_time(*end)
            ));
        }
        let path = dir.join(format!("sub{n}.srt"));
        std::fs::write(&path, doc).unwrap();
        path
    }
}

/// Seconds of incompressible video in the clip a large fixture loops.
const NOISE_CLIP_SECS: u64 = 5;

/// The picture of a fixture.
#[derive(Clone, Copy)]
pub enum Video {
    /// A small H.264 test pattern: a few hundred kilobytes.
    Pattern,
    /// Looped random frames as MPEG-2 at `-q:v 2`, which do not compress:
    /// about 27 MB per second at 1280x720 (few, huge packets) and about
    /// 1 MB per second at 256x144 (a film's bitrate and packet count).
    Noise { width: u32, height: u32 },
}

/// A 5 s clip of random frames: looped with `-c copy` it makes a
/// multi-gigabyte container in seconds.
fn noise_clip(dir: &Path, width: u32, height: u32) -> PathBuf {
    let clip = dir.join("noise.ts");
    let status = Command::new(ffmpeg_bin())
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
        ])
        .arg(format!(
            "nullsrc=size={width}x{height}:rate=24:duration={NOISE_CLIP_SECS},\
             geq=lum='random(1)*255':cb=128:cr=128"
        ))
        .args(["-c:v", "mpeg2video", "-q:v", "2", "-threads", "2"])
        .arg(&clip)
        .status()
        .expect("spawn ffmpeg for the noise clip");
    assert!(status.success(), "ffmpeg failed to build the noise clip");
    clip
}

/// Build `<dir>/<name>` and return its path: `duration_secs` of video and
/// audio with the four subtitle streams of [`tracks`]. For [`Video::Noise`]
/// `duration_secs` should be a multiple of 5.
pub fn build(dir: &Path, name: &str, duration_secs: u64, video: Video) -> PathBuf {
    let out = dir.join(name);
    let tracks = tracks(duration_secs);
    let mut cmd = Command::new(ffmpeg_bin());
    cmd.args(["-hide_banner", "-loglevel", "error", "-y"]);
    let large = matches!(video, Video::Noise { .. });
    if let Video::Noise { width, height } = video {
        let loops = (duration_secs / NOISE_CLIP_SECS).max(1) - 1;
        cmd.args(["-stream_loop", &loops.to_string(), "-i"])
            .arg(noise_clip(dir, width, height));
    } else {
        cmd.args(["-f", "lavfi", "-i"]).arg(format!(
            "testsrc=size=320x240:rate=24:duration={duration_secs}"
        ));
    }
    cmd.args(["-f", "lavfi", "-i"])
        .arg(format!("sine=frequency=440:duration={duration_secs}"));
    for (n, track) in tracks.iter().enumerate() {
        cmd.arg("-i").arg(write_track(dir, n, track));
    }
    cmd.args(["-map", "0:v", "-map", "1:a"]);
    for n in 0..tracks.len() {
        cmd.args(["-map", &format!("{}:0", n + 2)]);
    }
    if large {
        cmd.args(["-c:v", "copy"]);
    } else {
        cmd.args([
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-pix_fmt",
            "yuv420p",
        ]);
    }
    cmd.args(["-c:a", "aac"]);
    for (n, track) in tracks.iter().enumerate() {
        cmd.args([
            format!("-c:s:{n}"),
            if track.ass { "ass" } else { "srt" }.to_string(),
            format!("-metadata:s:s:{n}"),
            format!("language={}", track.language),
        ]);
        if let Some(title) = track.title {
            cmd.args([format!("-metadata:s:s:{n}"), format!("title={title}")]);
        }
        cmd.args([
            format!("-disposition:s:{n}"),
            if track.forced { "forced" } else { "0" }.to_string(),
        ]);
    }
    let status = cmd
        .arg("-t")
        .arg(duration_secs.to_string())
        .arg(&out)
        .status()
        .expect("spawn ffmpeg for the fixture");
    assert!(
        status.success(),
        "ffmpeg failed to build the subtitle fixture"
    );
    if large {
        let _ = std::fs::remove_file(dir.join("noise.ts"));
    }
    out
}

/// The file's subtitle streams as media-core's probe stores them
/// (`subtitle_tracks_json`): `[{index, codec, language, title, forced}]`.
pub fn probe_subtitle_tracks(path: &Path) -> serde_json::Value {
    let out = Command::new(ffprobe_bin())
        .args(["-v", "error", "-print_format", "json", "-show_streams"])
        .arg(path)
        .output()
        .expect("spawn ffprobe");
    assert!(out.status.success(), "ffprobe failed on the fixture");
    let probe: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let streams = probe["streams"].as_array().cloned().unwrap_or_default();
    serde_json::Value::Array(
        streams
            .iter()
            .filter(|s| s["codec_type"] == "subtitle")
            .map(|s| {
                serde_json::json!({
                    "index": s["index"],
                    "codec": s["codec_name"],
                    "language": s["tags"]["language"],
                    "title": s["tags"]["title"],
                    "forced": s["disposition"]["forced"] == 1,
                })
            })
            .collect(),
    )
}

/// The cue windows of subtitle stream `index` as the CONTAINER times them:
/// packet `pts` / `duration` from ffprobe, relative to the file's first
/// timestamp (ffmpeg rebases every output on it; AAC priming puts it 23 ms
/// before zero in this fixture). Independent of the extraction under test.
pub fn container_cue_windows(path: &Path, index: usize) -> Vec<(u64, u64)> {
    let run = |args: &[&str]| -> String {
        let out = Command::new(ffprobe_bin())
            .args(["-v", "error"])
            .args(args)
            .arg(path)
            .output()
            .expect("spawn ffprobe");
        assert!(out.status.success(), "ffprobe failed");
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    let start: f64 = run(&["-show_entries", "format=start_time", "-of", "csv=p=0"])
        .trim()
        .parse()
        .unwrap_or(0.0);
    let ms = |secs: f64| ((secs - start) * 1000.0).round() as u64;
    run(&[
        "-select_streams",
        &index.to_string(),
        "-show_entries",
        "packet=pts_time,duration_time",
        "-of",
        "csv=p=0",
    ])
    .lines()
    .filter_map(|line| {
        let (pts, duration) = line.trim().trim_end_matches(',').split_once(',')?;
        let (pts, duration): (f64, f64) = (pts.parse().ok()?, duration.parse().ok()?);
        Some((ms(pts), ms(pts + duration)))
    })
    .collect()
}
