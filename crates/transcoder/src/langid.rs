//! Spoken-language identification for media-core's language gate.
//!
//! Why here: media-core runs in a 768 MiB container and must never decode audio
//! or load a model in-process. The transcoder already owns ffmpeg, a read-only
//! view of the same library, source-path confinement and a larger memory cap, so
//! it cuts the audio and runs whisper.cpp's `whisper-cli` as child processes.
//! media-core calls `POST /api/transcode/langid` once per file and judges the
//! answer itself; this module only reports what it heard.
//!
//! One request: probe the file's audio streams, take the default one (the first
//! audio stream when none is marked default), cut [`WINDOWS`] windows of up to
//! [`WINDOW_MS`] at 25 %, 50 % and 75 % of the runtime to 16 kHz mono WAV in
//! the temp dir, and run language detection (`-l auto -dl`) on each. Both
//! children run at `nice 19`, whisper with [`LangId::threads`] threads, and one
//! request at a time: a second concurrent request gets 503 `langid_busy`.
//! Peak memory measured for the base model: about 350 MB.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use media_core::lang_gate::{LangIdReport, WindowResult};
use media_core::launch::{self, Tool};
use serde::Deserialize;
use serde_json::Value;
use tokio::process::Command;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::keyframes::output_within;

/// Windows per file; media-core judges by a majority of these.
pub const WINDOWS: usize = 3;
/// Length of one window. Detection reads only the first 30 s anyway.
pub const WINDOW_MS: u64 = 30_000;
/// Shorter files get no detection (an `error` report instead).
pub const MIN_DURATION_MS: u64 = 60_000;
/// Wall-clock cap for the probe.
const PROBE_TIMEOUT: Duration = Duration::from_secs(30);
/// Wall-clock cap for one window decode.
const DECODE_TIMEOUT: Duration = Duration::from_secs(120);
/// Wall-clock cap for one detection.
const DETECT_TIMEOUT: Duration = Duration::from_secs(180);
/// Default whisper threads; the NAS has 6 and transcodes come first.
const DEFAULT_THREADS: u32 = 2;

/// The language-identification runner and its one-at-a-time slot.
#[derive(Debug, Clone)]
pub struct LangId {
    ffmpeg_bin: String,
    whisper_bin: Option<String>,
    model: Option<PathBuf>,
    threads: u32,
    slot: Arc<Semaphore>,
}

impl Default for LangId {
    /// Unconfigured: every request answers 503 `langid_unavailable`.
    fn default() -> Self {
        LangId::new("ffmpeg", None, None, DEFAULT_THREADS)
    }
}

/// `nice -n 19 <bin>` for whisper and tesseract: the child yields the CPU to
/// every transcode. ffmpeg and ffprobe start through [`launch`] instead.
pub(crate) fn niced(bin: &str) -> Command {
    let mut cmd = Command::new("nice");
    cmd.args(["-n", "19", bin]);
    cmd
}

impl LangId {
    pub fn new(
        ffmpeg_bin: &str,
        whisper_bin: Option<String>,
        model: Option<PathBuf>,
        threads: u32,
    ) -> Self {
        LangId {
            ffmpeg_bin: ffmpeg_bin.to_string(),
            whisper_bin,
            model,
            threads: threads.max(1),
            slot: Arc::new(Semaphore::new(1)),
        }
    }

    /// `TRANSCODER_WHISPER_BIN`, `TRANSCODER_WHISPER_MODEL` and
    /// `TRANSCODER_WHISPER_THREADS`; unset bin or model leaves it unavailable.
    pub fn from_env(ffmpeg_bin: &str) -> Self {
        let set = |k: &str| std::env::var(k).ok().filter(|v| !v.trim().is_empty());
        let threads = set("TRANSCODER_WHISPER_THREADS")
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(DEFAULT_THREADS);
        LangId::new(
            ffmpeg_bin,
            set("TRANSCODER_WHISPER_BIN"),
            set("TRANSCODER_WHISPER_MODEL").map(PathBuf::from),
            threads,
        )
    }

    /// Whether a whisper binary and an existing model file are configured.
    pub fn available(&self) -> bool {
        self.whisper_bin.is_some() && self.model.as_deref().is_some_and(Path::is_file)
    }

    /// Take the single slot, or `None` when a request is already running.
    pub fn try_slot(&self) -> Option<OwnedSemaphorePermit> {
        self.slot.clone().try_acquire_owned().ok()
    }

