//! A subtitle track transcribed from the file's own audio, for titles that
//! have no usable track at all.
//!
//! The image ships whisper.cpp's `whisper-cli` and the multilingual base model
//! for language identification ([`crate::langid`]); this module drives the same
//! binary to transcribe (never translate) in the spoken language.
//!
//! How one file is processed:
//!
//! 1. ffmpeg decodes the chosen audio stream in chunks of about
//!    [`CHUNK_MS`] to 16 kHz mono PCM. Each chunk is cut at the quietest point
//!    of its last [`CUT_WINDOW_MS`], so a word is not split across two runs.
//! 2. `whisper-cli` transcribes the chunk with token timestamps. Its result and
//!    a loudness envelope of the chunk are written to `resume_dir` before the
//!    next chunk starts, so a job cancelled when the night window closes loses
//!    at most one chunk; the next call picks up where it stopped.
//! 3. When every chunk is in, [`shape`] turns the raw segments into cues:
//!    hallucinated text is dropped (bracketed sound descriptions, stock
//!    phrases, repeated lines, text over silence, low-confidence text), long
//!    segments are split at sentence and clause boundaries, short fragments are
//!    merged, cue starts are snapped to the speech onset in the envelope, and
//!    text is wrapped to at most [`MAX_LINES`] lines of [`MAX_LINE_CHARS`].
//!
//! Both children run under `nice -n 19` with [`GenTools::threads`] threads, and
//! a process-wide lock lets one transcription run at a time. whisper.cpp's
//! built-in VAD (`--vad`) is deliberately not used: on v1.9.6 it did not finish
//! a one-minute clip in ten minutes on the development machine.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, UNIX_EPOCH};

use media_core::launch::{self, Tool};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{Cue, lang};
use crate::keyframes::output_within;
use crate::langid::niced;

/// Target chunk length. One chunk is the unit of lost work on cancellation.
pub const CHUNK_MS: u64 = 300_000;
/// The cut between two chunks is placed at the quietest point of this much of
/// the chunk's tail.
pub const CUT_WINDOW_MS: u64 = 30_000;
/// Longest line of a cue, in characters.
pub const MAX_LINE_CHARS: usize = 42;
/// Most lines in a cue.
pub const MAX_LINES: usize = 2;
/// Shortest cue the shaper aims for (a cue is only shorter when the next one
/// starts sooner).
pub const MIN_CUE_MS: u64 = 1_000;
/// Longest cue.
pub const MAX_CUE_MS: u64 = 7_000;

const SAMPLE_RATE: u64 = 16_000;
/// Envelope frame: 20 ms.
const FRAME_MS: u64 = 20;
const FRAME_SAMPLES: usize = (SAMPLE_RATE * FRAME_MS / 1000) as usize;
const DEFAULT_THREADS: u32 = 2;
const PROBE_TIMEOUT: Duration = Duration::from_secs(30);
const DECODE_TIMEOUT: Duration = Duration::from_secs(600);
const DETECT_TIMEOUT: Duration = Duration::from_secs(180);
/// Bumped when the stored chunk format or the whisper arguments change, so
/// stale partial work is discarded instead of mixed in.
const STATE_VERSION: u32 = 3;

/// One speech-model run at a time, process-wide: shared with
/// [`crate::langid`], which takes it per window. Held per chunk here, so
/// neither waits for the other's whole file.
pub(crate) static WHISPER_SLOT: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// The binaries and model a generation run needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GenTools {
    pub ffmpeg_bin: String,
    pub whisper_bin: String,
    pub model_path: PathBuf,
    pub threads: u32,
}

impl GenTools {
    /// From the variables [`crate::langid::LangId::from_env`] reads:
    /// `TRANSCODER_WHISPER_BIN`, `TRANSCODER_WHISPER_MODEL`,
    /// `TRANSCODER_WHISPER_THREADS` (default 2). An unset binary or model, or a
    /// model file that does not exist, is [`GenError::Unavailable`].
    pub fn from_env(ffmpeg_bin: &str) -> Result<Self, GenError> {
        let set = |k: &str| std::env::var(k).ok().filter(|v| !v.trim().is_empty());
        Self::from_parts(
            ffmpeg_bin,
            set("TRANSCODER_WHISPER_BIN"),
            set("TRANSCODER_WHISPER_MODEL"),
            set("TRANSCODER_WHISPER_THREADS"),
        )
    }

    fn from_parts(
        ffmpeg_bin: &str,
        whisper_bin: Option<String>,
        model: Option<String>,
        threads: Option<String>,
    ) -> Result<Self, GenError> {
        let whisper_bin = whisper_bin.ok_or_else(|| {
            GenError::Unavailable("TRANSCODER_WHISPER_BIN is not set".to_string())
        })?;
        let model_path = PathBuf::from(model.ok_or_else(|| {
            GenError::Unavailable("TRANSCODER_WHISPER_MODEL is not set".to_string())
        })?);
        if !model_path.is_file() {
            return Err(GenError::Unavailable(format!(
                "speech model {} does not exist",
                model_path.display()
            )));
        }
        let threads = threads
            .and_then(|v| v.trim().parse::<u32>().ok())
            .unwrap_or(DEFAULT_THREADS)
            .max(1);
        Ok(GenTools {
            ffmpeg_bin: ffmpeg_bin.to_string(),
            whisper_bin,
            model_path,
            threads,
        })
    }
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum GenError {
    /// No whisper binary or model is configured; generation cannot run here.
    #[error("subtitle generation unavailable: {0}")]
    Unavailable(String),
    #[error("the file has no audio stream to transcribe")]
    NoAudio,
    #[error("probing the file failed: {0}")]
    Probe(String),
    #[error("decoding audio failed: {0}")]
    Decode(String),
    #[error("transcription failed: {0}")]
    Whisper(String),
    #[error("the spoken language could not be determined")]
    UnknownLanguage,
    /// [`generate_only`]: something else is spoken (ISO 639-1).
    #[error("the audio is in another language ({0})")]
    OtherLanguage(String),
    #[error("resume directory: {0}")]
    Io(String),
}

/// A finished generated track.
#[derive(Debug, Clone, PartialEq)]
pub struct Generated {
    pub cues: Vec<Cue>,
    /// Spoken language, ISO 639-2/B (`eng`, `spa`) like ffprobe tags.
    pub language: String,
    /// Absolute index of the audio stream that was transcribed.
    pub audio_index: i64,
    /// Length of the audio covered by `cues`.
    pub audio_seconds: f64,
    /// Wall-clock time this call took.
    pub wall_seconds: f64,
    /// Audio transcribed by this call; the rest came from `resume_dir`.
    pub fresh_audio_seconds: f64,
}

/// Transcribe `input`'s audio into subtitle cues on the file's timeline.
///
/// `audio_index` is an absolute stream index (`None`: the default audio stream,
/// else the first). `language` is any tag [`lang`] understands (`None`: detect
/// it from the audio). `resume_dir` must be a directory private to this input;
/// it holds finished chunks between calls and is left in place on success so
/// the caller decides when to delete it. `progress` receives the completed
/// fraction, 0.0 to 1.0, after each chunk.
///
/// Dropping the returned future kills the running child and keeps every chunk
/// already written.
pub async fn generate(
    tools: &GenTools,
    input: &Path,
    audio_index: Option<i64>,
    language: Option<&str>,
    resume_dir: &Path,
    progress: impl Fn(f32),
) -> Result<Generated, GenError> {
    run(
        tools,
        input,
        audio_index,
        language,
        None,
        resume_dir,
        progress,
    )
    .await
}

/// [`generate`], but only when `expected` is the language actually spoken: the
/// audio is listened to first whatever its tag says, because a dub tagged with
/// the wrong language would otherwise be transcribed into nonsense. Anything
/// else is [`GenError::OtherLanguage`], after at most a few short windows.
pub async fn generate_only(
    tools: &GenTools,
    input: &Path,
    audio_index: Option<i64>,
    expected: &str,
    resume_dir: &Path,
    progress: impl Fn(f32),
) -> Result<Generated, GenError> {
    let expected = Some(expected);
    run(
        tools,
        input,
        audio_index,
        None,
        expected,
        resume_dir,
        progress,
    )
    .await
}

async fn run(
    tools: &GenTools,
    input: &Path,
    audio_index: Option<i64>,
    language: Option<&str>,
    expected: Option<&str>,
    resume_dir: &Path,
    progress: impl Fn(f32),
) -> Result<Generated, GenError> {
    let started = Instant::now();
    let probe = probe_audio(&tools.ffmpeg_bin, input, audio_index).await?;
    let io = |e: std::io::Error| GenError::Io(e.to_string());
    std::fs::create_dir_all(resume_dir).map_err(io)?;

    let requested = match language {
        Some(tag) => Some(lang::to_iso639_1(tag).ok_or(GenError::UnknownLanguage)?),
        None => None,
    };
    let identity = Identity::of(tools, input, probe.index)?;
    let mut meta = match read_json::<Meta>(&resume_dir.join("meta.json")) {
        Some(m) if m.identity == identity && requested.is_none_or(|l| l == m.language) => m,
        _ => {
            clear(resume_dir);
            let _slot = WHISPER_SLOT.lock().await;
            let language = match requested {
                Some(l) => l.to_string(),
                None => detect_language(tools, input, &probe, resume_dir).await?,
            };
            let m = Meta { identity, language };
            write_json(&resume_dir.join("meta.json"), &m).map_err(io)?;
            m
        }
    };
    // Normalise whatever a previous run stored.
    meta.language = lang::to_iso639_1(&meta.language)
        .ok_or(GenError::UnknownLanguage)?
        .to_string();
    if let Some(expected) = expected
        && lang::to_iso639_1(expected) != Some(meta.language.as_str())
    {
        return Err(GenError::OtherLanguage(meta.language));
    }

    let mut chunks: Vec<Chunk> = Vec::new();
    let mut pos_ms = 0u64;
    let mut fresh_ms = 0u64;
    loop {
        let n = chunks.len();
        let stored = resume_dir.join(format!("chunk-{n:05}.json"));
        let chunk = match read_json::<Chunk>(&stored).filter(|c| c.start_ms == pos_ms) {
            Some(c) => c,
            None => {
                let _slot = WHISPER_SLOT.lock().await;
                let pcm = decode(tools, input, probe.index, pos_ms, CHUNK_MS).await?;
                if pcm.len() < FRAME_SAMPLES * 10 {
                    break;
                }
                // A short read is the end of the stream; otherwise cut at a pause.
                let full = pcm.len() as u64 >= (CHUNK_MS - 1000) * SAMPLE_RATE / 1000;
                let env = envelope(&pcm);
                let keep = if full { quiet_cut(&env) } else { env.len() };
                let samples = (keep * FRAME_SAMPLES).min(pcm.len());
                let segments =
                    transcribe(tools, &pcm[..samples], &meta.language, resume_dir).await?;
                let len_ms = samples as u64 * 1000 / SAMPLE_RATE;
                let c = Chunk {
                    start_ms: pos_ms,
                    end_ms: pos_ms + len_ms,
                    last: !full,
                    segments,
                    env: env[..keep.min(env.len())].to_vec(),
                };
                write_json(&stored, &c).map_err(io)?;
                fresh_ms += len_ms;
                c
            }
        };
        pos_ms = chunk.end_ms;
        let last = chunk.last;
        chunks.push(chunk);
        if probe.duration_ms > 0 {
            progress((pos_ms as f32 / probe.duration_ms as f32).min(if last { 1.0 } else { 0.99 }));
        }
        if last {
            break;
        }
    }
    progress(1.0);
    let cues = shape(&chunks);
    Ok(Generated {
        cues,
        language: lang::to_iso639_2b(&meta.language)
            .unwrap_or("und")
            .to_string(),
        audio_index: probe.index,
        audio_seconds: pos_ms as f64 / 1000.0,
        wall_seconds: started.elapsed().as_secs_f64(),
        fresh_audio_seconds: fresh_ms as f64 / 1000.0,
    })
}

// ---------------------------------------------------------------------------
// Resume state
// ---------------------------------------------------------------------------

/// What a stored partial run was made from. Any difference discards it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Identity {
    version: u32,
    size: u64,
    mtime_ms: u64,
    audio_index: i64,
    model: String,
    model_size: u64,
    chunk_ms: u64,
}

