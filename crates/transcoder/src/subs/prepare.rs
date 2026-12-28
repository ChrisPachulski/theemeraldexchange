//! Preparation of one source file: every subtitle track it can offer, checked
//! and stored as a `complete` [`Manifest`].
//!
//! This is the pass media-core's nightly job asks for, one file at a time,
//! ahead of playback. It is a pipeline of stages, each adding tracks or
//! deciding what happens to them:
//!
//! 1. **embedded** — the container's text streams, all in one ffmpeg pass
//!    ([`super::embedded`]). Implemented here.
//! 2. **external** — subtitle files beside the video.
//! 3. **ocr** — image streams (PGS / VOBSUB) read into text.
//! 4. **sync** — each track's cue times checked against the audio; a track
//!    that is confidently off is corrected, one that cannot be placed is
//!    rejected.
//! 5. **generate** — when 1–4 gave no full track in the household's language
//!    and the request allows it, one transcribed from the audio.
//! 6. **store** — the result replaces whatever the cache held.
//!
//! A stage whose tool is not installed contributes nothing. Work that is
//! expensive (reading images, transcribing) is kept from one preparation to
//! the next while the file and the caller's rule stay the same.

use std::path::Path;
use std::time::{Duration, Instant};

use media_core::lang_gate::whisper_code;
use media_core::models::SubtitleTrack;
use media_core::subtitle_prep::Generation;
use serde::{Deserialize, Serialize};

use super::external;
use super::generate::{self, GenError, GenTools};
use super::ocr::{self, ImageCodec, OcrError, OcrTools};
use super::offer::{is_valid_key, language_rank, source_label};
use super::sync::{self, SpeechActivity};
use super::{Manifest, PreparedTrack, SyncVerdict, TrackSource, embedded, vtt};

/// `POST /api/transcode/subtitles/prepare` body.
#[derive(Debug, Clone, Deserialize)]
pub struct PrepareRequest {
    /// Absolute source path.
    pub path: String,
    /// The file's probed subtitle streams, as media-core stores them.
    #[serde(default)]
    pub subtitle_tracks: Vec<SubtitleTrack>,
    /// The audio stream the sync check and generation listen to (absolute
    /// index); the file's default track when absent.
    #[serde(default)]
    pub audio_index: Option<i64>,
    /// Allow a transcribed track when the file ends up with none to offer.
    #[serde(default)]
    pub generate: bool,
    /// Tracks cached by an earlier preparation are reused only when it ran
    /// under this same rule; raising it reads and checks everything again.
    #[serde(default)]
    pub rule: i64,
    /// The household's first subtitle language, the only one generated.
    #[serde(default)]
    pub language: Option<String>,
    /// How long the whole preparation may take. A transcription stops in time
    /// and reports `partial`; its progress is kept, and the next request for
    /// this file continues it.
    #[serde(default)]
    pub budget_secs: Option<u64>,
}

/// The programs a preparation may use beyond ffmpeg. The default has none: a
/// stage without its tool contributes nothing.
#[derive(Debug, Clone, Default)]
pub struct Tools {
    /// Reads image subtitles into text.
    pub ocr: Option<OcrTools>,
    /// Transcribes the audio.
    pub speech: Option<GenTools>,
}

/// Holds unfinished transcriptions, one directory per file, inside the
/// subtitle cache.
const GENERATING_DIRNAME: &str = "generating";

impl PrepareRequest {
    /// The language to look for and to generate.
    fn wanted(&self) -> &str {
        self.language.as_deref().unwrap_or("eng")
    }
}

impl Tools {
    pub fn from_env(ffmpeg_bin: &str) -> Self {
        Tools {
            ocr: Some(OcrTools::from_env(ffmpeg_bin)).filter(OcrTools::available),
            speech: GenTools::from_env(ffmpeg_bin).ok(),
        }
    }
}

/// Where a preparation runs.
#[derive(Debug, Clone, Copy)]
pub struct PrepareEnv<'a> {
    pub ffmpeg_bin: &'a str,
    pub tools: &'a Tools,
    /// The subtitle cache directory.
    pub cache_root: &'a Path,
    /// A scratch directory for this run; created and removed by the stages.
    pub work_dir: &'a Path,
}

/// One track of a [`PrepareSummary`]: what was prepared, without its cues.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TrackSummary {
    pub key: String,
    /// `embedded`, `external`, `ocr` or `generated`.
    pub source: &'static str,
    pub language: Option<String>,
    pub forced: bool,
    pub cues: usize,
    /// Whether a viewer can choose it.
    pub offered: bool,
    /// Whether it carries the whole dialogue (`is_full`).
    pub full: bool,
    pub sync: SyncVerdict,
}

/// The answer to a preparation request.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PrepareSummary {
    pub tracks: Vec<TrackSummary>,
    /// Wall time of the whole pipeline.
    pub seconds: f64,
    /// What became of the transcription; `None` when it was not allowed or
    /// not needed.
    pub generation: Option<Generation>,
    /// A stage failed in a way that may pass (a full disk, a killed process):
    /// worth asking again. What did work is stored and will be reused.
    pub retry: Option<String>,
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum PrepareError {
    /// The source file is not there (deleted or renamed since the scan).
    #[error("source file not found")]
    SourceMissing,
    /// The file was replaced while it was being read.
    #[error("source file changed during preparation")]
    SourceChanged,
    /// The scratch directory could not be used.
    #[error("scratch unavailable: {0}")]
    Scratch(String),
    /// The finished manifest could not be written.
    #[error("manifest could not be stored")]
    Store,
}

