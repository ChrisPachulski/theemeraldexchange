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
//! 5. **generate** — when nothing usable came out of 1–4 and the request
//!    allows it, a track transcribed from the audio.
//! 6. **store** — the result replaces whatever the cache held.
//!
//! Stages 2–5 live in sibling modules that are wired in at the marked
//! `// stage:` seams below; until then each seam contributes nothing, so a
//! prepared file offers exactly its embedded text tracks.

use std::path::Path;
use std::time::Instant;

use media_core::models::SubtitleTrack;
use serde::{Deserialize, Serialize};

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
    /// The title's spoken language (ISO 639), when media-core knows it.
    #[serde(default)]
    pub language: Option<String>,
}

/// The programs a preparation may use beyond ffmpeg. The default has none: a
/// stage without its tool contributes nothing.
#[derive(Debug, Clone, Default)]
pub struct Tools {
    /// Reads image subtitles into text.
    pub ocr: Option<OcrTools>,
}

impl Tools {
    pub fn from_env(ffmpeg_bin: &str) -> Self {
        Tools {
            ocr: Some(OcrTools::from_env(ffmpeg_bin)).filter(OcrTools::available),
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
    let mut tracks = stage_embedded(env, req).await?;
    tracks.extend(stage_external(env, req).await);
    tracks.extend(stage_ocr(env, req, &cached).await);
    let mut audio = Audio::NotHeard;
    stage_sync(env, req, &mut audio, &mut tracks).await;
    if req.generate
        && !tracks.iter().any(PreparedTrack::offered)
        && let Some(generated) = stage_generate(env, req).await
    {
        let mut generated = [generated];
        stage_sync(env, req, &mut audio, &mut generated).await;
        tracks.extend(generated);
    }
    unique_keys(&mut tracks);

    let summary = PrepareSummary {
        tracks: tracks.iter().map(summarize).collect(),
        seconds: 0.0,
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
) -> Result<Vec<PreparedTrack>, PrepareError> {
    let streams = embedded::text_streams(&req.subtitle_tracks);
    if streams.is_empty() {
        return Ok(Vec::new());
    }
    let cached = crate::subcache::load_manifest(env.cache_root, Path::new(&req.path))
        .await
        .map(|m| m.tracks)
        .unwrap_or_default();
    let reusable = |stream: &embedded::TextStream| {
        cached.iter().find(|t| {
            t.key == stream.key()
                && t.cues > 0
                && matches!(t.source, TrackSource::Embedded { index } if index == stream.index)
                && matches!(t.sync, SyncVerdict::Unchecked { .. })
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
            Some(track) => Some(embedded::track_from_vtt(stream, track.vtt.clone())),
            None => extracted.next(),
        })
        .collect())
}

// stage: external
/// Subtitle files beside the video (`subs::external`). Not wired yet: no
/// tracks.
async fn stage_external(_env: PrepareEnv<'_>, _req: &PrepareRequest) -> Vec<PreparedTrack> {
    Vec::new()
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
            Ok(cues) => (
                cues,
                SyncVerdict::Unchecked {
                    reason: "not checked against the audio yet".into(),
                },
            ),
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

// stage: generate
/// A track transcribed from the audio (`subs::generate`), asked for only
/// when the request allows it and nothing else can be offered. Not wired yet:
/// none.
async fn stage_generate(_env: PrepareEnv<'_>, _req: &PrepareRequest) -> Option<PreparedTrack> {
    None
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
