//! Convert a source file ONCE into an HLS ladder (fMP4 segments, H.264 + AAC,
//! several qualities). After this, playback is plain file serving.
//!
//! The source is an untrusted upload, so ffmpeg and ffprobe are run with
//! `-protocol_whitelist file` (no network) and a demuxer allow-list (no
//! playlist or concat "videos" that point at other files on disk).

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::process::Command;

pub const SEGMENT_SECS: u32 = 4;
const DEMUXERS: &str = "mov,matroska,mpegts,avi,mpeg";
const FORMAT_NAMES: &[&str] = &[
    "mov,mp4,m4a,3gp,3g2,mj2",
    "matroska,webm",
    "mpegts",
    "avi",
    "mpeg",
];

#[derive(Clone, Debug, PartialEq)]
pub struct Probe {
    pub width: u32,
    pub height: u32,
    pub duration_secs: f64,
    pub has_audio: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rendition {
    pub height: u32,
    pub video_kbps: u32,
}

#[derive(Debug)]
pub struct Packaged {
    /// Relative paths under the output directory (`master.m3u8`, `v0/...`).
    pub files: Vec<String>,
    pub duration_secs: i64,
    pub renditions: Vec<Rendition>,
    pub thumb: Option<PathBuf>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum PackageError {
    /// Not a video file we accept. Safe to show to the uploader.
    Unsupported,
    /// ffmpeg failed or produced nothing usable. Details go to the log.
    Failed,
}

impl PackageError {
    pub fn public_message(&self) -> &'static str {
        match self {
            PackageError::Unsupported => "not a supported video file",
            PackageError::Failed => "conversion failed",
        }
    }
}

const LADDER: &[Rendition] = &[
    Rendition {
        height: 1080,
        video_kbps: 5000,
    },
    Rendition {
        height: 720,
        video_kbps: 2800,
    },
    Rendition {
        height: 480,
        video_kbps: 1400,
    },
    Rendition {
        height: 360,
        video_kbps: 800,
    },
];

/// Never upscale: only rungs at or below the source height. A source smaller
/// than the lowest rung gets one rendition at its own (even) height.
pub fn ladder(source_height: u32) -> Vec<Rendition> {
    let rungs: Vec<Rendition> = LADDER
        .iter()
        .copied()
        .filter(|r| r.height <= source_height)
        .collect();
    if rungs.is_empty() {
        vec![Rendition {
            height: (source_height.max(2) / 2) * 2,
            video_kbps: 600,
        }]
    } else {
        rungs
    }
}

pub async fn probe(ffprobe: &str, input: &Path) -> Result<Probe, PackageError> {
    let out = Command::new(ffprobe)
        .args([
            "-v",
            "error",
            "-protocol_whitelist",
            "file",
            "-format_whitelist",
            DEMUXERS,
        ])
        .args([
            "-show_entries",
            "format=format_name,duration:stream=codec_type,width,height",
        ])
        .args(["-of", "json"])
        .arg(input)
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output()
        .await
        .map_err(|e| {
            tracing::error!(error = %e, "ffprobe could not be started");
            PackageError::Failed
        })?;
    if !out.status.success() {
        return Err(PackageError::Unsupported);
    }
    let v: serde_json::Value =
        serde_json::from_slice(&out.stdout).map_err(|_| PackageError::Unsupported)?;
    let format = v["format"]["format_name"].as_str().unwrap_or("");
    if !FORMAT_NAMES.contains(&format) {
        return Err(PackageError::Unsupported);
    }
    let streams = v["streams"].as_array().cloned().unwrap_or_default();
    let video = streams
        .iter()
        .find(|s| s["codec_type"] == "video")
        .ok_or(PackageError::Unsupported)?;
    let width = video["width"].as_u64().unwrap_or(0) as u32;
    let height = video["height"].as_u64().unwrap_or(0) as u32;
    let duration_secs: f64 = v["format"]["duration"]
        .as_str()
        .and_then(|d| d.parse().ok())
        .unwrap_or(0.0);
    if width == 0 || height == 0 || width > 8192 || height > 8192 || duration_secs <= 0.0 {
        return Err(PackageError::Unsupported);
    }
    Ok(Probe {
        width,
        height,
        duration_secs,
        has_audio: streams.iter().any(|s| s["codec_type"] == "audio"),
    })
}

/// The one ffmpeg run that writes every rendition. Output paths are relative:
/// run it with the output directory as the working directory.
pub fn ffmpeg_args(input: &Path, probe: &Probe, rungs: &[Rendition], preset: &str) -> Vec<String> {
    let n = rungs.len();
    let mut a: Vec<String> = ["-hide_banner", "-nostdin", "-loglevel", "error", "-y"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    a.extend(["-protocol_whitelist".into(), "file".into()]);
    a.extend(["-format_whitelist".into(), DEMUXERS.into()]);
    a.extend(["-i".into(), input.to_string_lossy().into_owned()]);

    let mut filter = format!("[0:v:0]split={n}");
    for i in 0..n {
        filter.push_str(&format!("[s{i}]"));
    }
    for (i, r) in rungs.iter().enumerate() {
        filter.push_str(&format!(";[s{i}]scale=-2:{}[v{i}]", r.height));
    }
    a.extend(["-filter_complex".into(), filter]);
    for i in 0..n {
        a.extend(["-map".into(), format!("[v{i}]")]);
        if probe.has_audio {
            a.extend(["-map".into(), "0:a:0".into()]);
        }
    }
    a.extend([
        "-c:v".into(),
        "libx264".into(),
        "-preset".into(),
        preset.into(),
        "-pix_fmt".into(),
        "yuv420p".into(),
        "-sc_threshold".into(),
        "0".into(),
        // A keyframe exactly every SEGMENT_SECS in every rendition, so the
        // segments line up and the player can switch quality at any boundary.
        "-force_key_frames".into(),
        format!("expr:gte(t,n_forced*{SEGMENT_SECS})"),
    ]);
    for (i, r) in rungs.iter().enumerate() {
        a.extend([
            format!("-b:v:{i}"),
            format!("{}k", r.video_kbps),
            format!("-maxrate:v:{i}"),
            format!("{}k", r.video_kbps * 11 / 10),
            format!("-bufsize:v:{i}"),
            format!("{}k", r.video_kbps * 2),
        ]);
    }
    if probe.has_audio {
        a.extend([
            "-c:a".into(),
            "aac".into(),
            "-b:a".into(),
            "128k".into(),
            "-ac".into(),
            "2".into(),
        ]);
    }
    let map = (0..n)
        .map(|i| {
            if probe.has_audio {
                format!("v:{i},a:{i}")
            } else {
                format!("v:{i}")
            }
        })
        .collect::<Vec<_>>()
        .join(" ");
    a.extend([
        "-f".into(),
        "hls".into(),
        "-hls_time".into(),
        SEGMENT_SECS.to_string(),
        "-hls_playlist_type".into(),
        "vod".into(),
        "-hls_segment_type".into(),
        "fmp4".into(),
        "-hls_flags".into(),
        "independent_segments".into(),
        "-hls_fmp4_init_filename".into(),
        "init.mp4".into(),
        "-hls_segment_filename".into(),
        "v%v/seg_%05d.m4s".into(),
        "-master_pl_name".into(),
        "master.m3u8".into(),
        "-var_stream_map".into(),
        map,
        "v%v/index.m3u8".into(),
    ]);
    a
}

fn list_files(root: &Path, dir: &Path, out: &mut Vec<String>) {
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.filter_map(Result::ok) {
            let p = e.path();
            if p.is_dir() {
                list_files(root, &p, out);
            } else if let Ok(rel) = p.strip_prefix(root) {
                out.push(rel.to_string_lossy().replace('\\', "/"));
            }
        }
    }
}

/// Probe, convert and thumbnail `input` into `outdir` (created fresh).
pub async fn package(
    ffmpeg: &str,
    ffprobe: &str,
    preset: &str,
    input: &Path,
    outdir: &Path,
) -> Result<Packaged, PackageError> {
    let io_fail = |e: std::io::Error| {
        tracing::error!(error = %e, "packager io error");
        PackageError::Failed
    };
    let p = probe(ffprobe, input).await?;
    let rungs = ladder(p.height);
    let _ = tokio::fs::remove_dir_all(outdir).await;
    let hls_dir = outdir.join("hls");
    for i in 0..rungs.len() {
        tokio::fs::create_dir_all(hls_dir.join(format!("v{i}")))
            .await
            .map_err(io_fail)?;
    }
    let input_abs = input.canonicalize().map_err(io_fail)?;
    let args = ffmpeg_args(&input_abs, &p, &rungs, preset);
    // Generous ceiling: 20x the running time plus ten minutes.
    let limit = Duration::from_secs((p.duration_secs as u64) * 20 + 600);
    let child = Command::new(ffmpeg)
        .args(&args)
        .current_dir(&hls_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .output();
    let out = match tokio::time::timeout(limit, child).await {
        Ok(Ok(o)) => o,
        Ok(Err(e)) => return Err(io_fail(e)),
        Err(_) => {
            tracing::error!("packaging timed out");
            return Err(PackageError::Failed);
        }
    };
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        tracing::error!(stderr = %stderr.chars().rev().take(800).collect::<String>().chars().rev().collect::<String>(), "ffmpeg failed");
        return Err(PackageError::Failed);
    }
    let mut files = Vec::new();
    list_files(&hls_dir, &hls_dir, &mut files);
    files.sort();
    let has_master = files.iter().any(|f| f == "master.m3u8");
    let has_segment = files.iter().any(|f| f.ends_with("seg_00000.m4s"));
    if !has_master || !has_segment {
        return Err(PackageError::Failed);
    }

    let thumb_path = outdir.join("thumb.jpg");
    let at = (p.duration_secs * 0.1).min(30.0);
    let thumb_ok = Command::new(ffmpeg)
        .args(["-hide_banner", "-nostdin", "-loglevel", "error", "-y"])
        .args(["-protocol_whitelist", "file", "-format_whitelist", DEMUXERS])
        .args(["-ss", &format!("{at:.2}")])
        .arg("-i")
        .arg(&input_abs)
        .args(["-frames:v", "1", "-vf", "scale=640:-2", "-q:v", "4"])
        .arg(&thumb_path)
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .status()
        .await
        .map(|s| s.success())
        .unwrap_or(false);

    Ok(Packaged {
        files,
        duration_secs: p.duration_secs.round() as i64,
        renditions: rungs,
        thumb: (thumb_ok && thumb_path.exists()).then_some(thumb_path),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ladder_never_upscales() {
        assert_eq!(ladder(1080).len(), 4);
        assert_eq!(
            ladder(720).iter().map(|r| r.height).collect::<Vec<_>>(),
            vec![720, 480, 360]
        );
        assert_eq!(
            ladder(400).iter().map(|r| r.height).collect::<Vec<_>>(),
            vec![360]
        );
        assert_eq!(
            ladder(241),
            vec![Rendition {
                height: 240,
                video_kbps: 600
            }]
        );
        assert_eq!(ladder(2160).len(), 4);
    }

    #[test]
    fn args_restrict_protocols_and_align_keyframes() {
        let p = Probe {
            width: 1280,
            height: 720,
            duration_secs: 10.0,
            has_audio: true,
        };
        let a = ffmpeg_args(Path::new("/x/source"), &p, &ladder(720), "veryfast");
        let s = a.join(" ");
        assert!(s.contains("-protocol_whitelist file"));
        assert!(s.contains("-format_whitelist mov,matroska"));
        assert!(s.contains("expr:gte(t,n_forced*4)"));
        assert!(s.contains("v:0,a:0 v:1,a:1 v:2,a:2"));
        assert!(s.contains("-hls_segment_type fmp4"));
        let silent = Probe {
            has_audio: false,
            ..p
        };
        let s = ffmpeg_args(Path::new("/x/source"), &silent, &ladder(360), "veryfast").join(" ");
        assert!(!s.contains("0:a:0") && s.contains("-var_stream_map v:0"));
    }
}