    /// Probe, cut and detect one file. Never panics; every failure lands in
    /// the report (`error` for the whole file, or per window).
    pub async fn identify(&self, path: &str) -> LangIdReport {
        let probe = match probe_audio(&self.ffmpeg_bin, path).await {
            Ok(p) => p,
            Err(e) => return LangIdReport::failed(e),
        };
        let mut report = LangIdReport {
            duration_ms: probe.duration_ms,
            audio_stream: Some(probe.audio_stream),
            language_tag: probe.language_tag.clone(),
            windows: Vec::new(),
            error: None,
        };
        let Some(plan) = window_plan(probe.duration_ms) else {
            report.error = Some("too_short".into());
            return report;
        };
        for (start_ms, len_ms) in plan {
            let result = self
                .detect_window(path, probe.audio_stream, start_ms, len_ms)
                .await;
            let (language, probability, error) = match result {
                Ok((lang, p)) => (Some(lang), Some(p), None),
                Err(e) => (None, None, Some(e)),
            };
            report.windows.push(WindowResult {
                start_ms,
                len_ms,
                language,
                probability,
                error,
            });
        }
        report
    }

    async fn detect_window(
        &self,
        path: &str,
        stream: usize,
        start_ms: u64,
        len_ms: u64,
    ) -> Result<(String, f32), String> {
        let (Some(whisper), Some(model)) = (self.whisper_bin.as_deref(), self.model.as_deref())
        else {
            return Err("langid_unavailable".into());
        };
        let wav = TempWav::new();
        let args = window_args(
            path,
            stream,
            start_ms,
            len_ms,
            &wav.path().to_string_lossy(),
        );
        let mut decode = launch::niced(Tool::Ffmpeg, &self.ffmpeg_bin, &args)
            .map_err(|e| format!("decode_failed: {e}"))?;
        decode.stdout(std::process::Stdio::null());
        decode.stderr(std::process::Stdio::piped());
        let out = output_within(&mut decode, DECODE_TIMEOUT)
            .await
            .ok_or_else(|| "decode_timeout".to_string())?;
        if !out.status.success() {
            return Err(format!("decode_failed: {}", first_line(&out.stderr)));
        }
        let _speech = crate::subs::generate::WHISPER_SLOT.lock().await;
        // whisper-cli: only the operator's model, our own numbers and our own
        // temp file, no caller value.
        let mut detect = niced(whisper);
        detect.arg("-m").arg(model);
        detect.args(["-l", "auto", "-dl", "-t"]);
        detect.arg(self.threads.to_string());
        detect.arg("-f").arg(wav.path());
        detect.stdout(std::process::Stdio::piped());
        detect.stderr(std::process::Stdio::piped());
        let out = output_within(&mut detect, DETECT_TIMEOUT)
            .await
            .ok_or_else(|| "detect_timeout".to_string())?;
        let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
        text.push_str(&String::from_utf8_lossy(&out.stderr));
        parse_detection(&text).ok_or_else(|| {
            if out.status.success() {
                "detect_unparsed".to_string()
            } else {
                format!("detect_failed: {}", out.status)
            }
        })
    }
}

#[derive(Debug, Deserialize)]
pub struct LangIdRequest {
    pub path: String,
}

/// The sampled track and the runtime.
#[derive(Debug, PartialEq)]
pub(crate) struct AudioProbe {
    pub(crate) duration_ms: u64,
    audio_stream: usize,
    language_tag: Option<String>,
}

/// Window starts and lengths at 25 %, 50 % and 75 % of the runtime; `None`
/// below [`MIN_DURATION_MS`].
pub fn window_plan(duration_ms: u64) -> Option<Vec<(u64, u64)>> {
    if duration_ms < MIN_DURATION_MS {
        return None;
    }
    let len = WINDOW_MS.min(duration_ms / 4);
    Some(
        (1..=WINDOWS as u64)
            .map(|k| {
                // d * k / n without overflowing on a damaged header's length.
                let n = WINDOWS as u64 + 1;
                (duration_ms / n * k + duration_ms % n * k / n, len)
            })
            .collect(),
    )
}

/// Parse `auto-detected language: he (p = 0.601493)` out of whisper-cli's
/// output.
pub fn parse_detection(text: &str) -> Option<(String, f32)> {
    let rest = text.split("auto-detected language:").nth(1)?.trim_start();
    let (lang, rest) = rest.split_once(char::is_whitespace)?;
    let p = rest.trim_start().strip_prefix("(p =")?.trim_start();
    let p: f32 = p.split(')').next()?.trim().parse().ok()?;
    let lang = lang.trim().to_ascii_lowercase();
    (!lang.is_empty() && lang.chars().all(|c| c.is_ascii_alphabetic())).then_some((lang, p))
}

async fn probe_audio(ffmpeg_bin: &str, path: &str) -> Result<AudioProbe, String> {
    let bin = crate::routes::ffprobe_bin(ffmpeg_bin);
    let mut cmd =
        launch::niced(Tool::Ffprobe, &bin, &probe_args(path)).map_err(|_| "probe_failed")?;
    cmd.stdout(std::process::Stdio::piped());
    cmd.stderr(std::process::Stdio::null());
    let out = output_within(&mut cmd, PROBE_TIMEOUT)
        .await
        .ok_or_else(|| "probe_timeout".to_string())?;
    if !out.status.success() {
        return Err("probe_failed".into());
    }
    let json: Value = serde_json::from_slice(&out.stdout).map_err(|_| "probe_unparsed")?;
    parse_probe(&json)
}