/// Prepare `req.path` and store the result as a complete manifest.
pub async fn prepare(
    env: PrepareEnv<'_>,
    req: &PrepareRequest,
) -> Result<PrepareSummary, PrepareError> {
    let started = Instant::now();
    let source = Path::new(&req.path);
    if !tokio::fs::metadata(source)
        .await
        .map(|m| m.is_file())
        .unwrap_or(false)
    {
        return Err(PrepareError::SourceMissing);
    }
    let made_from = crate::subcache::source_identity(source)
        .await
        .ok_or(PrepareError::SourceMissing)?;

    let mut retry = None;
    let cached = cached_tracks(env, req).await;
    let mut tracks = stage_embedded(env, req, &cached).await?;
    if !tracks.is_empty()
        && tracks
            .iter()
            .all(|t| matches!(t.sync, SyncVerdict::Rejected { .. }) && t.cues == 0)
    {
        retry = Some("no text stream could be extracted".to_string());
    }
    stage_ocr(env, req, &cached, made_from, &mut tracks, &mut retry).await;
    tracks.extend(stage_external(req).await);
    let mut audio = Audio::NotHeard;
    stage_sync(env, req, &mut audio, &mut tracks).await;
    let mut generation = None;
    if !has_full_track(&tracks, req.wanted()) {
        let (track, outcome) = stage_generate(env, req, &cached, started).await;
        let mut generated: Vec<PreparedTrack> = track.into_iter().collect();
        stage_sync(env, req, &mut audio, &mut generated).await;
        generation = match outcome {
            Some(Generation::Done) if !generated.iter().any(PreparedTrack::offered) => {
                Some(Generation::Failed)
            }
            other => other,
        };
        tracks.extend(generated);
    }
    unique_keys(&mut tracks);

    let summary = PrepareSummary {
        tracks: tracks.iter().map(summarize).collect(),
        seconds: 0.0,
        generation,
        retry,
    };
    let manifest = Manifest {
        tracks,
        complete: true,
        rule: req.rule,
    };
    if !crate::subcache::store_manifest(env.cache_root, source, &manifest, made_from).await {
        return Err(
            match crate::subcache::source_identity(source).await == Some(made_from) {
                true => PrepareError::Store,
                false => PrepareError::SourceChanged,
            },
        );
    }
    crate::subcache::clear_progress(env.cache_root, source).await;
    Ok(PrepareSummary {
        seconds: started.elapsed().as_secs_f64(),
        ..summary
    })
}

fn summarize(track: &PreparedTrack) -> TrackSummary {
    TrackSummary {
        key: track.key.clone(),
        source: source_label(&track.source),
        language: track.language.clone(),
        forced: track.forced,
        cues: track.cues,
        offered: track.offered(),
        full: is_full(track),
        sync: track.sync.clone(),
    }
}

/// Finished tracks of an earlier preparation of this same file under the same
/// rule, and those of one that was cut off. Reading images and transcribing cost minutes to hours, so a file that
/// is prepared again for another reason (a new subtitle file beside it) keeps
/// them.
async fn cached_tracks(env: PrepareEnv<'_>, req: &PrepareRequest) -> Vec<PreparedTrack> {
    let path = Path::new(&req.path);
    let (finished, first_play) = crate::subcache::load_manifest(env.cache_root, path)
        .await
        .map_or((None, None), |m| match m.complete {
            true => (Some(m), None),
            false => (None, Some(m)),
        });
    let unfinished = crate::subcache::load_progress(env.cache_root, path).await;
    // Pictures read while somebody watched need no second reading.
    let read_at_play = first_play
        .into_iter()
        .flat_map(|m| m.tracks)
        .filter(|t| matches!(t.source, TrackSource::Ocr { .. }));
    [finished, unfinished]
        .into_iter()
        .flatten()
        .filter(|m| m.rule == req.rule)
        .flat_map(|m| m.tracks)
        .chain(read_at_play)
        .filter(|t| t.cues > 0)
        .collect()
}

// stage: embedded
/// The container's text streams. A stream a first-play quick extraction
/// already wrote (still `Unchecked`, so its cues are the container's own) is
/// taken from the cache; the rest come out of one ffmpeg pass.
async fn stage_embedded(
    env: PrepareEnv<'_>,
    req: &PrepareRequest,
    judged: &[PreparedTrack],
) -> Result<Vec<PreparedTrack>, PrepareError> {
    let streams = embedded::text_streams(&req.subtitle_tracks);
    if streams.is_empty() {
        return Ok(Vec::new());
    }
    let quick = crate::subcache::load_manifest(env.cache_root, Path::new(&req.path))
        .await
        .map(|m| m.tracks)
        .unwrap_or_default();
    let reusable = |stream: &embedded::TextStream| {
        let same = |t: &&PreparedTrack| {
            t.key == stream.key()
                && t.cues > 0
                && matches!(t.source, TrackSource::Embedded { index } if index == stream.index)
        };
        judged.iter().find(same).or_else(|| {
            quick
                .iter()
                .find(|t| same(t) && matches!(t.sync, SyncVerdict::Unchecked { .. }))
        })
    };
    let missing: Vec<embedded::TextStream> = streams
        .iter()
        .filter(|s| reusable(s).is_none())
        .cloned()
        .collect();
    let mut extracted = embedded::extract(env.ffmpeg_bin, &req.path, &missing, env.work_dir, None)
        .await
        .map_err(|e| PrepareError::Scratch(e.to_string()))?
        .into_iter();
    Ok(streams
        .iter()
        .filter_map(|stream| match reusable(stream) {
            // The probe is the newer word on language / title / flags.
            Some(track) => Some(PreparedTrack {
                sync: track.sync.clone(),
                ..embedded::track_from_vtt(stream, track.vtt.clone())
            }),
            None => extracted.next(),
        })
        .collect())
}

