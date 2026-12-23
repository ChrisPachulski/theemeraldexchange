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
use super::ocr::{self, ImageCodec, OcrTools};
use super::offer::{is_valid_key, source_label};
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
    /// How long a transcription may run. Its progress is kept, and the next
    /// request for this file continues it.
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
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum PrepareError {
    /// The source file is not there (deleted or renamed since the scan).
    #[error("source file not found")]
    SourceMissing,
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

    let cached = cached_tracks(env, req).await;
    let mut tracks = stage_embedded(env, req, &cached).await?;
    tracks.extend(stage_external(env, req).await);
    tracks.extend(stage_ocr(env, req, &cached).await);
    let mut audio = Audio::NotHeard;
    stage_sync(env, req, &mut audio, &mut tracks).await;
    let mut generation = None;
    if !has_full_track(&tracks, req.wanted()) {
        let (track, outcome) = stage_generate(env, req, &cached).await;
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
    };
    let manifest = Manifest {
        tracks,
        complete: true,
        rule: req.rule,
    };
    if !crate::subcache::store_manifest(env.cache_root, source, &manifest).await {
        return Err(PrepareError::Store);
    }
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
        sync: track.sync.clone(),
    }
}

/// Finished tracks of an earlier preparation of this same file under the same
/// rule. Reading images and transcribing cost minutes to hours, so a file that
/// is prepared again for another reason (a new subtitle file beside it) keeps
/// them.
async fn cached_tracks(env: PrepareEnv<'_>, req: &PrepareRequest) -> Vec<PreparedTrack> {
    crate::subcache::load_manifest(env.cache_root, Path::new(&req.path))
        .await
        .filter(|m| m.complete && m.rule == req.rule)
        .map(|m| m.tracks.into_iter().filter(|t| t.cues > 0).collect())
        .unwrap_or_default()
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
    let mut extracted = embedded::extract(env.ffmpeg_bin, &req.path, &missing, env.work_dir)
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
async fn stage_external(env: PrepareEnv<'_>, req: &PrepareRequest) -> Vec<PreparedTrack> {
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
        let (cues, sync) = match external::read(env.ffmpeg_bin, dir, &file).await {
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

// stage: ocr
/// Image subtitle streams read into text ([`super::ocr`]). A stream that could
/// not be read is recorded with the reason and never offered.
async fn stage_ocr(
    env: PrepareEnv<'_>,
    req: &PrepareRequest,
    cached: &[PreparedTrack],
) -> Vec<PreparedTrack> {
    let Some(tools) = &env.tools.ocr else {
        return Vec::new();
    };
    let mut tracks = Vec::new();
    for stream in &req.subtitle_tracks {
        let codec = stream.codec.as_deref().unwrap_or("").trim();
        if ImageCodec::from_name(codec).is_none() {
            continue;
        }
        let source = TrackSource::Ocr {
            index: stream.index,
        };
        if let Some(track) = cached.iter().find(|t| t.source == source) {
            tracks.push(track.clone());
            continue;
        }
        let read = ocr::read_image_track(
            tools,
            Path::new(&req.path),
            stream.index,
            codec,
            stream.language.as_deref(),
        )
        .await;
        let (cues, sync) = match read {
            Ok(cues) => (cues, not_checked()),
            Err(e) => {
                tracing::warn!(path = %req.path, index = stream.index, error = %e, "image subtitles not read");
                let reason = e.to_string();
                (Vec::new(), SyncVerdict::Rejected { reason })
            }
        };
        tracks.push(PreparedTrack {
            key: format!("ocr-{}", stream.index),
            source,
            language: stream.language.clone(),
            title: stream.title.clone(),
            forced: stream.forced,
            sdh: embedded::title_marks_sdh(stream.title.as_deref()),
            sync,
            cues: cues.len(),
            vtt: vtt::write(&cues),
        });
    }
    tracks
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

/// Whether a viewer already has the whole dialogue in `language`. A forced
/// track carries only the foreign lines; an untagged one is taken to be the
/// household's language, as media-core does when it asks.
fn has_full_track(tracks: &[PreparedTrack], language: &str) -> bool {
    let wanted = whisper_code(language);
    tracks.iter().filter(|t| t.offered() && !t.forced).any(|t| {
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
    let budget = req.budget_secs.map_or(Duration::MAX, Duration::from_secs);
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
        Err(e) => {
            tracing::warn!(path = %req.path, error = %e, "subtitles not generated");
            let _ = tokio::fs::remove_dir_all(&progress).await;
            (None, Some(Generation::Failed))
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
        )
        .await
        .unwrap();
        crate::subcache::store_manifest(
            &f.cache,
            &f.source,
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
        let kept = crate::subcache::merge_manifest(&f.cache, &f.source, Manifest::default()).await;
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

    #[tokio::test]
    async fn transcription_is_only_for_a_title_without_a_full_track_in_the_language() {
        let f = fixture();
        let generation = async |tracks: Vec<SubtitleTrack>, allowed: bool| {
            let req = PrepareRequest {
                generate: allowed,
                ..f.request(tracks)
            };
            prepare(f.env(), &req).await.unwrap().generation
        };
        // The fixture has no speech model, so "asked for" reads as unavailable.
        let asked = Some(Generation::Unavailable);
        let forced = SubtitleTrack {
            forced: true,
            ..probed(2, "subrip", "eng")
        };
        assert_eq!(generation(vec![], true).await, asked);
        assert_eq!(generation(vec![], false).await, None);
        assert_eq!(
            generation(vec![probed(2, "subrip", "spa")], true).await,
            asked
        );
        assert_eq!(generation(vec![forced], true).await, asked);
        assert_eq!(
            generation(vec![probed(2, "subrip", "en")], true).await,
            None
        );
        assert_eq!(
            generation(vec![probed(2, "subrip", "und")], true).await,
            None
        );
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
        crate::subcache::store_manifest(&f.cache, &f.source, &manifest).await;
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
}