pub(crate) fn parse_probe(json: &Value) -> Result<AudioProbe, String> {
    let streams = json
        .get("streams")
        .and_then(Value::as_array)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "no_audio".to_string())?;
    let is_default = |s: &Value| {
        s.pointer("/disposition/default")
            .and_then(Value::as_i64)
            .is_some_and(|d| d == 1)
    };
    let audio_stream = streams.iter().position(is_default).unwrap_or(0);
    let language_tag = streams[audio_stream]
        .pointer("/tags/language")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());
    let duration_ms = json
        .pointer("/format/duration")
        .and_then(Value::as_str)
        .and_then(|d| d.trim().parse::<f64>().ok())
        .filter(|d| d.is_finite() && *d > 0.0)
        .map(|d| (d * 1000.0) as u64)
        .ok_or_else(|| "no_duration".to_string())?;
    Ok(AudioProbe {
        duration_ms,
        audio_stream,
        language_tag,
    })
}

/// ffprobe's arguments for the runtime and the audio streams of `path`.
pub(crate) fn probe_args(path: &str) -> Vec<String> {
    let mut a: Vec<String> = [
        "-v",
        "error",
        "-select_streams",
        "a",
        "-show_entries",
        "format=duration:stream=index:stream_disposition=default:stream_tags=language",
        "-of",
        "json",
    ]
    .map(String::from)
    .into();
    a.extend(media_core::local_input::LOCAL_INPUT.map(String::from));
    a.extend(["-i".into(), launch::file_arg(path)]);
    a
}

/// ffmpeg's arguments to cut one window of `path` to a 16 kHz mono WAV.
pub(crate) fn window_args(
    path: &str,
    stream: usize,
    start_ms: u64,
    len_ms: u64,
    wav: &str,
) -> Vec<String> {
    let mut a: Vec<String> = ["-nostdin", "-v", "error", "-y", "-ss"]
        .map(String::from)
        .into();
    a.extend([secs(start_ms), "-t".into(), secs(len_ms)]);
    a.extend(media_core::local_input::LOCAL_INPUT.map(String::from));
    a.extend(["-i".into(), launch::file_arg(path)]);
    a.extend(["-map".into(), format!("0:a:{stream}")]);
    a.extend(["-vn", "-sn", "-dn", "-ac", "1", "-ar", "16000"].map(String::from));
    a.extend(["-c:a", "pcm_s16le", "-f", "wav", wav].map(String::from));
    a
}

fn secs(ms: u64) -> String {
    format!("{}.{:03}", ms / 1000, ms % 1000)
}

pub(crate) fn first_line(stderr: &[u8]) -> String {
    String::from_utf8_lossy(stderr)
        .lines()
        .next()
        .unwrap_or("")
        .chars()
        .take(200)
        .collect()
}

/// A WAV path in the temp dir, removed on drop.
struct TempWav(PathBuf);

impl TempWav {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        TempWav(std::env::temp_dir().join(format!("langid-{}-{n}.wav", std::process::id())))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempWav {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_whisper_cli_detection_line() {
        let text =
            "whisper_init...\nwhisper_full_with_state: auto-detected language: he (p = 0.601493)\n";
        assert_eq!(parse_detection(text), Some(("he".into(), 0.601493)));
        assert_eq!(parse_detection("no line here"), None);
        assert_eq!(parse_detection("auto-detected language: en (p = x)"), None);
    }

    #[test]
    fn plan_samples_a_quarter_a_half_and_three_quarters() {
        assert_eq!(
            window_plan(1_440_000),
            Some(vec![
                (360_000, 30_000),
                (720_000, 30_000),
                (1_080_000, 30_000)
            ])
        );
        assert_eq!(
            window_plan(80_000),
            Some(vec![(20_000, 20_000), (40_000, 20_000), (60_000, 20_000)])
        );
        assert_eq!(window_plan(59_999), None);
        // Fuzz regression: a header claiming the longest length overflowed.
        assert_eq!(window_plan(u64::MAX).unwrap().len(), WINDOWS);
    }

    #[test]
    fn probe_takes_the_default_track_and_its_tag() {
        let json = json!({
            "streams": [
                { "index": 1, "disposition": { "default": 0 }, "tags": { "language": "heb" } },
                { "index": 2, "disposition": { "default": 1 }, "tags": { "language": "ENG" } }
            ],
            "format": { "duration": "1440.149000" }
        });
        assert_eq!(
            parse_probe(&json),
            Ok(AudioProbe {
                duration_ms: 1_440_149,
                audio_stream: 1,
                language_tag: Some("eng".into()),
            })
        );
    }