// stage: external
/// Subtitle files beside the video ([`super::external`]), read afresh each
/// time: they can change while the video does not.
async fn stage_external(req: &PrepareRequest) -> Vec<PreparedTrack> {
    let video = Path::new(&req.path);
    let Some(dir) = video.parent() else {
        return Vec::new();
    };
    let found = {
        let video = video.to_path_buf();
        tokio::task::spawn_blocking(move || external::discover(&video))
            .await
            .unwrap_or_default()
    };
    let mut tracks = Vec::new();
    for file in found {
        let (cues, sync) = match external::read(dir, &file).await {
            Ok(cues) => (cues, not_checked()),
            Err(e) => {
                tracing::warn!(path = %req.path, file = %file.file, error = %e, "subtitle file not read");
                let reason = e.to_string();
                (Vec::new(), SyncVerdict::Rejected { reason })
            }
        };
        tracks.push(PreparedTrack {
            key: format!("ext-{}", file.file),
            source: TrackSource::External { file: file.file },
            language: file.language,
            title: file.title,
            forced: file.forced,
            sdh: file.sdh,
            sync,
            cues: cues.len(),
            vtt: vtt::write(&cues),
        });
    }
    tracks
}

/// The verdict of a track the sync stage has not seen yet.
fn not_checked() -> SyncVerdict {
    SyncVerdict::Unchecked {
        reason: "not checked against the audio yet".into(),
    }
}

/// The image streams among a file's probed subtitle tracks, in the order worth
/// reading them: forced ones (they are meant to show unasked), then the
/// household's languages, then the rest.
pub fn image_streams(tracks: &[SubtitleTrack]) -> Vec<SubtitleTrack> {
    let mut seen = std::collections::HashSet::new();
    let mut streams: Vec<SubtitleTrack> = tracks
        .iter()
        .filter(|t| t.index >= 0 && image_codec(t).is_some() && seen.insert(t.index))
        .cloned()
        .collect();
    for t in &mut streams {
        t.forced |= embedded::title_marks_forced(t.title.as_deref());
    }
    streams.sort_by_key(|t| (!t.forced, language_rank(t.language.as_deref())));
    streams
}

/// The image streams worth reading while somebody watches a title nobody
/// prepared: the forced one, and the main one in the household's first
/// language, each only where no text track does that job already. The rest wait
/// for the nightly pass.
pub fn image_streams_at_play(tracks: &[SubtitleTrack]) -> Vec<SubtitleTrack> {
    let first = |t: &SubtitleTrack| language_rank(t.language.as_deref()) == 0;
    let untagged = |t: &SubtitleTrack| t.language.as_deref().and_then(whisper_code).is_none();
    // Untagged streams stand in only where nothing is tagged with it.
    let ours = |t: &SubtitleTrack| match tracks.iter().any(first) {
        true => first(t),
        false => untagged(t),
    };
    let text = embedded::text_streams(tracks);
    let has_text = |forced: bool| {
        text.iter()
            .any(|s| s.forced == forced && tracks.iter().any(|t| t.index == s.index && ours(t)))
    };
    let extra = |t: &SubtitleTrack| {
        let title = t.title.as_deref().unwrap_or("").to_lowercase();
        (
            title.contains("comment"),
            embedded::title_marks_sdh(t.title.as_deref()),
        )
    };
    let images = image_streams(tracks);
    [true, false]
        .into_iter()
        .filter(|forced| !has_text(*forced))
        .filter_map(|forced| {
            images
                .iter()
                .filter(|t| t.forced == forced && ours(t))
                .min_by_key(|t| extra(t))
                .cloned()
        })
        .collect()
}

fn image_codec(track: &SubtitleTrack) -> Option<ImageCodec> {
    ImageCodec::from_name(track.codec.as_deref().unwrap_or("").trim())
}

/// The key of the track read from image stream `index`.
pub fn image_key(index: i64) -> String {
    format!("ocr-{index}")
}

/// Reads a file's image streams into text one after another, having copied
/// them all out in one pass over the file.
pub struct ImageReader<'a> {
    tools: &'a OcrTools,
    source: &'a Path,
    shared: Option<ocr::ExtractedStreams>,
}

impl<'a> ImageReader<'a> {
    pub async fn open(tools: &'a OcrTools, source: &'a Path, streams: &[SubtitleTrack]) -> Self {
        let wanted = Self::wanted(streams);
        Self::from_extraction(tools, source, ocr::extract(tools, source, &wanted).await)
    }