impl Identity {
    fn of(tools: &GenTools, input: &Path, audio_index: i64) -> Result<Self, GenError> {
        let md = std::fs::metadata(input).map_err(|e| GenError::Probe(e.to_string()))?;
        let mtime_ms = md
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_millis() as u64);
        Ok(Identity {
            version: STATE_VERSION,
            size: md.len(),
            mtime_ms,
            audio_index,
            model: tools
                .model_path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default(),
            model_size: std::fs::metadata(&tools.model_path).map_or(0, |m| m.len()),
            chunk_ms: CHUNK_MS,
        })
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct Meta {
    identity: Identity,
    /// ISO 639-1, as passed to the model.
    language: String,
}

/// One transcribed stretch of audio. Times inside are relative to `start_ms`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Chunk {
    start_ms: u64,
    end_ms: u64,
    /// The stream ended inside this chunk.
    last: bool,
    segments: Vec<Seg>,
    /// Loudness per [`FRAME_MS`] frame, dBFS rounded (−100..=0).
    env: Vec<i8>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Seg {
    t0: u64,
    t1: u64,
    text: String,
    tokens: Vec<Tok>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Tok {
    t0: u64,
    t1: u64,
    text: String,
    p: f32,
    /// When the token ends, from attention alignment; `None` if not computed.
    #[serde(default)]
    dtw: Option<u64>,
}

fn read_json<T: for<'de> Deserialize<'de>>(path: &Path) -> Option<T> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

/// Write-then-rename, so a kill mid-write never leaves a half chunk.
fn write_json<T: Serialize>(path: &Path, value: &T) -> std::io::Result<()> {
    let tmp = path.with_extension("tmp");
    std::fs::write(
        &tmp,
        serde_json::to_vec(value).map_err(std::io::Error::other)?,
    )?;
    std::fs::rename(&tmp, path)
}

/// Remove this module's own files (and nothing else) from the resume dir.
fn clear(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if name == "meta.json" || name.starts_with("chunk-") || name.starts_with("work.") {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

// ---------------------------------------------------------------------------
// Children
// ---------------------------------------------------------------------------

fn first_line(stderr: &[u8]) -> String {
    String::from_utf8_lossy(stderr)
        .lines()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("")
        .chars()
        .take(200)
        .collect()
}

#[derive(Debug, PartialEq)]
struct AudioProbe {
    /// Absolute stream index.
    index: i64,
    duration_ms: u64,
}

pub(crate) fn probe_args(input: &str) -> Vec<String> {
    let mut a = [
        "-v",
        "error",
        "-select_streams",
        "a",
        "-show_entries",
        "format=duration:stream=index,duration:stream_disposition=default",
        "-of",
        "json",
    ]
    .map(String::from)
    .to_vec();
    a.extend(media_core::local_input::LOCAL_INPUT.map(String::from));
    a.extend(["-i".into(), launch::file_arg(input)]);
    a
}

async fn probe_audio(
    ffmpeg_bin: &str,
    input: &Path,
    wanted: Option<i64>,
) -> Result<AudioProbe, GenError> {
    let bin = crate::routes::ffprobe_bin(ffmpeg_bin);
    let mut cmd = launch::niced(Tool::Ffprobe, &bin, &probe_args(&input.to_string_lossy()))
        .map_err(|e| GenError::Probe(e.to_string()))?;
    cmd.stdout(std::process::Stdio::piped());
    cmd.stderr(std::process::Stdio::piped());
    let out = output_within(&mut cmd, PROBE_TIMEOUT)
        .await
        .ok_or_else(|| GenError::Probe("ffprobe timed out or could not start".into()))?;
    if !out.status.success() {
        return Err(GenError::Probe(first_line(&out.stderr)));
    }
    let json: Value =
        serde_json::from_slice(&out.stdout).map_err(|e| GenError::Probe(e.to_string()))?;
    parse_probe(&json, wanted)
}

fn parse_probe(json: &Value, wanted: Option<i64>) -> Result<AudioProbe, GenError> {
    let streams = json
        .get("streams")
        .and_then(Value::as_array)
        .filter(|s| !s.is_empty())
        .ok_or(GenError::NoAudio)?;
    let index_of = |s: &Value| s.get("index").and_then(Value::as_i64);
    let stream = match wanted {
        Some(w) => streams
            .iter()
            .find(|s| index_of(s) == Some(w))
            .ok_or(GenError::NoAudio)?,
        None => streams
            .iter()
            .find(|s| s.pointer("/disposition/default").and_then(Value::as_i64) == Some(1))
            .unwrap_or(&streams[0]),
    };
    let secs = |v: Option<&Value>| {
        v.and_then(Value::as_str)
            .and_then(|d| d.trim().parse::<f64>().ok())
            .filter(|d| d.is_finite() && *d > 0.0)
    };
    let duration = secs(json.pointer("/format/duration")).or_else(|| secs(stream.get("duration")));
    Ok(AudioProbe {
        index: index_of(stream).ok_or(GenError::NoAudio)?,
        // Unknown duration only costs the progress fraction.
        duration_ms: duration.map_or(0, |d| (d * 1000.0) as u64),
    })
}

/// The arguments of [`decode`].
pub(crate) fn decode_args(input: &str, index: i64, start_ms: u64, len_ms: u64) -> Vec<String> {
    let secs = |ms: u64| format!("{}.{:03}", ms / 1000, ms % 1000);
    let mut a = ["-nostdin", "-v", "error", "-ss"]
        .map(String::from)
        .to_vec();
    a.extend([secs(start_ms), "-t".into(), secs(len_ms)]);
    a.extend(media_core::local_input::LOCAL_INPUT.map(String::from));
    a.extend(["-i".into(), launch::file_arg(input)]);
    a.extend(["-map".into(), format!("0:{index}")]);
    a.extend(
        [
            "-vn",
            "-sn",
            "-dn",
            "-af",
            "aresample=async=1:first_pts=0",
            "-ac",
            "1",
            "-ar",
            "16000",
            "-c:a",
            "pcm_s16le",
            "-f",
            "s16le",
            "pipe:1",
        ]
        .map(String::from),
    );
    a.extend(crate::args::clock_anchor(input));
    a
}

/// Decode `len_ms` of one audio stream from `start_ms` to 16 kHz mono samples.
/// `aresample=async=1:first_pts=0` pads a stream that starts late, so sample 0
/// is always container time `start_ms`.
async fn decode(
    tools: &GenTools,
    input: &Path,
    index: i64,
    start_ms: u64,
    len_ms: u64,
) -> Result<Vec<i16>, GenError> {
    let args = decode_args(&input.to_string_lossy(), index, start_ms, len_ms);
    let mut cmd = launch::niced(Tool::Ffmpeg, &tools.ffmpeg_bin, &args)
        .map_err(|e| GenError::Decode(e.to_string()))?;
    cmd.stdout(std::process::Stdio::piped());
    cmd.stderr(std::process::Stdio::piped());
    let out = output_within(&mut cmd, DECODE_TIMEOUT)
        .await
        .ok_or_else(|| GenError::Decode("ffmpeg timed out or could not start".into()))?;
    if !out.status.success() {
        return Err(GenError::Decode(first_line(&out.stderr)));
    }
    let max = (len_ms * SAMPLE_RATE / 1000) as usize;
    Ok(out
        .stdout
        .chunks_exact(2)
        .take(max)
        .map(|b| i16::from_le_bytes([b[0], b[1]]))
        .collect())
}

fn write_wav(path: &Path, pcm: &[i16]) -> std::io::Result<()> {
    let data_len = (pcm.len() * 2) as u32;
    let mut buf = Vec::with_capacity(44 + pcm.len() * 2);
    buf.extend_from_slice(b"RIFF");
    buf.extend_from_slice(&(36 + data_len).to_le_bytes());
    buf.extend_from_slice(b"WAVEfmt ");
    buf.extend_from_slice(&16u32.to_le_bytes());
    buf.extend_from_slice(&1u16.to_le_bytes()); // PCM
    buf.extend_from_slice(&1u16.to_le_bytes()); // mono
    buf.extend_from_slice(&(SAMPLE_RATE as u32).to_le_bytes());
    buf.extend_from_slice(&(SAMPLE_RATE as u32 * 2).to_le_bytes());
    buf.extend_from_slice(&2u16.to_le_bytes());
    buf.extend_from_slice(&16u16.to_le_bytes());
    buf.extend_from_slice(b"data");
    buf.extend_from_slice(&data_len.to_le_bytes());
    for s in pcm {
        buf.extend_from_slice(&s.to_le_bytes());
    }
    std::fs::write(path, buf)
}

/// Removes the working files when a run ends or is dropped.
struct Work(PathBuf);

impl Work {
    fn wav(&self) -> PathBuf {
        self.0.join("work.wav")
    }
    fn out_base(&self) -> PathBuf {
        self.0.join("work.out")
    }
    fn out_json(&self) -> PathBuf {
        self.0.join("work.out.json")
    }
}

impl Drop for Work {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(self.wav());
        let _ = std::fs::remove_file(self.out_json());
    }
}

/// Run whisper over one chunk and return its segments with token timings.
async fn transcribe(
    tools: &GenTools,
    pcm: &[i16],
    language: &str,
    dir: &Path,
) -> Result<Vec<Seg>, GenError> {
    let work = Work(dir.to_path_buf());
    write_wav(&work.wav(), pcm).map_err(|e| GenError::Io(e.to_string()))?;
    let mut cmd = niced(&tools.whisper_bin);
    cmd.arg("-m").arg(&tools.model_path);
    cmd.arg("-t").arg(tools.threads.to_string());
    cmd.arg("-l").arg(language);
    // Full JSON carries per-token times and probabilities. No carried text
    // context (`-mc 0`): a hallucinated line cannot seed the next window.
    cmd.args(["-oj", "-ojf", "-np", "-mc", "0"]);
    // Token end times from the decoder's cross-attention (DTW) are accurate to
    // a few tens of milliseconds where the default timestamps drift by
    // seconds after a non-speech stretch. It needs the alignment heads of the
    // exact model and flash attention off.
    if let Some(preset) = dtw_preset(&tools.model_path) {
        cmd.args(["-dtw", preset, "-nfa"]);
    }
    cmd.arg("-of").arg(work.out_base());
    cmd.arg("-f").arg(work.wav());
    cmd.stdout(std::process::Stdio::null());
    cmd.stderr(std::process::Stdio::piped());
    // Far beyond any healthy run: the slowest measured was 1/4 real time.
    let audio = Duration::from_millis(pcm.len() as u64 * 1000 / SAMPLE_RATE);
    let limit = Duration::from_secs(600) + audio * 4;
    let out = output_within(&mut cmd, limit)
        .await
        .ok_or_else(|| GenError::Whisper("whisper timed out or could not start".into()))?;
    if !out.status.success() {
        return Err(GenError::Whisper(format!(
            "{}: {}",
            out.status,
            first_line(&out.stderr)
        )));
    }
    let raw = std::fs::read(work.out_json()).map_err(|e| GenError::Whisper(e.to_string()))?;
    // A multi-byte character split across two tokens is invalid UTF-8 inside
    // each token; lossy decoding keeps the document parseable.
    let json: Value = serde_json::from_str(&String::from_utf8_lossy(&raw))
        .map_err(|e| GenError::Whisper(format!("unreadable output: {e}")))?;
    Ok(parse_whisper_json(&json))
}

/// whisper.cpp's alignment-heads preset for a stock model file name
/// (`ggml-base.bin`, `ggml-small.en-q5_1.bin`, `ggml-large-v3-turbo.bin`).
/// `None` for anything else: token times then fall back to the coarse ones.
fn dtw_preset(model: &Path) -> Option<&'static str> {
    let name = model.file_name()?.to_str()?.to_lowercase();
    let name = name.strip_prefix("ggml-")?.strip_suffix(".bin")?;
    // Drop a quantisation suffix.
    let name = match name.rsplit_once("-q") {
        Some((base, q)) if q.chars().next().is_some_and(|c| c.is_ascii_digit()) => base,
        _ => name,
    };
    Some(match name {
        "tiny" => "tiny",
        "tiny.en" => "tiny.en",
        "base" => "base",
        "base.en" => "base.en",
        "small" => "small",
        "small.en" => "small.en",
        "medium" => "medium",
        "medium.en" => "medium.en",
        "large-v1" => "large.v1",
        "large-v2" => "large.v2",
        "large-v3" => "large.v3",
        "large-v3-turbo" => "large.v3.turbo",
        _ => return None,
    })
}

fn parse_whisper_json(json: &Value) -> Vec<Seg> {
    let ms = |v: &Value, key: &str| {
        v.pointer(&format!("/offsets/{key}"))
            .and_then(Value::as_i64)
            .map_or(0, |n| n.max(0) as u64)
    };
    json.get("transcription")
        .and_then(Value::as_array)
        .map(|segs| {
            segs.iter()
                .map(|s| Seg {
                    t0: ms(s, "from"),
                    t1: ms(s, "to"),
                    text: s
                        .get("text")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    tokens: s
                        .get("tokens")
                        .and_then(Value::as_array)
                        .map(|toks| {
                            toks.iter()
                                .map(|t| Tok {
                                    t0: ms(t, "from"),
                                    t1: ms(t, "to"),
                                    text: t
                                        .get("text")
                                        .and_then(Value::as_str)
                                        .unwrap_or("")
                                        .to_string(),
                                    p: t.get("p").and_then(Value::as_f64).unwrap_or(0.0) as f32,
                                    // Centiseconds; −1 when not computed.
                                    dtw: t
                                        .get("t_dtw")
                                        .and_then(Value::as_i64)
                                        .filter(|d| *d >= 0)
                                        .map(|d| d as u64 * 10),
                                })
                                .collect()
                        })
                        .unwrap_or_default(),
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Detect the spoken language from the most speech-like half minutes of the
/// file's start, middle and first quarter, stopping once the answer is clear.
async fn detect_language(
    tools: &GenTools,
    input: &Path,
    probe: &AudioProbe,
    dir: &Path,
) -> Result<String, GenError> {
    let d = probe.duration_ms;
    let mut starts = vec![0u64];
    for at in [d / 2, d / 4, d * 3 / 4] {
        if at >= CHUNK_MS && !starts.contains(&at) {
            starts.push(at);
        }
    }
    let mut votes: Vec<(String, f32)> = Vec::new();
    for start in starts {
        let pcm = decode(tools, input, probe.index, start, CHUNK_MS).await?;
        let env = envelope(&pcm);
        for frame in speechiest_windows(&env, 2) {
            let from = frame * FRAME_SAMPLES;
            let to = (from + 30 * SAMPLE_RATE as usize).min(pcm.len());
            if to <= from + SAMPLE_RATE as usize {
                continue;
            }
            let work = Work(dir.to_path_buf());
            write_wav(&work.wav(), &pcm[from..to]).map_err(|e| GenError::Io(e.to_string()))?;
            let mut cmd = niced(&tools.whisper_bin);
            cmd.arg("-m").arg(&tools.model_path);
            cmd.args(["-l", "auto", "-dl", "-t"]);
            cmd.arg(tools.threads.to_string());
            cmd.arg("-f").arg(work.wav());
            cmd.stdout(std::process::Stdio::piped());
            cmd.stderr(std::process::Stdio::piped());
            let Some(out) = output_within(&mut cmd, DETECT_TIMEOUT).await else {
                continue;
            };
            let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
            text.push_str(&String::from_utf8_lossy(&out.stderr));
            if let Some((l, p)) = crate::langid::parse_detection(&text) {
                match votes.iter_mut().find(|(v, _)| *v == l) {
                    Some(v) => v.1 += p,
                    None => votes.push((l, p)),
                }
            }
        }
        votes.sort_by(|a, b| b.1.total_cmp(&a.1));
        // Two agreeing confident windows, or one near-certain one.
        if votes.first().is_some_and(|(_, p)| *p >= 0.9) {
            break;
        }
    }
    votes
        .first()
        .and_then(|(l, _)| lang::to_iso639_1(l))
        .map(str::to_string)
        .ok_or(GenError::UnknownLanguage)
}

/// Frame offsets of the `n` non-overlapping 30 s windows whose loudness moves
/// most from frame to frame: speech swings between syllables and pauses, music
/// and noise are steadier, silence does not move at all.
fn speechiest_windows(env: &[i8], n: usize) -> Vec<usize> {
    let win = (30_000 / FRAME_MS) as usize;
    if env.len() <= win {
        return vec![0];
    }
    let mut scored: Vec<(f64, usize)> = (0..=env.len() - win)
        .step_by(win / 2)
        .map(|at| {
            let w = &env[at..at + win];
            let moved: i64 = w
                .windows(2)
                .map(|p| (p[1] as i64 - p[0] as i64).abs())
                .sum();
            (moved as f64, at)
        })
        .collect();
    scored.sort_by(|a, b| b.0.total_cmp(&a.0));
    let mut picked: Vec<usize> = Vec::new();
    for (_, at) in scored {
        if picked.iter().all(|p| p.abs_diff(at) >= win) {
            picked.push(at);
            if picked.len() == n {
                break;
            }
        }
    }
    picked
}

// ---------------------------------------------------------------------------
// Loudness envelope
// ---------------------------------------------------------------------------

/// RMS loudness per 20 ms frame in dBFS, rounded and clamped to −100..=0.
fn envelope(pcm: &[i16]) -> Vec<i8> {
    pcm.chunks(FRAME_SAMPLES)
        .map(|f| {
            let sum: f64 = f.iter().map(|s| (*s as f64) * (*s as f64)).sum();
            let rms = (sum / f.len() as f64).sqrt() / 32768.0;
            (20.0 * rms.max(1e-5).log10()).round().clamp(-100.0, 0.0) as i8
        })
        .collect()
}

/// Frame at which to end a full chunk: the centre of the quietest 400 ms in
/// its last [`CUT_WINDOW_MS`].
fn quiet_cut(env: &[i8]) -> usize {
    let span = (400 / FRAME_MS) as usize;
    let window = (CUT_WINDOW_MS / FRAME_MS) as usize;
    if env.len() <= window.max(span) {
        return env.len();
    }
    let from = env.len() - window;
    let mut best = (i64::MAX, env.len());
    for at in from..=env.len() - span {
        let sum: i64 = env[at..at + span].iter().map(|v| *v as i64).sum();
        if sum < best.0 {
            best = (sum, at + span / 2);
        }
    }
    best.1
}

/// The whole programme's envelope with the level above which a frame counts as
/// sound rather than background.
struct Loudness {
    env: Vec<i8>,
    active_db: i8,
}

impl Loudness {
    fn new(env: Vec<i8>) -> Self {
        let mut sorted = env.clone();
        sorted.sort_unstable();
        let pct = |p: usize| sorted.get(sorted.len() * p / 100).copied().unwrap_or(-100);
        // Background: the 5th percentile. Loud: the 95th. A frame is active
        // when it is clearly above the background and within 35 dB of loud;
        // a programme with no quiet at all is active throughout.
        let floor = pct(5).max(-90) as i32;
        let loud = pct(95) as i32;
        let active_db = (floor + 10).max(loud - 35).min(loud - 6).max(-70) as i8;
        Loudness { env, active_db }
    }

    fn frame(ms: u64) -> usize {
        (ms / FRAME_MS) as usize
    }

    fn active(&self, frame: usize) -> bool {
        self.env.get(frame).is_some_and(|v| *v >= self.active_db)
    }

    /// Share of active frames in `[t0, t1)`.
    fn activity(&self, t0: u64, t1: u64) -> f32 {
        let (a, b) = (Self::frame(t0), Self::frame(t1).min(self.env.len()));
        if b <= a {
            return 1.0;
        }
        (a..b).filter(|f| self.active(*f)).count() as f32 / (b - a) as f32
    }

    /// The speech onset nearest to `t`: the first active frame after at least
    /// 160 ms of background, searched from 600 ms before to 800 ms after.
    /// `None` when there is no clean onset (speech over music, mid-phrase).
    fn onset_near(&self, t: u64) -> Option<u64> {
        let quiet = (160 / FRAME_MS) as usize;
        let from = Self::frame(t.saturating_sub(600));
        let to = Self::frame(t + 800).min(self.env.len());
        let mut best: Option<u64> = None;
        for f in from.max(quiet)..to {
            // Sustained sound, not a click: 3 of the next 4 frames active.
            let sustained = (f..f + 4).filter(|g| self.active(*g)).count() >= 3;
            if self.active(f) && sustained && (f - quiet..f).all(|g| !self.active(g)) {
                let at = f as u64 * FRAME_MS;
                if best.is_none_or(|b| at.abs_diff(t) < b.abs_diff(t)) {
                    best = Some(at);
                }
            }
        }
        best
    }
}

// ---------------------------------------------------------------------------
// Shaping
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
struct Word {
    t0: u64,
    t1: u64,
    /// Without surrounding spaces.
    text: String,
    /// Joins to the previous word without a space (scripts without spaces).
    glued: bool,
    p: f32,
}

/// A run of words that will become one cue.
#[derive(Debug, Clone, PartialEq)]
struct Unit {
    words: Vec<Word>,
}

impl Unit {
    fn t0(&self) -> u64 {
        self.words.first().map_or(0, |w| w.t0)
    }
    fn t1(&self) -> u64 {
        self.words.last().map_or(0, |w| w.t1)
    }
    fn text(&self) -> String {
        join(&self.words)
    }
    fn mean_p(&self) -> f32 {
        self.words.iter().map(|w| w.p).sum::<f32>() / self.words.len().max(1) as f32
    }
}

fn join(words: &[Word]) -> String {
    let mut s = String::new();
    for w in words {
        if !s.is_empty() && !w.glued {
            s.push(' ');
        }
        s.push_str(&w.text);
    }
    s
}

/// Turn every chunk's raw segments into finished cues on the file's timeline.
fn shape(chunks: &[Chunk]) -> Vec<Cue> {
    let mut env = Vec::new();
    let mut units = Vec::new();
    for c in chunks {
        // Chunks are contiguous; keep the envelope index equal to time.
        env.resize((c.start_ms / FRAME_MS) as usize, -100);
        env.extend_from_slice(&c.env);
        for s in &c.segments {
            let words = strip_bracketed(words_of(s, c.start_ms));
            if !words.is_empty() {
                units.push(Unit { words });
            }
        }
    }
    let loud = Loudness::new(env);
    let units = drop_hallucinations(units, &loud);
    let mut out = Vec::new();
    for u in units {
        split_unit(u, &mut out);
    }
    let units = merge_fragments(out);
    time_and_wrap(units, &loud)
}

fn is_special(token: &str) -> bool {
    let t = token.trim();
    t.starts_with("[_") || t.starts_with("<|")
}

/// Group a segment's tokens into words with absolute times.
fn words_of(seg: &Seg, base_ms: u64) -> Vec<Word> {
    let toks: Vec<&Tok> = seg.tokens.iter().filter(|t| !is_special(&t.text)).collect();
    let broken = toks.iter().any(|t| t.text.contains('\u{fffd}'));
    let mut words: Vec<Word> = Vec::new();
    if toks.is_empty() || broken {
        // No usable token timing: spread the segment text evenly by length.
        let parts: Vec<&str> = seg.text.split_whitespace().collect();
        let total: usize = parts.iter().map(|p| p.chars().count() + 1).sum();
        let span = seg.t1.saturating_sub(seg.t0);
        let mut done = 0usize;
        for p in parts {
            let len = p.chars().count() + 1;
            let at = |n: usize| seg.t0 + span * n as u64 / total.max(1) as u64;
            words.push(Word {
                t0: base_ms + at(done),
                t1: base_ms + at(done + len),
                text: p.to_string(),
                glued: false,
                p: 0.7,
            });
            done += len;
        }
        return words;
    }
    // With aligned token ends, a word runs from the end of the token before
    // it (or, after a pause, from a plausible length before its own first
    // token's end) to the end of its last letter token. Punctuation tokens
    // soak up the pause that follows and do not extend the word.
    let aligned = toks.iter().all(|t| t.dtw.is_some());
    // The previous segment's last token is not visible here; the length
    // estimate bounds the first word instead.
    let mut prev_end = 0u64;
    let mut counts: Vec<u32> = Vec::new();
    for t in toks {
        let starts_word = t.text.starts_with(' ');
        let text = t.text.trim();
        if text.is_empty() {
            continue;
        }
        let punct_only = text.chars().all(|c| !c.is_alphanumeric());
        let (t0, t1) = match t.dtw {
            Some(end) if aligned => {
                let est = 120 + 80 * text.chars().count() as u64;
                let start = prev_end.max(end.saturating_sub(est.min(900))).min(end);
                prev_end = end;
                (start, end)
            }
            _ => {
                let t0 = t.t0.clamp(seg.t0, seg.t1.max(seg.t0));
                (t0, t.t1.clamp(t0, seg.t1.max(t0)))
            }
        };
        // A token of a spaceless script (CJK, Thai) is its own, glued word, so
        // such text can still be split into cues and wrapped.
        let spaceless = text.chars().any(is_spaceless_script);
        let append = !starts_word && (punct_only || !spaceless);
        match words.last_mut() {
            Some(w) if append => {
                w.text.push_str(text);
                if !punct_only {
                    w.t1 = w.t1.max(t1);
                    let n = counts.last_mut().expect("one count per word");
                    w.p = (w.p * *n as f32 + t.p) / (*n + 1) as f32;
                    *n += 1;
                } else if !aligned {
                    w.t1 = w.t1.max(t1);
                }
            }
            prev => {
                let glued = !starts_word && prev.is_some();
                words.push(Word {
                    t0,
                    t1,
                    text: text.to_string(),
                    glued,
                    p: t.p,
                });
                counts.push(1);
            }
        }
    }
    // Token times are not guaranteed monotonic.
    let mut floor = 0;
    for w in &mut words {
        w.t0 = w.t0.max(floor);
        w.t1 = w.t1.max(w.t0);
        floor = w.t0;
        w.t0 += base_ms;
        w.t1 += base_ms;
    }
    words
}

fn is_spaceless_script(c: char) -> bool {
    matches!(c as u32,
        0x0E00..=0x0EFF      // Thai, Lao
        | 0x1000..=0x109F    // Myanmar
        | 0x1780..=0x17FF    // Khmer
        | 0x3040..=0x30FF    // Hiragana, Katakana
        | 0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xF900..=0xFAFF // CJK
    )
}

/// Remove sound descriptions the model writes for non-speech: `(upbeat music)`,
/// `[BLANK_AUDIO]`, `*laughs*`, and music-note lines.
fn strip_bracketed(words: Vec<Word>) -> Vec<Word> {
    // State is per segment (this runs once per segment), so an unclosed
    // bracket cannot swallow the rest of the programme.
    let mut depth = 0i32;
    let mut toggled = false;
    let mut out: Vec<Word> = Vec::with_capacity(words.len());
    for w in words {
        let mut keep = depth == 0 && !toggled;
        for c in w.text.chars() {
            match c {
                '(' | '[' | '（' | '【' => {
                    depth += 1;
                    keep = false;
                }
                ')' | ']' | '）' | '】' => depth = (depth - 1).max(0),
                '*' | '\u{2669}' | '\u{266A}' | '\u{266B}' | '\u{266C}' => {
                    toggled = !toggled;
                    keep = false;
                }
                _ => {}
            }
        }
        if !keep {
            continue;
        }
        // Punctuation left behind by a removed description joins the word
        // before it, or goes.
        if w.text.chars().all(|c| ".,!?…;:-".contains(c)) {
            if let Some(prev) = out.last_mut()
                && !w.text.contains('-')
                && !ends_sentence(&prev.text)
            {
                prev.text.push_str(&w.text);
            }
            continue;
        }
        out.push(w);
    }
    out
}

/// Lower-case letters and digits only, single spaces: the form stock phrases
/// and repeats are compared in.
fn normalise(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars().flat_map(char::to_lowercase) {
        if c.is_alphanumeric() {
            out.push(c);
        } else if !out.ends_with(' ') && !out.is_empty() {
            out.push(' ');
        }
    }
    out.trim_end().to_string()
}

/// Text the model produces over silence, music or credits because its training
/// captions ended that way. Never real dialogue worth keeping.
const BOILERPLATE: &[&str] = &[
    "thanks for watching",
    "thank you for watching",
    "thank you so much for watching",
    "thanks for listening",
    "please subscribe",
    "like and subscribe",
    "subscribe to my channel",
    "subscribe to our channel",
    "don t forget to subscribe",
    "see you in the next video",
    "subtitles by",
    "subtitled by",
    "captions by",
    "captioned by",
    "transcribed by",
    "translated by",
    "amara org",
    "www ",
    "http",
    "all rights reserved",
    "subtítulos realizados por",
    "subtitulos realizados por",
    "subtítulos por",
    "subtítulos de la comunidad",
    "gracias por ver",
    "suscríbete",
    "suscribete",
    "sous titres réalisés par",
    "sous titres par",
    "sous titrage",
    "merci d avoir regardé",
    "merci d avoir regarde",
    "abonnez vous",
    "untertitel der amara",
    "untertitel von",
    "untertitel im auftrag",
    "untertitelung",
    "vielen dank fürs zuschauen",
    "legendas pela comunidade",
    "legendas por",
    "obrigado por assistir",
    "sottotitoli creati dalla",
    "sottotitoli e revisione",
    "sottotitoli a cura di",
    "grazie per la visione",
    "ondertitels ingediend",
    "ondertiteling",
    "napisy stworzone przez",
    "tekstning av",
    "undertexter från",
    "ご視聴ありがとうございました",
    "字幕",
    "субтитры",
    "спасибо за просмотр",
];

/// Whether normalised text carries a stock phrase, matched from a word start
/// (scripts without spaces: anywhere).
fn is_boilerplate(norm: &str) -> bool {
    let hay = format!(" {norm}");
    BOILERPLATE.iter().any(|b| {
        if b.chars().next().is_some_and(is_spaceless_script) {
            hay.contains(b)
        } else {
            hay.contains(&format!(" {b}"))
        }
    })
}

/// Things a person does say, but which the model also emits alone over long
/// non-speech stretches. Dropped only when nothing else is spoken nearby.
const ISOLATED_FILLER: &[&str] = &[
    "thank you",
    "thank you very much",
    "thank you so much",
    "thanks",
    "bye",
    "bye bye",
    "you",
    "so",
    "okay",
    "oh",
    "i m sorry",
    "see you next time",
    "gracias",
    "muchas gracias",
    "merci",
    "merci beaucoup",
    "danke",
    "vielen dank",
    "obrigado",
    "grazie",
    "amen",
];

/// A phrase of 1 to 8 words said four or more times running is a decoder loop.
/// Returns the words with each such loop cut down to one occurrence.
fn collapse_loops(words: Vec<Word>) -> Vec<Word> {
    let norm: Vec<String> = words.iter().map(|w| normalise(&w.text)).collect();
    let mut keep = vec![true; words.len()];
    let mut i = 0;
    while i < words.len() {
        let mut advanced = false;
        for n in 1..=8usize {
            let mut reps = 1;
            while i + (reps + 1) * n <= words.len()
                && norm[i..i + n] == norm[i + reps * n..i + (reps + 1) * n]
            {
                reps += 1;
            }
            if reps >= 4 {
                for k in keep.iter_mut().take(i + reps * n).skip(i + n) {
                    *k = false;
                }
                i += reps * n;
                advanced = true;
                break;
            }
        }
        if !advanced {
            i += 1;
        }
    }
    words
        .into_iter()
        .zip(keep)
        .filter_map(|(w, k)| k.then_some(w))
        .collect()
}

fn drop_hallucinations(units: Vec<Unit>, loud: &Loudness) -> Vec<Unit> {
    // Pass 1: judge each segment on its own.
    let mut kept: Vec<Unit> = Vec::new();
    for mut u in units {
        u.words = collapse_loops(u.words);
        let norm = normalise(&u.text());
        if norm.is_empty() {
            continue;
        }
        if is_boilerplate(&norm) {
            continue;
        }
        let dur = u.t1().saturating_sub(u.t0());
        // Text over silence.
        if loud.activity(u.t0(), u.t1()) < 0.15 {
            continue;
        }
        // The model was guessing.
        if u.mean_p() < 0.45 {
            continue;
        }
        // A couple of words stretched over many seconds: text laid over music.
        let chars = norm.chars().filter(|c| !c.is_whitespace()).count() as u64;
        if dur > 6_000 && chars * 1000 / dur < 2 {
            continue;
        }
        kept.push(u);
    }
    // Pass 2: the same line three or more times running keeps its first.
    let mut out: Vec<Unit> = Vec::new();
    let mut i = 0;
    while i < kept.len() {
        let norm = normalise(&kept[i].text());
        let mut j = i + 1;
        while j < kept.len() && normalise(&kept[j].text()) == norm {
            j += 1;
        }
        out.push(kept[i].clone());
        if j - i == 2 {
            out.push(kept[i + 1].clone());
        }
        i = j;
    }
    // Pass 3: a stock filler line with nothing spoken within 4 s either side.
    let lonely = |k: usize| {
        let before = k == 0 || out[k].t0().saturating_sub(out[k - 1].t1()) > 4_000;
        let after = k + 1 == out.len() || out[k + 1].t0().saturating_sub(out[k].t1()) > 4_000;
        before && after
    };
    let drop: Vec<bool> = (0..out.len())
        .map(|k| ISOLATED_FILLER.contains(&normalise(&out[k].text()).as_str()) && lonely(k))
        .collect();
    out.into_iter()
        .zip(drop)
        .filter_map(|(u, d)| (!d).then_some(u))
        .collect()
}

fn ends_sentence(text: &str) -> bool {
    text.trim_end_matches(['"', '\'', '”', '’', '»', ')'])
        .ends_with(['.', '!', '?', '…', '。', '！', '？'])
}

fn ends_clause(text: &str) -> bool {
    text.ends_with([',', ';', ':', '—', '–', '，', '、', '；', '：'])
}

fn char_len(s: &str) -> usize {
    s.chars().count()
}

/// Wrap into at most two lines of at most 42 characters, breaking where it
/// reads best: after punctuation, else as evenly as possible with the longer
/// line below. `None` when the text cannot fit.
fn wrap(words: &[Word]) -> Option<String> {
    let text = join(words);
    if char_len(&text) <= MAX_LINE_CHARS {
        return Some(text);
    }
    if char_len(&text) > MAX_LINE_CHARS * MAX_LINES {
        return None;
    }
    let mut best: Option<(i64, String)> = None;
    for i in 1..words.len() {
        let (a, b) = (join(&words[..i]), join(&words[i..]));
        let (la, lb) = (char_len(&a) as i64, char_len(&b) as i64);
        if la > MAX_LINE_CHARS as i64 || lb > MAX_LINE_CHARS as i64 {
            continue;
        }
        let mut cost = (la - lb).abs();
        if ends_sentence(&a) {
            cost -= 14;
        } else if ends_clause(&a) {
            cost -= 10;
        }
        if la > lb {
            cost += 2;
        }
        // Do not leave an article or preposition dangling at the line end.
        let last = &words[i - 1].text;
        if char_len(last) <= 3 && last.chars().all(char::is_alphabetic) {
            cost += 6;
        }
        if best.as_ref().is_none_or(|(c, _)| cost < *c) {
            best = Some((cost, format!("{a}\n{b}")));
        }
    }
    best.map(|(_, s)| s)
}

fn fits(words: &[Word]) -> bool {
    let dur = words.last().map_or(0, |w| w.t1) - words.first().map_or(0, |w| w.t0);
    dur <= MAX_CUE_MS - 400 && (words.len() == 1 || wrap(words).is_some())
}

/// Split a unit until every piece fits a cue, at the best boundary each time:
/// sentence end, then clause end, then a pause, then the middle.
fn split_unit(unit: Unit, out: &mut Vec<Unit>) {
    if unit.words.is_empty() {
        return;
    }
    // One word cannot be split, however long it is held.
    if unit.words.len() == 1 {
        out.push(unit);
        return;
    }
    if fits(&unit.words) {
        // A sentence that ends inside a two-line cue starts a cue of its own,
        // unless that would strand a word or two on either side.
        let two_lines = char_len(&unit.text()) > MAX_LINE_CHARS;
        let at = (2..unit.words.len().saturating_sub(1)).find(|i| {
            ends_sentence(&unit.words[*i - 1].text)
                && char_len(&join(&unit.words[..*i])) >= 12
                && char_len(&join(&unit.words[*i..])) >= 12
        });
        match at {
            Some(i) if two_lines => {
                let mut words = unit.words;
                let tail = words.split_off(i);
                out.push(Unit { words });
                split_unit(Unit { words: tail }, out);
            }
            _ => out.push(unit),
        }
        return;
    }
    let total = char_len(&unit.text()) as i64;
    let mut best = (i64::MIN, 1usize);
    let mut before = 0i64;
    for i in 1..unit.words.len() {
        let prev = &unit.words[i - 1];
        before += char_len(&prev.text) as i64 + 1;
        let gap = unit.words[i].t0.saturating_sub(prev.t1) as i64;
        let mut score = if ends_sentence(&prev.text) {
            60
        } else if ends_clause(&prev.text) {
            40
        } else {
            0
        };
        score += (gap / 20).min(30);
        // Prefer halves of similar size; never strand one word if avoidable.
        score -= (before * 2 - total).abs() * 60 / total.max(1);
        if i == 1 || i + 1 == unit.words.len() {
            score -= 25;
        }
        if score > best.0 {
            best = (score, i);
        }
    }
    let mut words = unit.words;
    let tail = words.split_off(best.1);
    split_unit(Unit { words }, out);
    split_unit(Unit { words: tail }, out);
}

/// Join a fragment too short to read (under a second to the next cue, or one
/// or two short words) onto a neighbour in the same sentence when the result
/// still fits one cue.
fn merge_fragments(units: Vec<Unit>) -> Vec<Unit> {
    let mut out: Vec<Unit> = Vec::new();
    for u in units {
        if let Some(prev) = out.last() {
            let gap = u.t0().saturating_sub(prev.t1());
            let prev_short =
                u.t0().saturating_sub(prev.t0()) < MIN_CUE_MS || char_len(&prev.text()) < 12;
            let this_short = char_len(&u.text()) < 12;
            let same_sentence = !ends_sentence(&prev.text());
            let mut both = prev.words.clone();
            both.extend(u.words.iter().cloned());
            if gap < 300 && (prev_short || this_short) && same_sentence && fits(&both) {
                out.last_mut().expect("checked").words = both;
                continue;
            }
        }
        out.push(u);
    }
    out
}

fn time_and_wrap(units: Vec<Unit>, loud: &Loudness) -> Vec<Cue> {
    const LINGER_MS: u64 = 300;
    const GAP_MS: u64 = 60;
    let mut starts: Vec<u64> = Vec::with_capacity(units.len());
    for (i, u) in units.iter().enumerate() {
        let mut start = u.t0();
        // Snap to the audible onset, but never across the previous cue's words.
        if let Some(on) = loud.onset_near(start) {
            let floor = if i == 0 { 0 } else { units[i - 1].t1() };
            let ceil = u.words.get(1).map_or(u.t1(), |w| w.t0.max(start));
            if on >= floor && on <= ceil.max(start) {
                start = on;
            }
        }
        if let Some(prev) = starts.last() {
            start = start.max(prev + 1);
        }
        starts.push(start);
    }
    let mut cues = Vec::with_capacity(units.len());
    for (i, u) in units.iter().enumerate() {
        let start = starts[i];
        let next = starts.get(i + 1).copied();
        let mut end = (u.t1() + LINGER_MS).max(start + MIN_CUE_MS);
        end = end.min(start + MAX_CUE_MS);
        if let Some(n) = next {
            end = end.min(n.saturating_sub(GAP_MS));
        }
        if end <= start {
            end = start + 1;
        }
        let text = wrap(&u.words).unwrap_or_else(|| u.text());
        cues.push(Cue {
            start_ms: start,
            end_ms: end,
            text: escape(&text),
        });
    }
    cues
}

/// Cue text is WebVTT payload: `<`, `>` and `&` must be entities.
fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn tok(t0: u64, t1: u64, text: &str) -> Tok {
        Tok {
            t0,
            t1,
            text: text.into(),
            p: 0.95,
            dtw: None,
        }
    }

    /// A segment whose words are spread evenly over `[t0, t1]`.
    fn seg(t0: u64, t1: u64, text: &str) -> Seg {
        let parts: Vec<&str> = text.split(' ').collect();
        let step = (t1 - t0) / parts.len() as u64;
        Seg {
            t0,
            t1,
            text: format!(" {text}"),
            tokens: parts
                .iter()
                .enumerate()
                .map(|(i, p)| {
                    tok(
                        t0 + step * i as u64,
                        t0 + step * (i as u64 + 1),
                        &format!(" {p}"),
                    )
                })
                .collect(),
        }
    }

    /// A chunk whose envelope is loud (−20 dB) inside `speech` and silent
    /// (−80 dB) elsewhere.
    fn chunk(start_ms: u64, len_ms: u64, speech: &[(u64, u64)], segments: Vec<Seg>) -> Chunk {
        let env = (0..len_ms / FRAME_MS)
            .map(|f| {
                let t = f * FRAME_MS;
                if speech.iter().any(|(a, b)| t >= *a && t < *b) {
                    -20
                } else {
                    -80
                }
            })
            .collect();
        Chunk {
            start_ms,
            end_ms: start_ms + len_ms,
            last: false,
            segments,
            env,
        }
    }

    fn lines(c: &Cue) -> Vec<&str> {
        c.text.lines().collect()
    }

    fn assert_subtitle_shaped(cues: &[Cue]) {
        for (i, c) in cues.iter().enumerate() {
            assert!(c.end_ms > c.start_ms, "{c:?}");
            assert!(c.end_ms - c.start_ms <= MAX_CUE_MS, "{c:?}");
            assert!(lines(c).len() <= MAX_LINES, "{c:?}");
            for l in lines(c) {
                assert!(char_len(l) <= MAX_LINE_CHARS, "{l:?}");
            }
            if let Some(n) = cues.get(i + 1) {
                assert!(c.end_ms <= n.start_ms, "{c:?} overlaps {n:?}");
            }
        }
    }

    #[test]
    fn unconfigured_tools_are_unavailable_with_a_reason() {
        let none = GenTools::from_parts("ffmpeg", None, None, None);
        assert!(matches!(none, Err(GenError::Unavailable(ref m)) if m.contains("WHISPER_BIN")));
        let no_model = GenTools::from_parts("ffmpeg", Some("whisper-cli".into()), None, None);
        assert!(
            matches!(no_model, Err(GenError::Unavailable(ref m)) if m.contains("WHISPER_MODEL"))
        );
        let missing = GenTools::from_parts(
            "ffmpeg",
            Some("whisper-cli".into()),
            Some("/nonexistent/model.bin".into()),
            None,
        );
        assert!(
            matches!(missing, Err(GenError::Unavailable(ref m)) if m.contains("does not exist"))
        );
        let tmp = tempfile::tempdir().unwrap();
        let model = tmp.path().join("m.bin");
        std::fs::write(&model, b"m").unwrap();
        let ok = GenTools::from_parts(
            "ffmpeg",
            Some("whisper-cli".into()),
            Some(model.to_string_lossy().into_owned()),
            Some("0".into()),
        )
        .unwrap();
        assert_eq!(ok.threads, 1);
    }

    #[test]
    fn probe_picks_the_requested_or_default_stream() {
        let json = json!({
            "streams": [
                { "index": 1, "disposition": { "default": 0 } },
                { "index": 3, "disposition": { "default": 1 } }
            ],
            "format": { "duration": "90.5" }
        });
        assert_eq!(
            parse_probe(&json, None),
            Ok(AudioProbe {
                index: 3,
                duration_ms: 90_500
            })
        );
        assert_eq!(parse_probe(&json, Some(1)).unwrap().index, 1);
        assert_eq!(parse_probe(&json, Some(2)), Err(GenError::NoAudio));
        assert_eq!(
            parse_probe(&json!({ "streams": [] }), None),
            Err(GenError::NoAudio)
        );
    }

    #[test]
    fn whisper_json_becomes_segments_and_special_tokens_are_ignored() {
        let json = json!({ "transcription": [ {
            "offsets": { "from": 1000, "to": 3000 }, "text": " Hello, world.",
            "tokens": [
                { "text": "[_BEG_]", "offsets": { "from": 1000, "to": 1000 }, "p": 0.1 },
                { "text": " Hello", "offsets": { "from": 1000, "to": 1500 }, "p": 0.9 },
                { "text": ",", "offsets": { "from": 1500, "to": 1600 }, "p": 0.8 },
                { "text": " wor", "offsets": { "from": 1600, "to": 2200 }, "p": 0.9 },
                { "text": "ld", "offsets": { "from": 2200, "to": 2800 }, "p": 0.7 },
                { "text": ".", "offsets": { "from": 2800, "to": 3000 }, "p": 0.9 },
                { "text": "[_TT_150]", "offsets": { "from": 3000, "to": 3000 }, "p": 0.2 }
            ]
        } ] });
        let segs = parse_whisper_json(&json);
        assert_eq!(segs.len(), 1);
        let words = words_of(&segs[0], 10_000);
        assert_eq!(
            words.iter().map(|w| w.text.as_str()).collect::<Vec<_>>(),
            ["Hello,", "world."]
        );
        assert_eq!((words[0].t0, words[0].t1), (11_000, 11_600));
        assert_eq!((words[1].t0, words[1].t1), (11_600, 13_000));
        assert!((words[1].p - 0.8).abs() < 1e-6);
    }

    #[test]
    fn aligned_token_ends_time_the_words_instead_of_the_coarse_offsets() {
        // The decoder put the segment at 30.0 s; the words really start at
        // 35.36 s ("She" ends 35.54, "cut" 35.82) after 35 s of music.
        let json = json!({ "transcription": [ {
            "offsets": { "from": 30000, "to": 42260 }, "text": " She cut cloth. On",
            "tokens": [
                { "text": " She", "offsets": { "from": 30000, "to": 30760 }, "p": 0.9, "t_dtw": 3554 },
                { "text": " cut", "offsets": { "from": 30760, "to": 30820 }, "p": 0.9, "t_dtw": 3582 },
                { "text": " cloth", "offsets": { "from": 35670, "to": 37130 }, "p": 0.9, "t_dtw": 3764 },
                { "text": ".", "offsets": { "from": 41740, "to": 42260 }, "p": 0.9, "t_dtw": 4186 },
                { "text": " On", "offsets": { "from": 42260, "to": 42390 }, "p": 0.9, "t_dtw": 4228 }
            ]
        } ] });
        let words = words_of(&parse_whisper_json(&json)[0], 0);
        let times: Vec<(u64, u64, &str)> = words
            .iter()
            .map(|w| (w.t0, w.t1, w.text.as_str()))
            .collect();
        assert_eq!(
            times,
            [
                (35_180, 35_540, "She"),
                (35_540, 35_820, "cut"),
                // The full stop's late end does not stretch the word.
                (37_120, 37_640, "cloth."),
                (42_000, 42_280, "On"),
            ]
        );
    }

    #[test]
    fn the_alignment_preset_follows_the_model_file_name() {
        for (file, want) in [
            ("/opt/whisper/ggml-base.bin", Some("base")),
            ("ggml-small.bin", Some("small")),
            ("ggml-small.en-q5_1.bin", Some("small.en")),
            ("ggml-large-v3-turbo-q8_0.bin", Some("large.v3.turbo")),
            ("ggml-large-v3.bin", Some("large.v3")),
            ("custom-finetune.bin", None),
            ("model.bin", None),
        ] {
            assert_eq!(dtw_preset(Path::new(file)), want, "{file}");
        }
    }

    #[test]
    fn a_token_split_mid_character_falls_back_to_the_segment_text() {
        let s = Seg {
            t0: 0,
            t1: 2000,
            text: " señor mío".into(),
            tokens: vec![tok(0, 900, " se\u{fffd}"), tok(900, 2000, "\u{fffd}or mío")],
        };
        let words = words_of(&s, 0);
        assert_eq!(join(&words), "señor mío");
        assert_eq!(words[0].t0, 0);
        assert_eq!(words[1].t1, 2000);
    }

    #[test]
    fn long_segments_split_at_sentence_then_clause_boundaries() {
        let text = "I had heard and read of battlefields, seen pictures of horses and men. \
                    But I must confess that I never realized the pomp of the thing called war, \
                    until I saw this";
        let c = chunk(0, 30_000, &[(1000, 21_000)], vec![seg(1000, 21_000, text)]);
        let cues = shape(&[c]);
        assert_subtitle_shaped(&cues);
        assert!(cues.len() >= 3, "{cues:#?}");
        // The sentence end is a cue boundary, and nothing is lost or reordered.
        assert!(cues.iter().any(|c| c.text.ends_with("men.")));
        let all: Vec<String> = cues.iter().map(|c| c.text.replace('\n', " ")).collect();
        assert_eq!(
            all.join(" "),
            text.split_whitespace().collect::<Vec<_>>().join(" ")
        );
        // No cue ends on a dangling single word after a comma.
        assert!(cues.iter().all(|c| c.text.split_whitespace().count() > 1));
    }

    #[test]
    fn a_sentence_ending_inside_a_two_line_cue_starts_a_new_cue() {
        let c = chunk(
            0,
            20_000,
            &[(1000, 7000)],
            vec![seg(
                1000,
                7000,
                "of his brother. Many times she told herself it was folly,",
            )],
        );
        let texts: Vec<String> = shape(&[c]).into_iter().map(|c| c.text).collect();
        assert_eq!(
            texts,
            [
                "of his brother.",
                "Many times she told herself it was folly,"
            ]
        );
        // Short enough for one line: left alone.
        let c = chunk(
            0,
            20_000,
            &[(1000, 4000)],
            vec![seg(1000, 4000, "Oh no. Not again, please.")],
        );
        assert_eq!(shape(&[c]).len(), 1);
    }

    #[test]
    fn a_single_word_held_too_long_is_one_capped_cue() {
        let c = chunk(
            0,
            30_000,
            &[(0, 30_000)],
            vec![seg(1000, 8500, "Nooooooooooooooooo")],
        );
        let cues = shape(&[c]);
        assert_eq!(cues.len(), 1);
        assert_subtitle_shaped(&cues);
    }

    #[test]
    fn two_line_cues_break_after_punctuation_when_they_can() {
        let c = chunk(
            0,
            10_000,
            &[(1000, 5000)],
            vec![seg(
                1000,
                5000,
                "Well, I never thought of that, and neither did my brother",
            )],
        );
        let cues = shape(&[c]);
        assert_subtitle_shaped(&cues);
        assert_eq!(cues.len(), 1);
        assert_eq!(
            cues[0].text,
            "Well, I never thought of that,\nand neither did my brother"
        );
    }

    #[test]
    fn a_line_does_not_end_on_a_dangling_short_word() {
        let c = chunk(
            0,
            10_000,
            &[(1000, 5000)],
            vec![seg(
                1000,
                5000,
                "Later that day I was driving around this property",
            )],
        );
        assert_eq!(
            shape(&[c])[0].text,
            "Later that day I was driving\naround this property"
        );
    }

    #[test]
    fn short_fragments_join_their_sentence_and_short_cues_are_held_a_second() {
        let c = chunk(
            0,
            20_000,
            &[(1000, 3200), (10_000, 10_400)],
            vec![
                seg(1000, 1400, "And then"),
                seg(1450, 3200, "he walked away from it"),
                seg(10_000, 10_400, "No."),
            ],
        );
        let cues = shape(&[c]);
        assert_eq!(cues.len(), 2, "{cues:#?}");
        assert_eq!(cues[0].text, "And then he walked away from it");
        assert_eq!(cues[1].text, "No.");
        assert_eq!(cues[1].end_ms - cues[1].start_ms, MIN_CUE_MS);
    }

    #[test]
    fn sound_descriptions_and_stock_phrases_are_removed() {
        let speech = [(0, 60_000)];
        let c = chunk(
            0,
            60_000,
            &speech,
            vec![
                seg(0, 2500, "(upbeat music)"),
                seg(3000, 5000, "[BLANK_AUDIO]"),
                seg(6000, 8000, "*laughs* \u{266A} la la \u{266A}"),
                seg(10_000, 12_000, "The door was open."),
                seg(12_100, 14_000, "[sighs] Nobody was home."),
                seg(30_000, 32_000, "Thanks for watching!"),
                seg(
                    33_000,
                    36_000,
                    "Subtítulos realizados por la comunidad de Amara.org",
                ),
                seg(
                    40_000,
                    42_000,
                    "Sous-titres réalisés par la communauté d'Amara.org",
                ),
            ],
        );
        let texts: Vec<String> = shape(&[c]).into_iter().map(|c| c.text).collect();
        assert_eq!(texts, ["The door was open.", "Nobody was home."]);
    }

    #[test]
    fn text_over_silence_and_low_confidence_text_is_removed() {
        let mut guess = seg(20_000, 22_000, "Something the model made up");
        for t in &mut guess.tokens {
            t.p = 0.2;
        }
        let c = chunk(
            0,
            60_000,
            &[(1000, 3000), (20_000, 22_000), (40_000, 49_000)],
            vec![
                seg(1000, 3000, "This is really spoken."),
                seg(8000, 11_000, "This sits on dead silence."),
                guess,
                // Two words over nine seconds of sound: music, not speech.
                seg(40_000, 49_000, "Oh yeah"),
            ],
        );
        let texts: Vec<String> = shape(&[c]).into_iter().map(|c| c.text).collect();
        assert_eq!(texts, ["This is really spoken."]);
    }

    #[test]
    fn repeated_lines_and_decoder_loops_collapse() {
        let mut segs = vec![seg(0, 2000, "We begin here.")];
        for i in 0..6 {
            segs.push(seg(2000 + i * 2000, 4000 + i * 2000, "I don't know."));
        }
        segs.push(seg(
            20_000,
            26_000,
            "and so on and so on and so on and so on and so on then stop",
        ));
        // A line said twice is plausible dialogue and stays.
        segs.push(seg(30_000, 31_000, "Go on."));
        segs.push(seg(31_100, 32_000, "Go on."));
        let c = chunk(0, 60_000, &[(0, 60_000)], segs);
        let texts: Vec<String> = shape(&[c]).into_iter().map(|c| c.text).collect();
        assert_eq!(
            texts,
            [
                "We begin here.",
                "I don't know.",
                "and so on then stop",
                "Go on.",
                "Go on."
            ]
        );
    }

    #[test]
    fn a_lone_thank_you_in_a_long_pause_goes_but_a_spoken_one_stays() {
        let c = chunk(
            0,
            60_000,
            &[(0, 60_000)],
            vec![
                seg(1000, 3000, "Here is your coffee."),
                seg(3200, 4000, "Thank you."),
                seg(30_000, 31_000, "Thank you."),
                seg(50_000, 52_000, "Where were we?"),
            ],
        );
        let texts: Vec<String> = shape(&[c]).into_iter().map(|c| c.text).collect();
        assert_eq!(
            texts,
            ["Here is your coffee.", "Thank you.", "Where were we?"]
        );
    }

    #[test]
    fn cue_starts_snap_to_the_audible_onset() {
        // The model says 5.00 s; the sound starts at 5.30 s after silence.
        let c = chunk(
            0,
            20_000,
            &[(5300, 8000), (12_000, 14_000)],
            vec![
                seg(5000, 8000, "It starts a little late."),
                seg(12_400, 14_000, "And this one early."),
            ],
        );
        let cues = shape(&[c]);
        assert_eq!(cues[0].start_ms, 5300);
        assert_eq!(cues[1].start_ms, 12_000);
        assert_subtitle_shaped(&cues);
    }

    #[test]
    fn chunk_times_are_offset_onto_the_file_timeline() {
        let a = chunk(
            0,
            10_000,
            &[(1000, 3000)],
            vec![seg(1000, 3000, "First chunk here.")],
        );
        let b = chunk(
            10_000,
            10_000,
            &[(2000, 4000)],
            vec![seg(2000, 4000, "Second chunk here.")],
        );
        let cues = shape(&[a, b]);
        assert_eq!(cues.len(), 2);
        assert_eq!(cues[1].start_ms, 12_000);
    }

    #[test]
    fn spaceless_scripts_still_split_and_wrap() {
        let text: Vec<String> = (0..120u32)
            .map(|i| char::from_u32(0x4E00 + i).unwrap().to_string())
            .collect();
        let s = Seg {
            t0: 0,
            t1: 12_000,
            text: text.concat(),
            tokens: text
                .iter()
                .enumerate()
                .map(|(i, t)| tok(i as u64 * 100, i as u64 * 100 + 100, t))
                .collect(),
        };
        let c = chunk(0, 12_000, &[(0, 12_000)], vec![s]);
        let cues = shape(&[c]);
        assert!(cues.len() >= 2);
        assert_subtitle_shaped(&cues);
        assert_eq!(
            cues.iter()
                .map(|c| c.text.replace('\n', ""))
                .collect::<String>()
                .chars()
                .count(),
            120
        );
    }

    #[test]
    fn markup_characters_are_escaped() {
        let c = chunk(
            0,
            5000,
            &[(0, 5000)],
            vec![seg(500, 2500, "Tom & Jerry <3 forever")],
        );
        assert_eq!(shape(&[c])[0].text, "Tom &amp; Jerry &lt;3 forever");
    }

    #[test]
    fn envelope_and_cut_find_the_pause() {
        // 60 s of tone with a 1 s gap at 45 s: the cut lands inside the gap.
        let mut pcm = vec![8000i16; 60 * SAMPLE_RATE as usize];
        for s in &mut pcm[45 * SAMPLE_RATE as usize..46 * SAMPLE_RATE as usize] {
            *s = 0;
        }
        let env = envelope(&pcm);
        assert_eq!(env.len(), 3000);
        assert_eq!(env[0], -12);
        assert_eq!(env[2260], -100);
        let cut = quiet_cut(&env) as u64 * FRAME_MS;
        assert!((45_000..46_000).contains(&cut), "{cut}");
    }

    #[test]
    fn speechy_windows_prefer_varying_loudness() {
        // 0–60 s steady (music), 60–90 s alternating (speech), 90–120 s silence.
        let mut env = vec![-20i8; 3000];
        env.extend((0..1500).map(|i| if (i / 10) % 2 == 0 { -15 } else { -60 }));
        env.extend(vec![-90i8; 1500]);
        let picked = speechiest_windows(&env, 1);
        assert_eq!(picked, [3000]);
    }

    // -- End to end with stub children ------------------------------------

    fn stub(dir: &Path, name: &str, body: &str) -> String {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path.to_string_lossy().into_owned()
    }

    /// ffprobe: one audio stream, 11 minutes. ffmpeg: a full chunk of loud
    /// samples for starts below 9 minutes, then a 30 s tail. whisper: counts
    /// its runs in `runs` and writes one segment, naming the run, per chunk.
    fn stub_tools(dir: &Path, whisper_body: &str) -> GenTools {
        stub(
            dir,
            "ffprobe",
            r#"echo '{"streams":[{"index":1,"disposition":{"default":1}}],"format":{"duration":"660.0"}}'"#,
        );
        let ffmpeg = stub(
            dir,
            "ffmpeg",
            r#"ss=0; while [ $# -gt 0 ]; do [ "$1" = "-ss" ] && ss="${2%%.*}"; shift; done
if [ "$ss" -lt 540 ]; then n=9600000; else n=960000; fi
head -c "$n" /dev/zero | tr '\000' 'A'"#,
        );
        let whisper = stub(dir, "whisper-cli", whisper_body);
        let model = dir.join("model.bin");
        std::fs::write(&model, b"m").unwrap();
        GenTools {
            ffmpeg_bin: ffmpeg,
            whisper_bin: whisper,
            model_path: model,
            threads: 2,
        }
    }

    const WHISPER_OK: &str = r#"echo x >> "$(dirname "$0")/runs"
n=$(wc -l < "$(dirname "$0")/runs" | tr -d ' ')
of=""; while [ $# -gt 0 ]; do [ "$1" = "-of" ] && of="$2"; shift; done
cat > "$of.json" <<EOF
{"transcription":[{"offsets":{"from":2000,"to":4000},"text":" Line $n of speech.","tokens":[
{"text":" Line","offsets":{"from":2000,"to":2300},"p":0.9},
{"text":" $n","offsets":{"from":2300,"to":2900},"p":0.9},
{"text":" of","offsets":{"from":2900,"to":3200},"p":0.9},
{"text":" speech","offsets":{"from":3200,"to":3900},"p":0.9},
{"text":".","offsets":{"from":3900,"to":4000},"p":0.9}]}]}
EOF"#;

    fn runs(dir: &Path) -> usize {
        std::fs::read_to_string(dir.join("runs")).map_or(0, |s| s.lines().count())
    }

    #[tokio::test]
    async fn generates_in_chunks_and_resumes_without_redoing_finished_ones() {
        let tmp = tempfile::tempdir().unwrap();
        let input = tmp.path().join("film.mkv");
        std::fs::write(&input, b"not really a film").unwrap();
        let resume = tmp.path().join("resume");
        let tools = stub_tools(tmp.path(), WHISPER_OK);
        let seen = std::sync::Mutex::new(Vec::new());
        let out = generate(&tools, &input, None, Some("en"), &resume, |p| {
            seen.lock().unwrap().push(p)
        })
        .await
        .unwrap();
        // 300 s + 300 s + a 30 s tail (the stub's audio has no pause, so each
        // full chunk is cut inside its last 30 s).
        assert_eq!(runs(tmp.path()), 3);
        assert_eq!(out.cues.len(), 3);
        assert_eq!(out.language, "eng");
        assert_eq!(out.audio_index, 1);
        assert_eq!(out.cues[0].text, "Line 1 of speech.");
        assert_eq!(out.cues[2].text, "Line 3 of speech.");
        assert_eq!(out.cues[0].start_ms, 2000);
        assert!(out.cues[1].start_ms > 270_000 && out.cues[1].start_ms <= 302_000);
        assert_eq!(out.fresh_audio_seconds, out.audio_seconds);
        let seen = seen.into_inner().unwrap();
        assert!(seen.windows(2).all(|w| w[0] <= w[1]), "{seen:?}");
        assert_eq!(seen.last(), Some(&1.0));
        // No working files are left behind.
        assert!(!resume.join("work.wav").exists());

        // A second call reuses every chunk: whisper is not run again.
        let again = generate(&tools, &input, None, Some("eng"), &resume, |_| {})
            .await
            .unwrap();
        assert_eq!(runs(tmp.path()), 3);
        assert_eq!(again.cues, out.cues);
        assert_eq!(again.fresh_audio_seconds, 0.0);

        // Losing the last chunk (a cancelled run) redoes only that one.
        std::fs::remove_file(resume.join("chunk-00002.json")).unwrap();
        let resumed = generate(&tools, &input, None, Some("en"), &resume, |_| {})
            .await
            .unwrap();
        assert_eq!(runs(tmp.path()), 4);
        assert_eq!(resumed.cues[..2], out.cues[..2]);
        assert_eq!(resumed.cues[2].text, "Line 4 of speech.");
        assert_eq!(resumed.cues[2].start_ms, out.cues[2].start_ms);

        // A different file under the same path starts over.
        std::fs::write(&input, b"a different film entirely").unwrap();
        generate(&tools, &input, None, Some("en"), &resume, |_| {})
            .await
            .unwrap();
        assert_eq!(runs(tmp.path()), 7);
    }

    #[tokio::test]
    async fn a_failed_chunk_keeps_the_ones_before_it() {
        let tmp = tempfile::tempdir().unwrap();
        let input = tmp.path().join("film.mkv");
        std::fs::write(&input, b"x").unwrap();
        let resume = tmp.path().join("resume");
        // Fails on its second run.
        let failing = format!(
            "if [ -f \"$(dirname \"$0\")/runs\" ]; then echo 'model exploded' >&2; exit 3; fi\n{WHISPER_OK}"
        );
        let tools = stub_tools(tmp.path(), &failing);
        let err = generate(&tools, &input, None, Some("en"), &resume, |_| {})
            .await
            .unwrap_err();
        assert!(
            matches!(err, GenError::Whisper(ref m) if m.contains("model exploded")),
            "{err}"
        );
        assert!(resume.join("chunk-00000.json").exists());
        assert!(!resume.join("chunk-00001.json").exists());
        assert!(!resume.join("work.wav").exists());
        // With the model working again only the remaining two chunks run.
        let tools = stub_tools(tmp.path(), WHISPER_OK);
        let out = generate(&tools, &input, None, Some("en"), &resume, |_| {})
            .await
            .unwrap();
        assert_eq!(runs(tmp.path()), 3);
        assert_eq!(out.cues.len(), 3);
    }

    #[tokio::test]
    async fn the_language_is_detected_once_and_remembered() {
        let tmp = tempfile::tempdir().unwrap();
        let input = tmp.path().join("film.mkv");
        std::fs::write(&input, b"x").unwrap();
        let resume = tmp.path().join("resume");
        let body = format!(
            "case \" $* \" in *\" -dl \"*) echo d >> \"$(dirname \"$0\")/detects\"; \
             echo 'whisper_full_with_state: auto-detected language: es (p = 0.97)' >&2; exit 0;; esac\n\
             case \" $* \" in *\" -l es \"*) ;; *) echo 'wrong language' >&2; exit 4;; esac\n{WHISPER_OK}"
        );
        let tools = stub_tools(tmp.path(), &body);
        let out = generate(&tools, &input, None, None, &resume, |_| {})
            .await
            .unwrap();
        assert_eq!(out.language, "spa");
        let detects = || {
            std::fs::read_to_string(tmp.path().join("detects"))
                .unwrap()
                .lines()
                .count()
        };
        let first = detects();
        assert!(first >= 1);
        generate(&tools, &input, None, None, &resume, |_| {})
            .await
            .unwrap();
        assert_eq!(detects(), first);
    }

    #[tokio::test]
    async fn children_run_niced_with_the_thread_cap() {
        let tmp = tempfile::tempdir().unwrap();
        let input = tmp.path().join("film.mkv");
        std::fs::write(&input, b"x").unwrap();
        // The child's own niceness, from `ps`: a bare `nice` prints it only
        // with GNU coreutils (the BSD one on macOS prints its usage instead),
        // and `ps` pads the number.
        let body = format!(
            "echo \"nice=$(ps -o nice= -p $$ | tr -d ' ') args=$*\" >> \"$(dirname \"$0\")/calls\"\n{WHISPER_OK}"
        );
        let tools = stub_tools(tmp.path(), &body);
        generate(
            &tools,
            &input,
            Some(1),
            Some("fr"),
            &tmp.path().join("r"),
            |_| {},
        )
        .await
        .unwrap();
        let calls = std::fs::read_to_string(tmp.path().join("calls")).unwrap();
        for line in calls.lines() {
            assert!(line.starts_with("nice=19 "), "{line}");
            assert!(line.contains(" -t 2 "), "{line}");
            assert!(line.contains(" -l fr "), "{line}");
            assert!(!line.contains("-tr"), "{line}");
        }
    }

    /// Real ffmpeg and ffprobe, stub whisper: the probe and decode arguments
    /// are accepted, the default audio stream is found by absolute index, and
    /// an audio stream that starts late is padded so times stay on the
    /// container's clock.
    #[cfg(feature = "requires-ffmpeg")]
    #[tokio::test]
    async fn real_ffmpeg_decodes_the_default_stream_on_the_container_clock() {
        let tmp = tempfile::tempdir().unwrap();
        let input = tmp.path().join("clip.mkv");
        // Video, a silent first audio stream, and a default second audio
        // stream holding a tone that begins 2 s in.
        let made = std::process::Command::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc=d=6:s=160x120:r=10",
            ])
            .args(["-f", "lavfi", "-i", "anullsrc=r=48000:cl=stereo:d=6"])
            .args([
                "-itsoffset",
                "2",
                "-f",
                "lavfi",
                "-i",
                "sine=f=440:r=48000:d=4",
            ])
            .args([
                "-map", "0:v", "-map", "1:a", "-map", "2:a", "-c:v", "mpeg4", "-c:a", "aac",
            ])
            .args(["-disposition:a:0", "0", "-disposition:a:1", "default"])
            .arg(&input)
            .status()
            .unwrap();
        assert!(made.success());
        let whisper = stub(tmp.path(), "whisper-cli", WHISPER_OK);
        let model = tmp.path().join("model.bin");
        std::fs::write(&model, b"m").unwrap();
        let tools = GenTools {
            ffmpeg_bin: "ffmpeg".into(),
            whisper_bin: whisper,
            model_path: model,
            threads: 2,
        };
        let resume = tmp.path().join("resume");
        let out = generate(&tools, &input, None, Some("en"), &resume, |_| {})
            .await
            .unwrap();
        assert_eq!(out.audio_index, 2);
        assert!(
            (5.5..=6.5).contains(&out.audio_seconds),
            "{}",
            out.audio_seconds
        );
        let chunk: Chunk = read_json(&resume.join("chunk-00000.json")).unwrap();
        assert!(chunk.last);
        // Silent until the tone starts at 2 s, loud after.
        let at = |ms: u64| chunk.env[(ms / FRAME_MS) as usize];
        assert!(at(1000) <= -80, "{}", at(1000));
        assert!(at(1800) <= -80, "{}", at(1800));
        assert!(at(2300) >= -30, "{}", at(2300));
        assert!(at(5000) >= -30, "{}", at(5000));
        // Asking for the silent stream by its absolute index works too.
        let silent = generate(
            &tools,
            &input,
            Some(1),
            Some("en"),
            &tmp.path().join("r2"),
            |_| {},
        )
        .await
        .unwrap();
        assert_eq!(silent.audio_index, 1);
        // Its one stub line sits on dead silence and is dropped.
        assert!(silent.cues.is_empty());
    }

    #[tokio::test]
    async fn an_unknown_language_tag_is_refused_before_any_work() {
        let tmp = tempfile::tempdir().unwrap();
        let input = tmp.path().join("film.mkv");
        std::fs::write(&input, b"x").unwrap();
        let tools = stub_tools(tmp.path(), WHISPER_OK);
        let err = generate(
            &tools,
            &input,
            None,
            Some("klingon"),
            &tmp.path().join("r"),
            |_| {},
        )
        .await
        .unwrap_err();
        assert_eq!(err, GenError::UnknownLanguage);
        assert_eq!(runs(tmp.path()), 0);
    }
}