    #[test]
    fn probe_falls_back_to_the_first_track_and_reports_no_audio() {
        let json = json!({
            "streams": [ { "index": 1, "disposition": { "default": 0 } } ],
            "format": { "duration": "90.0" }
        });
        let probe = parse_probe(&json).unwrap();
        assert_eq!((probe.audio_stream, probe.language_tag), (0, None));
        let none = json!({ "streams": [], "format": { "duration": "90.0" } });
        assert_eq!(parse_probe(&none), Err("no_audio".into()));
    }

    #[test]
    fn unconfigured_runner_is_unavailable() {
        assert!(!LangId::default().available());
        let missing = LangId::new(
            "ffmpeg",
            Some("whisper-cli".into()),
            Some("/nonexistent/model.bin".into()),
            2,
        );
        assert!(!missing.available());
    }

    #[test]
    fn one_request_at_a_time() {
        let id = LangId::default();
        let held = id.try_slot();
        assert!(held.is_some());
        assert!(id.try_slot().is_none());
        drop(held);
        assert!(id.try_slot().is_some());
    }

    /// Write an executable shell stub.
    fn stub(dir: &Path, name: &str, body: &str) -> String {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path.to_string_lossy().into_owned()
    }

    #[tokio::test]
    async fn identify_runs_probe_decode_and_detect_per_window() {
        let tmp = tempfile::tempdir().unwrap();
        // ffprobe answers one default Hebrew-tagged-eng track; ffmpeg writes the
        // last argument (the WAV); whisper reports a language per call.
        stub(
            tmp.path(),
            "ffprobe",
            r#"echo '{"streams":[{"index":1,"disposition":{"default":1},"tags":{"language":"eng"}}],"format":{"duration":"1440.0"}}'"#,
        );
        let ffmpeg = stub(
            tmp.path(),
            "ffmpeg",
            r#"for a; do last="$a"; done; : > "$last""#,
        );
        let whisper = stub(
            tmp.path(),
            "whisper-cli",
            r#"echo "whisper_full_with_state: auto-detected language: he (p = 0.81)" >&2"#,
        );
        let model = tmp.path().join("model.bin");
        std::fs::write(&model, b"m").unwrap();
        let id = LangId::new(&ffmpeg, Some(whisper), Some(model), 2);
        assert!(id.available());
        let report = id.identify("/media/x.mkv").await;
        assert_eq!(report.error, None);
        assert_eq!(report.language_tag.as_deref(), Some("eng"));
        assert_eq!(report.duration_ms, 1_440_000);
        assert_eq!(report.windows.len(), WINDOWS);
        for w in &report.windows {
            assert_eq!(
                (w.language.as_deref(), w.probability),
                (Some("he"), Some(0.81))
            );
        }
        assert_eq!(report.windows[1].start_ms, 720_000);
        // The temp WAVs are gone.
        let left = std::fs::read_dir(std::env::temp_dir())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with(&format!("langid-{}-", std::process::id()))
            })
            .count();
        assert_eq!(left, 0);
    }

    #[tokio::test]
    async fn a_failed_decode_is_reported_per_window() {
        let tmp = tempfile::tempdir().unwrap();
        stub(
            tmp.path(),
            "ffprobe",
            r#"echo '{"streams":[{"index":1}],"format":{"duration":"600.0"}}'"#,
        );
        let ffmpeg = stub(
            tmp.path(),
            "ffmpeg",
            "echo 'Invalid data found' >&2; exit 1",
        );
        let whisper = stub(tmp.path(), "whisper-cli", "exit 0");
        let model = tmp.path().join("model.bin");
        std::fs::write(&model, b"m").unwrap();
        let report = LangId::new(&ffmpeg, Some(whisper), Some(model), 2)
            .identify("/media/x.mkv")
            .await;
        assert_eq!(report.language_tag, None);
        assert!(report.windows.iter().all(|w| w.language.is_none()
            && w.error.as_deref() == Some("decode_failed: Invalid data found")));
    }

    #[tokio::test]
    async fn a_short_file_gets_no_windows() {
        let tmp = tempfile::tempdir().unwrap();
        stub(
            tmp.path(),
            "ffprobe",
            r#"echo '{"streams":[{"index":0}],"format":{"duration":"42.0"}}'"#,
        );
        let ffmpeg = tmp.path().join("ffmpeg").to_string_lossy().into_owned();
        let report = LangId::new(&ffmpeg, None, None, 2)
            .identify("/media/x.mkv")
            .await;
        assert_eq!(report.error.as_deref(), Some("too_short"));
        assert!(report.windows.is_empty());
    }
}