    pub(crate) async fn open_with_picture_preview<Fut: std::future::Future<Output = ()> + Send>(
        tools: &'a OcrTools,
        source: &'a Path,
        streams: &[SubtitleTrack],
        track: &SubtitleTrack,
        coverage: Option<&std::sync::atomic::AtomicU64>,
        publish: impl FnMut(Vec<crate::subs::Cue>) -> Fut + Send,
    ) -> Self {
        let wanted = Self::wanted(streams);
        let result = ocr::extract_with_picture_preview(
            tools,
            source,
            &wanted,
            track.index,
            track.language.as_deref(),
            coverage,
            publish,
        )
        .await;
        Self::from_extraction(tools, source, result)
    }

    fn wanted(streams: &[SubtitleTrack]) -> Vec<(i64, ImageCodec)> {
        streams
            .iter()
            .filter_map(|track| Some((track.index, image_codec(track)?)))
            .collect()
    }

    fn from_extraction(
        tools: &'a OcrTools,
        source: &'a Path,
        result: Result<ocr::ExtractedStreams, OcrError>,
    ) -> Self {
        // One stream that cannot be copied fails the shared pass; the others
        // are then read on their own.
        let shared = match result {
            Ok(streams) => Some(streams),
            Err(e) => {
                tracing::warn!(path = %source.display(), error = %e, "image subtitles not copied out together");
                None
            }
        };
        ImageReader {
            tools,
            source,
            shared,
        }
    }

    /// One stream as a track, and the error when it failed in a way that may
    /// pass. A stream that could not be read has no cues and the reason in its
    /// verdict, and is never offered.
    pub async fn read(&self, stream: &SubtitleTrack) -> (PreparedTrack, Option<String>) {
        let codec = stream.codec.as_deref().unwrap_or("").trim();
        let language = stream.language.as_deref();
        let read = match &self.shared {
            Some(s) => s.read(self.tools, stream.index, codec, language).await,
            None => {
                ocr::read_image_track(self.tools, self.source, stream.index, codec, language).await
            }
        };
        let mut retry = None;
        let (cues, sync) = match read {
            Ok(cues) => (cues, not_checked()),
            Err(e) => {
                tracing::warn!(path = %self.source.display(), index = stream.index, error = %e, "image subtitles not read");
                let reason = e.to_string();
                if matches!(
                    e,
                    OcrError::Extract(_) | OcrError::Engine(_) | OcrError::Io(_)
                ) {
                    retry = Some(reason.clone());
                }
                (Vec::new(), SyncVerdict::Rejected { reason })
            }
        };
        let track = PreparedTrack {
            key: image_key(stream.index),
            source: TrackSource::Ocr {
                index: stream.index,
            },
            language: stream.language.clone(),
            title: stream.title.clone(),
            forced: stream.forced,
            sdh: embedded::title_marks_sdh(stream.title.as_deref()),
            sync,
            cues: cues.len(),
            vtt: vtt::write(&cues),
        };
        (track, retry)
    }
}

// stage: ocr
/// Image subtitle streams read into text ([`ImageReader`]), appended to
/// `tracks`; `retry` is set when one failed for a reason that may pass. Each
/// finished stream is saved at once, so a disc with dozens of them gets done
/// over several nights if one is not enough.
async fn stage_ocr(
    env: PrepareEnv<'_>,
    req: &PrepareRequest,
    cached: &[PreparedTrack],
    made_from: crate::subcache::SourceIdentity,
    tracks: &mut Vec<PreparedTrack>,
    retry: &mut Option<String>,
) {
    let Some(tools) = &env.tools.ocr else {
        return;
    };
    let source = Path::new(&req.path);
    let mut unread = Vec::new();
    for stream in image_streams(&req.subtitle_tracks) {
        let origin = TrackSource::Ocr {
            index: stream.index,
        };
        match cached.iter().find(|t| t.source == origin) {
            Some(track) => tracks.push(track.clone()),
            None => unread.push(stream),
        }
    }
    if unread.is_empty() {
        return;
    }
    let reader = ImageReader::open(tools, source, &unread).await;
    for stream in &unread {
        let (track, failed) = reader.read(stream).await;
        tracks.push(track);
        if failed.is_some() {
            *retry = failed;
        }
        let so_far = Manifest {
            tracks: tracks.clone(),
            complete: false,
            rule: req.rule,
        };
        crate::subcache::store_progress(env.cache_root, source, &so_far, made_from).await;
    }
}

/// The file's speech activity, decoded at most once per preparation.
enum Audio {
    NotHeard,
    Heard(SpeechActivity),
    Unreadable(String),
}

// stage: sync
/// Check each track not yet judged against the audio ([`super::sync`]): one
/// that is confidently off is stored corrected, one that cannot be placed is
/// rejected. Tracks kept from an earlier preparation keep their verdict.
async fn stage_sync(
    env: PrepareEnv<'_>,
    req: &PrepareRequest,
    audio: &mut Audio,
    tracks: &mut [PreparedTrack],
) {
    for track in tracks {
        if track.cues == 0 || !matches!(track.sync, SyncVerdict::Unchecked { .. }) {
            continue;
        }
        // Too short to judge whatever the audio says: not worth hearing it.
        if track.cues < sync::MIN_CUES {
            track.sync = SyncVerdict::Unchecked {
                reason: "too_few_cues".into(),
            };
            continue;
        }
        if matches!(audio, Audio::NotHeard) {
            let input = Path::new(&req.path);
            *audio = match SpeechActivity::decode(env.ffmpeg_bin, input, req.audio_index).await {
                Ok(activity) => Audio::Heard(activity),
                Err(e) => {
                    tracing::warn!(path = %req.path, error = %e, "audio not decoded; subtitle timing unchecked");
                    Audio::Unreadable(e.to_string())
                }
            };
        }
        track.sync = match audio {
            Audio::Heard(activity) => {
                let (verdict, cues) = sync::check(activity, &vtt::parse(&track.vtt));
                if matches!(verdict, SyncVerdict::Shifted { .. }) {
                    track.cues = cues.len();
                    track.vtt = vtt::write(&cues);
                }
                verdict
            }
            Audio::Unreadable(reason) => SyncVerdict::Unchecked {
                reason: format!("audio not decoded: {reason}"),
            },
            Audio::NotHeard => unreachable!("set above"),
        };
    }
}

/// Fewer cues than this is not a title's whole dialogue, whatever the flags
/// say: a forced track that nobody marked as one.
const MIN_FULL_CUES: usize = 20;

fn is_full(track: &PreparedTrack) -> bool {
    !track.forced && track.cues >= MIN_FULL_CUES
}

/// Whether a viewer already has the whole dialogue in `language`. A forced
/// track carries only the foreign lines; an untagged one is taken to be the
/// household's language, as media-core does when it asks.
fn has_full_track(tracks: &[PreparedTrack], language: &str) -> bool {
    let wanted = whisper_code(language);
    tracks
        .iter()
        .filter(|t| t.offered() && is_full(t))
        .any(|t| {
            let code = t.language.as_deref().and_then(whisper_code);
            code.is_none() || code == wanted
        })
}

// stage: generate
/// A track transcribed from the audio ([`super::generate`]): the one an
/// earlier preparation made, or a new one when the request allows it. Progress
/// is kept under the cache directory, which survives a restart, and removed
/// once the track exists.
async fn stage_generate(
    env: PrepareEnv<'_>,
    req: &PrepareRequest,
    cached: &[PreparedTrack],
    started: Instant,
) -> (Option<PreparedTrack>, Option<Generation>) {
    let done = cached
        .iter()
        .find(|t| matches!(t.source, TrackSource::Generated { .. }));
    if let Some(track) = done {
        return (Some(track.clone()), Some(Generation::Done));
    }
    if !req.generate {
        return (None, None);
    }
    let Some(tools) = &env.tools.speech else {
        return (None, Some(Generation::Unavailable));
    };
    let progress = env.cache_root.join(GENERATING_DIRNAME).join({
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        req.path.hash(&mut h);
        format!("{:016x}", h.finish())
    });
    let run = generate::generate_only(
        tools,
        Path::new(&req.path),
        req.audio_index,
        req.wanted(),
        &progress,
        |done| tracing::debug!(path = %req.path, done, "transcribing"),
    );
    // What the earlier stages took comes out of the same budget.
    let budget = req.budget_secs.map_or(Duration::MAX, |b| {
        Duration::from_secs(b).saturating_sub(started.elapsed())
    });
    let result = match tokio::time::timeout(budget, run).await {
        Err(_) => return (None, Some(Generation::Partial)),
        Ok(result) => result,
    };
    match result {
        Ok(made) => {
            let _ = tokio::fs::remove_dir_all(&progress).await;
            tracing::info!(
                path = %req.path,
                cues = made.cues.len(),
                audio_secs = made.audio_seconds,
                wall_secs = made.wall_seconds,
                "subtitles generated"
            );
            let track = PreparedTrack {
                key: format!("gen-{}", made.audio_index),
                source: TrackSource::Generated {
                    audio_index: made.audio_index,
                },
                language: Some(made.language),
                title: None,
                forced: false,
                sdh: false,
                sync: not_checked(),
                cues: made.cues.len(),
                vtt: vtt::write(&made.cues),
            };
            (Some(track), Some(Generation::Done))
        }
        Err(GenError::Unavailable(_)) => (None, Some(Generation::Unavailable)),
        // The file's own nature: asking again would end the same way.
        Err(e @ (GenError::NoAudio | GenError::OtherLanguage(_) | GenError::UnknownLanguage)) => {
            tracing::info!(path = %req.path, reason = %e, "no subtitles to generate");
            let _ = tokio::fs::remove_dir_all(&progress).await;
            (None, Some(Generation::Failed))
        }
        // A killed process, a full disk, a read error: keep what is done.
        Err(e) => {
            tracing::warn!(path = %req.path, error = %e, "transcription interrupted");
            (None, Some(Generation::Interrupted))
        }
    }
}

/// Make every key a valid, distinct served name. Stages pick stable keys
/// (`emb-2`, `ocr-4`); this only has work to do if one of them slips.
fn unique_keys(tracks: &mut [PreparedTrack]) {
    let mut seen = std::collections::HashSet::new();
    for track in tracks {
        let mut key: String = track
            .key
            .to_ascii_lowercase()
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .collect::<String>()
            .trim_matches('-')
            .chars()
            .take(48)
            .collect();
        if !is_valid_key(&key) {
            key = track.source.slug().to_string();
        }
        let base = key.clone();
        let mut n = 2;
        while !seen.insert(key.clone()) {
            key = format!("{base}-{n}");
            n += 1;
        }
        track.key = key;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::subs::embedded::testing::{calls, write_stub};

    fn probed(index: i64, codec: &str, language: &str) -> SubtitleTrack {
        SubtitleTrack {
            index,
            codec: Some(codec.into()),
            language: Some(language.into()),
            title: None,
            forced: false,
        }
    }

    struct Fixture {
        tmp: tempfile::TempDir,
        source: std::path::PathBuf,
        cache: std::path::PathBuf,
        work: std::path::PathBuf,
        ffmpeg: String,
        tools: Tools,
    }

    fn fixture() -> Fixture {
        let tmp = tempfile::tempdir().unwrap();
        let source = tmp.path().join("movie.mkv");
        std::fs::write(&source, b"source bytes").unwrap();
        Fixture {
            source,
            cache: tmp.path().join("subcache"),
            work: tmp.path().join("work"),
            ffmpeg: write_stub(tmp.path(), false, None)
                .to_string_lossy()
                .into_owned(),
            tools: Tools::default(),
            tmp,
        }
    }

    async fn identity(f: &Fixture) -> crate::subcache::SourceIdentity {
        crate::subcache::source_identity(&f.source).await.unwrap()
    }

    async fn store(f: &Fixture, manifest: &Manifest) {
        assert!(
            crate::subcache::store_manifest(&f.cache, &f.source, manifest, identity(f).await).await
        );
    }

    impl Fixture {
        fn env(&self) -> PrepareEnv<'_> {
            PrepareEnv {
                ffmpeg_bin: &self.ffmpeg,
                tools: &self.tools,
                cache_root: &self.cache,
                work_dir: &self.work,
            }
        }

        fn request(&self, tracks: Vec<SubtitleTrack>) -> PrepareRequest {
            PrepareRequest {
                path: self.source.to_string_lossy().into_owned(),
                subtitle_tracks: tracks,
                audio_index: None,
                generate: true,
                rule: 0,
                budget_secs: None,
                language: Some("eng".into()),
            }
        }
    }

    #[tokio::test]
    async fn every_text_stream_is_prepared_in_one_pass_and_stored_complete() {
        let f = fixture();
        let req = f.request(vec![
            probed(2, "subrip", "eng"),
            probed(3, "hdmv_pgs_subtitle", "eng"),
            probed(4, "ass", "spa"),
        ]);

        let summary = prepare(f.env(), &req).await.unwrap();

        assert_eq!(calls(f.tmp.path()), 1);
        let got: Vec<(&str, &str, usize)> = summary
            .tracks
            .iter()
            .map(|t| (t.key.as_str(), t.source, t.cues))
            .collect();
        assert_eq!(got, [("emb-2", "embedded", 1), ("emb-4", "embedded", 1)]);
        assert!(summary.seconds >= 0.0);
        let json = serde_json::to_value(&summary).unwrap();
        assert_eq!(json["tracks"][1]["language"], "spa");
        assert_eq!(json["tracks"][0]["sync"]["status"], "unchecked");
        assert!(
            json["tracks"][0].get("vtt").is_none(),
            "the summary carries no cue bodies"
        );

        let stored = crate::subcache::load_manifest(&f.cache, &f.source)
            .await
            .unwrap();
        assert!(stored.complete);
        assert_eq!(stored.offered().count(), 2);
        assert!(stored.tracks[1].vtt.contains("stream 0:4"));
    }

    #[tokio::test]
    async fn a_quick_extraction_already_in_the_cache_is_not_demuxed_again() {
        let f = fixture();
        let quick = embedded::extract(
            &f.ffmpeg,
            &f.source.to_string_lossy(),
            &embedded::text_streams(&[probed(2, "subrip", "eng")]),
            &f.work,
            None,
        )
        .await
        .unwrap();
        store(
            &f,
            &Manifest {
                tracks: quick,
                complete: false,
                rule: 0,
            },
        )
        .await;
        assert_eq!(calls(f.tmp.path()), 1);

        // The same stream again: served from the cache, no ffmpeg at all.
        let same = prepare(f.env(), &f.request(vec![probed(2, "subrip", "eng")]))
            .await
            .unwrap();
        assert_eq!(calls(f.tmp.path()), 1);
        assert_eq!(same.tracks.len(), 1);

        // That preparation stored a complete manifest; a later quick result
        // cannot take its place.
        let kept = crate::subcache::merge_manifest(
            &f.cache,
            &f.source,
            Manifest::default(),
            identity(&f).await,
        )
        .await;
        assert!(kept.complete);
    }

    #[tokio::test]
    async fn a_file_without_subtitles_is_stored_complete_and_empty() {
        let f = fixture();

        let summary = prepare(f.env(), &f.request(Vec::new())).await.unwrap();

        assert!(summary.tracks.is_empty());
        assert_eq!(calls(f.tmp.path()), 0);
        let stored = crate::subcache::load_manifest(&f.cache, &f.source)
            .await
            .unwrap();
        assert!(stored.complete && stored.tracks.is_empty());
    }

    #[tokio::test]
    async fn a_stream_that_does_not_convert_is_recorded_but_not_offered() {
        let mut f = fixture();
        f.ffmpeg = write_stub(f.tmp.path(), false, Some(3))
            .to_string_lossy()
            .into_owned();
        let req = f.request(vec![probed(2, "subrip", "eng"), probed(3, "subrip", "spa")]);

        let summary = prepare(f.env(), &req).await.unwrap();

        assert_eq!(summary.tracks[0].cues, 1);
        assert_eq!(summary.tracks[1].cues, 0);
        assert!(matches!(
            summary.tracks[1].sync,
            SyncVerdict::Rejected { .. }
        ));
        let stored = crate::subcache::load_manifest(&f.cache, &f.source)
            .await
            .unwrap();
        assert_eq!(stored.offered().count(), 1);
    }

    #[tokio::test]
    async fn a_subtitle_file_beside_the_video_is_read_but_not_offered_unchecked() {
        let f = fixture();
        std::fs::write(
            f.tmp.path().join("movie.en.srt"),
            "1\n00:00:01,000 --> 00:00:02,000\nHello\n",
        )
        .unwrap();

        let summary = prepare(f.env(), &f.request(Vec::new())).await.unwrap();

        let track = &summary.tracks[0];
        assert_eq!(
            (track.key.as_str(), track.source),
            ("ext-movie-en-srt", "external")
        );
        assert_eq!((track.language.as_deref(), track.cues), (Some("eng"), 1));
        assert!(!track.offered, "too short to be checked: {:?}", track.sync);
    }

    fn text_track(title: Option<&str>, language: Option<&str>, cues: usize) -> PreparedTrack {
        let mut probed = probed(2, "subrip", language.unwrap_or(""));
        probed.title = title.map(String::from);
        let stream = &embedded::text_streams(&[probed])[0];
        PreparedTrack {
            cues,
            ..embedded::track_from_vtt(stream, String::new())
        }
    }

    #[test]
    fn a_full_track_is_long_unforced_and_in_the_language() {
        let has =
            |title, language, cues| has_full_track(&[text_track(title, language, cues)], "eng");
        assert!(has(None, Some("eng"), 400));
        assert!(has(Some("SDH"), Some("en"), 400));
        assert!(
            has(None, None, 400),
            "untagged is taken for the household's"
        );
        assert!(!has(None, Some("spa"), 400));
        assert!(!has(None, Some("eng"), 3), "a forced track nobody marked");
        for title in ["English (Forced)", "Signs & Songs", "FORCED"] {
            assert!(!has(Some(title), Some("eng"), 400), "{title}");
        }
        let mut rejected = text_track(None, Some("eng"), 400);
        rejected.sync = SyncVerdict::Rejected { reason: "".into() };
        assert!(!has_full_track(&[rejected], "eng"));
    }

    #[tokio::test]
    async fn transcription_needs_leave_and_a_speech_model() {
        let f = fixture();
        let mut req = f.request(Vec::new());
        let asked = prepare(f.env(), &req).await.unwrap().generation;
        assert_eq!(asked, Some(Generation::Unavailable));
        req.generate = false;
        assert_eq!(prepare(f.env(), &req).await.unwrap().generation, None);
    }

    /// Tools whose speech model detects English and then runs `transcribe`.
    fn speech(dir: &Path, transcribe: &str) -> Tools {
        use std::os::unix::fs::PermissionsExt;
        let script = |name: &str, body: &str| {
            let path = dir.join(name);
            std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            path.to_string_lossy().into_owned()
        };
        script(
            "ffprobe",
            r#"echo '{"streams":[{"index":1,"disposition":{"default":1}}],"format":{"duration":"60.0"}}'"#,
        );
        let ffmpeg_bin = script("ffmpeg", r"head -c 1920000 /dev/zero | tr '\000' 'A'");
        let whisper_bin = script(
            "whisper-cli",
            &format!(
                "case \"$*\" in *-dl*) echo 'auto-detected language: en (p = 0.97)'; exit 0;; esac\n{transcribe}"
            ),
        );
        let model_path = dir.join("model.bin");
        std::fs::write(&model_path, b"m").unwrap();
        Tools {
            ocr: None,
            speech: Some(GenTools {
                ffmpeg_bin,
                whisper_bin,
                model_path,
                threads: 1,
            }),
        }
    }

    #[tokio::test]
    async fn a_killed_transcription_keeps_its_progress_and_may_be_asked_for_again() {
        let mut f = fixture();
        f.tools = speech(f.tmp.path(), "kill -9 $$");
        let summary = prepare(f.env(), &f.request(Vec::new())).await.unwrap();
        assert_eq!(summary.generation, Some(Generation::Interrupted));
        let kept = std::fs::read_dir(f.cache.join(GENERATING_DIRNAME))
            .unwrap()
            .count();
        assert_eq!(kept, 1);
    }

    #[tokio::test]
    async fn tracks_saved_by_a_preparation_that_was_cut_off_are_used() {
        let f = fixture();
        let read = PreparedTrack {
            key: "ocr-3".into(),
            source: TrackSource::Ocr { index: 3 },
            ..text_track(None, Some("eng"), 400)
        };
        let progress = Manifest {
            tracks: vec![read],
            complete: false,
            rule: 0,
        };
        crate::subcache::store_progress(&f.cache, &f.source, &progress, identity(&f).await).await;
        let mut env = f.env();
        // An OCR tool that cannot run: reading the image again would fail.
        let tools = Tools {
            ocr: Some(OcrTools {
                ffmpeg_bin: "/nonexistent".into(),
                tesseract_bin: Some("/nonexistent".into()),
                threads: 1,
                background: None,
            }),
            speech: None,
        };
        env.tools = &tools;
        let req = f.request(vec![probed(3, "hdmv_pgs_subtitle", "eng")]);
        let summary = prepare(env, &req).await.unwrap();
        assert_eq!((summary.tracks[0].cues, summary.retry), (400, None));
        assert!(
            crate::subcache::load_progress(&f.cache, &f.source)
                .await
                .is_none()
        );

        // Without that progress the failure is one worth another try.
        std::fs::remove_dir_all(&f.cache).unwrap();
        let summary = prepare(env, &req).await.unwrap();
        assert_eq!(summary.tracks[0].cues, 0);
    }

    #[tokio::test]
    async fn a_generated_track_survives_a_later_preparation_until_the_rule_changes() {
        let f = fixture();
        let made = PreparedTrack {
            key: "gen-1".into(),
            source: TrackSource::Generated { audio_index: 1 },
            language: Some("eng".into()),
            title: None,
            forced: false,
            sdh: false,
            sync: SyncVerdict::Verified {
                offset_ms: 0,
                confidence: 1.0,
            },
            cues: 1,
            vtt: "WEBVTT\n\n00:00:01.000 --> 00:00:02.000\nHi\n".into(),
        };
        let manifest = Manifest {
            tracks: vec![made],
            complete: true,
            rule: 0,
        };
        store(&f, &manifest).await;
        let mut req = f.request(Vec::new());
        req.generate = false;

        let kept = prepare(f.env(), &req).await.unwrap();
        assert_eq!(kept.tracks.len(), 1);
        assert_eq!(kept.generation, Some(Generation::Done));

        req.rule = 1;
        assert!(prepare(f.env(), &req).await.unwrap().tracks.is_empty());
    }

    #[tokio::test]
    async fn a_missing_source_is_an_error_and_stores_nothing() {
        let f = fixture();
        let mut req = f.request(vec![probed(2, "subrip", "eng")]);
        req.path = f.tmp.path().join("gone.mkv").to_string_lossy().into_owned();

        assert_eq!(
            prepare(f.env(), &req).await,
            Err(PrepareError::SourceMissing)
        );
        assert_eq!(calls(f.tmp.path()), 0);
        assert!(!f.cache.exists());
    }

    #[test]
    fn keys_end_up_valid_and_distinct() {
        let track = |key: &str, source: TrackSource| PreparedTrack {
            key: key.into(),
            source,
            language: None,
            title: None,
            forced: false,
            sdh: false,
            sync: SyncVerdict::Unchecked { reason: "".into() },
            cues: 1,
            vtt: String::new(),
        };
        let mut tracks = vec![
            track("emb-2", TrackSource::Embedded { index: 2 }),
            track("emb-2", TrackSource::Embedded { index: 2 }),
            track(
                "Movie.EN.srt",
                TrackSource::External {
                    file: "Movie.EN.srt".into(),
                },
            ),
            track("../..", TrackSource::Ocr { index: 4 }),
        ];

        unique_keys(&mut tracks);

        let keys: Vec<&str> = tracks.iter().map(|t| t.key.as_str()).collect();
        assert_eq!(keys, ["emb-2", "emb-2-2", "movie-en-srt", "ocr"]);
        assert!(keys.iter().all(|k| is_valid_key(k)));
    }

    #[test]
    fn at_play_only_the_forced_and_the_main_track_of_the_first_language_are_read() {
        let t = |index, codec: &str, language: &str, title: &str, forced| SubtitleTrack {
            title: Some(title.into()),
            forced,
            ..probed(index, codec, language)
        };
        let pgs = "hdmv_pgs_subtitle";
        let picked = |tracks: &[SubtitleTrack]| -> Vec<i64> {
            image_streams_at_play(tracks)
                .iter()
                .map(|t| t.index)
                .collect()
        };
        let disc = [
            t(2, pgs, "fre", "", false),
            t(3, pgs, "eng", "Commentary", false),
            t(4, pgs, "eng", "SDH", false),
            t(5, pgs, "eng", "", false),
            t(6, pgs, "eng", "Forced", false),
            t(7, pgs, "fre", "", true),
        ];
        assert_eq!(picked(&disc), [6, 5]);
        // A text track that does the job spares the reading.
        let mut with_text = disc.to_vec();
        with_text.push(t(8, "subrip", "eng", "", false));
        assert_eq!(picked(&with_text), [6]);
        with_text.push(t(9, "subrip", "eng", "", true));
        assert_eq!(picked(&with_text), [0i64; 0]);
        // Nothing in the household's language; or nothing tagged at all.
        assert_eq!(picked(&disc[..1]), [0i64; 0]);
        assert_eq!(picked(&[t(2, pgs, "und", "", false)]), [2]);
        // Non-selected foreign picture tracks are skipped when good text exists,
        // while common formats (VobSub/DVB) and forced tracks in our language match.
        let foreign_with_text = [
            t(2, "subrip", "eng", "", false),
            t(3, "dvd_subtitle", "spa", "", false),
            t(4, "dvb_subtitle", "fre", "", true),
        ];
        assert_eq!(picked(&foreign_with_text), [0i64; 0]);
        let mixed_formats = [
            t(2, "dvd_subtitle", "eng", "", false),
            t(3, "dvb_subtitle", "eng", "", true),
        ];
        assert_eq!(picked(&mixed_formats), [3, 2]);
    }
}
