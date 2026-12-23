//! The embedded-text stage: every text subtitle stream of a container written
//! out as WebVTT by ONE ffmpeg pass.
//!
//! Matroska interleaves subtitle packets with the video, so collecting one
//! stream's cues demuxes the whole file (42 s for a 7.4 GB UHD WEB-DL on the
//! NAS). Asking for every text stream in the same invocation, one output per
//! stream, costs that demux once instead of once per stream.
//!
//! The pass never shares a process with playback: it is a separate ffmpeg
//! under `nice -n 19`, with no video or audio mapped.

use std::path::{Path, PathBuf};

use media_core::launch::{self, Tool};
use media_core::models::SubtitleTrack;

use super::background::Background;
use super::{PreparedTrack, SyncVerdict, TrackSource, vtt};

/// One text subtitle stream of a source file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextStream {
    /// Absolute stream index (`-map 0:<index>`).
    pub index: i64,
    pub language: Option<String>,
    pub title: Option<String>,
    pub forced: bool,
    pub sdh: bool,
}

impl TextStream {
    /// The manifest key of this stream's track.
    pub fn key(&self) -> String {
        key(self.index)
    }
}

/// The manifest key of the embedded stream at `index`.
pub fn key(index: i64) -> String {
    format!(
        "{}-{}",
        TrackSource::Embedded { index }.slug(),
        index.max(0)
    )
}

/// Whether a container title marks a track as written for the hearing
/// impaired. The probe keeps no `hearing_impaired` disposition, so the label
/// is all there is to go on.
pub fn title_marks_sdh(title: Option<&str>) -> bool {
    let Some(title) = title else {
        return false;
    };
    let lower = title.to_lowercase();
    lower.contains("hearing")
        || lower.contains("closed caption")
        || lower
            .split(|c: char| !c.is_alphanumeric())
            .any(|word| matches!(word, "sdh" | "cc" | "hi"))
}

/// Whether a container title says the track carries only part of the dialogue
/// (foreign lines, signs). Many files say so there and leave the forced flag
/// unset.
pub fn title_marks_forced(title: Option<&str>) -> bool {
    title.is_some_and(|t| {
        t.to_lowercase()
            .split(|c: char| !c.is_alphanumeric())
            .any(|word| matches!(word, "forced" | "signs" | "forzados" | "forcés" | "forces"))
    })
}

/// The text streams among a file's probed subtitle tracks, in probe order.
/// Image streams (PGS / VOBSUB) are left to the OCR stage.
pub fn text_streams(tracks: &[SubtitleTrack]) -> Vec<TextStream> {
    let mut seen = std::collections::HashSet::new();
    tracks
        .iter()
        .filter(|t| t.index >= 0 && seen.insert(t.index))
        .filter(|t| crate::plan::is_text_subtitle(t.codec.as_deref().unwrap_or("").trim()))
        .map(|t| TextStream {
            index: t.index,
            language: t.language.clone().filter(|l| !l.trim().is_empty()),
            title: t.title.clone().filter(|l| !l.trim().is_empty()),
            forced: t.forced || title_marks_forced(t.title.as_deref()),
            sdh: title_marks_sdh(t.title.as_deref()),
        })
        .collect()
}

/// Build the prepared track for `stream` from the WebVTT ffmpeg wrote. The
/// document is kept as written (ffmpeg's cue markup survives); the cues are
/// only counted. A track straight out of the container shares its clock, so
/// it is `Unchecked` until the sync stage has looked at it.
pub fn track_from_vtt(stream: &TextStream, document: String) -> PreparedTrack {
    PreparedTrack {
        key: stream.key(),
        source: TrackSource::Embedded {
            index: stream.index,
        },
        language: stream.language.clone(),
        title: stream.title.clone(),
        forced: stream.forced,
        sdh: stream.sdh,
        sync: SyncVerdict::Unchecked {
            reason: "not checked against the audio yet".into(),
        },
        cues: vtt::parse(&document).len(),
        vtt: document,
    }
}

/// The track recorded for a stream ffmpeg could not convert, so the file is
/// not extracted again on every play. Never offered.
pub fn failed_track(stream: &TextStream) -> PreparedTrack {
    PreparedTrack {
        sync: SyncVerdict::Rejected {
            reason: "extraction failed".into(),
        },
        cues: 0,
        ..track_from_vtt(stream, String::new())
    }
}

/// The tracks of a quick first-play pass worth caching. A stream that failed
/// is left out, so the next play tries it again: a failure there may be a full
/// disk or a killed process, and nothing else would ever retry it.
pub fn converted(tracks: Vec<PreparedTrack>) -> Vec<PreparedTrack> {
    tracks
        .into_iter()
        .filter(|t| !matches!(t.sync, SyncVerdict::Rejected { .. }))
        .collect()
}

/// Longest one restrained pass may run, not counting the time it was held.
const RESTRAINED_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30 * 60);

async fn run(
    ffmpeg_bin: &str,
    input: &str,
    outputs: &[(i64, PathBuf)],
    cwd: &Path,
    restraint: Option<&Background>,
) -> bool {
    let pairs: Vec<(i64, String)> = outputs
        .iter()
        .map(|(index, path)| (*index, path.to_string_lossy().into_owned()))
        .collect();
    let args = crate::args::subtitle_tracks_vtt_args(input, &pairs);
    // Niced: the pass yields the CPU to every transcode.
    let mut cmd = match launch::niced(Tool::Ffmpeg, ffmpeg_bin, &args) {
        Ok(cmd) => cmd,
        Err(e) => {
            tracing::warn!(error = %e, "subtitle extraction not started");
            return false;
        }
    };
    cmd.current_dir(cwd)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        // Dropping the future (a stopped session, a timeout) kills the pass.
        .kill_on_drop(true);
    let done = match restraint {
        Some(restraint) => restraint
            .output_within(&mut cmd, RESTRAINED_TIMEOUT)
            .await
            .ok_or_else(|| std::io::Error::other("timed out or could not start")),
        None => match crate::session::spawn_retrying_etxtbsy(&mut cmd).await {
            Ok(child) => child.wait_with_output().await,
            Err(e) => Err(e),
        },
    };
    match done {
        Ok(out) if out.status.success() => true,
        Ok(out) => {
            let stderr = String::from_utf8_lossy(&out.stderr);
            tracing::warn!(
                status = %out.status,
                "subtitle extraction exited non-zero: {}",
                stderr.lines().last().unwrap_or("").trim()
            );
            false
        }
        Err(e) => {
            tracing::warn!(error = %e, "subtitle extraction did not run");
            false
        }
    }
}

/// Write each `(stream index, output path)` as WebVTT, all in one pass.
/// Returns, per output, whether its file was written by a pass that exited
/// cleanly.
///
/// One stream ffmpeg cannot convert fails the whole invocation, so after a
/// failed pass each stream is tried alone: the others are still offered. That
/// costs a demux per stream, only for such a file. A `restraint` holds each
/// pass to its read rate.
pub async fn extract_outputs(
    ffmpeg_bin: &str,
    input: &str,
    outputs: &[(i64, PathBuf)],
    cwd: &Path,
    restraint: Option<&Background>,
) -> Vec<bool> {
    if outputs.is_empty() {
        return Vec::new();
    }
    let written = |path: &PathBuf| path.is_file();
    if run(ffmpeg_bin, input, outputs, cwd, restraint).await {
        return outputs.iter().map(|(_, path)| written(path)).collect();
    }
    if outputs.len() == 1 {
        return vec![false];
    }
    let mut done = Vec::with_capacity(outputs.len());
    for output in outputs {
        let _ = tokio::fs::remove_file(&output.1).await;
        let one = std::slice::from_ref(output);
        let ok = run(ffmpeg_bin, input, one, cwd, restraint).await;
        done.push(ok && written(&output.1));
    }
    done
}

/// Extract `streams` of `input` into `work_dir` (created, and removed again)
/// and return one track per stream, in the given order: the cues when the
/// stream converted, [`failed_track`] otherwise.
pub async fn extract(
    ffmpeg_bin: &str,
    input: &str,
    streams: &[TextStream],
    work_dir: &Path,
    restraint: Option<&Background>,
) -> std::io::Result<Vec<PreparedTrack>> {
    if streams.is_empty() {
        return Ok(Vec::new());
    }
    tokio::fs::create_dir_all(work_dir).await?;
    let outputs: Vec<(i64, PathBuf)> = streams
        .iter()
        .map(|s| (s.index, work_dir.join(format!("{}.vtt", s.key()))))
        .collect();
    let done = extract_outputs(ffmpeg_bin, input, &outputs, work_dir, restraint).await;
    let mut tracks = Vec::with_capacity(streams.len());
    for ((stream, (_, path)), ok) in streams.iter().zip(&outputs).zip(done) {
        let document = match ok {
            true => tokio::fs::read_to_string(path).await.ok(),
            false => None,
        };
        tracks.push(match document {
            Some(document) => track_from_vtt(stream, document),
            None => failed_track(stream),
        });
    }
    let _ = tokio::fs::remove_dir_all(work_dir).await;
    Ok(tracks)
}

#[cfg(test)]
pub(crate) mod testing {
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};

    /// An `ffmpeg` stand-in for the all-streams pass: every argument ending in
    /// `.vtt` or `.vtt.partial` is an output and gets one cue naming the stream
    /// mapped just before it. Each invocation appends a line to `<dir>/calls`.
    /// `fail_when_many` makes a pass asked for more than one output exit 1, and
    /// `fail_index` makes any pass that maps that stream exit 1.
    pub(crate) fn write_stub(dir: &Path, fail_when_many: bool, fail_index: Option<i64>) -> PathBuf {
        let path = dir.join("ffmpeg_subs_stub.sh");
        let calls = dir.join("calls");
        let fail_index = fail_index.map_or("none".to_string(), |i| format!("0:{i}"));
        let script = format!(
            "#!/bin/sh\n\
             echo \"$@\" >> '{calls}'\n\
             n=0\n\
             for a in \"$@\"; do case \"$a\" in *.vtt|*.vtt.partial) n=$((n+1));; esac; done\n\
             if [ {many} = 1 ] && [ $n -gt 1 ]; then echo 'boom' >&2; exit 1; fi\n\
             map=''\n\
             prev=''\n\
             for a in \"$@\"; do\n\
               if [ \"$prev\" = '-map' ]; then map=\"$a\"; fi\n\
               if [ \"$a\" = '{fail_index}' ] && [ \"$prev\" = '-map' ]; then echo 'bad stream' >&2; exit 1; fi\n\
               case \"$a\" in *.vtt|*.vtt.partial)\n\
                 printf 'WEBVTT\\n\\n00:00:01.000 --> 00:00:02.000\\nstream %s\\n' \"$map\" > \"$a\";;\n\
               esac\n\
               prev=\"$a\"\n\
             done\n\
             exit 0\n",
            calls = calls.display(),
            many = u8::from(fail_when_many),
        );
        let mut f = std::fs::File::create(&path).unwrap();
        f.write_all(script.as_bytes()).unwrap();
        drop(f);
        let mut perms = std::fs::metadata(&path).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&path, perms).unwrap();
        path
    }

    /// How many times the stub ran.
    pub(crate) fn calls(dir: &Path) -> usize {
        std::fs::read_to_string(dir.join("calls"))
            .map(|s| s.lines().count())
            .unwrap_or(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn probed(index: i64, codec: &str, title: Option<&str>) -> SubtitleTrack {
        SubtitleTrack {
            index,
            codec: Some(codec.into()),
            language: Some("eng".into()),
            title: title.map(str::to_string),
            forced: false,
        }
    }

    #[test]
    fn only_text_streams_are_selected_and_sdh_is_read_from_the_title() {
        let streams = text_streams(&[
            probed(2, "subrip", None),
            probed(3, "hdmv_pgs_subtitle", None),
            probed(4, "ass", Some("English [SDH]")),
            probed(5, "mov_text", Some("Schicht")),
            probed(2, "subrip", Some("a repeated index is one stream")),
        ]);

        let got: Vec<(i64, bool)> = streams.iter().map(|s| (s.index, s.sdh)).collect();
        assert_eq!(got, [(2, false), (4, true), (5, false)]);
        assert_eq!(streams[1].key(), "emb-4");
    }

    #[test]
    fn sdh_labels() {
        for yes in [
            "SDH",
            "English (CC)",
            "Hearing Impaired",
            "eng.hi",
            "Closed Captions",
        ] {
            assert!(title_marks_sdh(Some(yes)), "{yes}");
        }
        for no in ["Signs & Songs", "Chinese", "Hindi", "Full", "Access"] {
            assert!(!title_marks_sdh(Some(no)), "{no}");
        }
        assert!(!title_marks_sdh(None));
    }

    #[tokio::test]
    async fn all_streams_come_out_of_a_single_pass() {
        let tmp = tempfile::tempdir().unwrap();
        let stub = testing::write_stub(tmp.path(), false, None);
        let streams = text_streams(&[
            probed(2, "subrip", None),
            probed(3, "subrip", None),
            probed(5, "ass", None),
        ]);

        let tracks = extract(
            &stub.to_string_lossy(),
            "/lib/a.mkv",
            &streams,
            &tmp.path().join("work"),
            None,
        )
        .await
        .unwrap();

        assert_eq!(testing::calls(tmp.path()), 1, "the file is demuxed once");
        let keys: Vec<&str> = tracks.iter().map(|t| t.key.as_str()).collect();
        assert_eq!(keys, ["emb-2", "emb-3", "emb-5"]);
        for (track, index) in tracks.iter().zip([2, 3, 5]) {
            assert_eq!(track.cues, 1);
            assert!(
                track.vtt.contains(&format!("stream 0:{index}")),
                "{}",
                track.vtt
            );
            assert!(track.offered());
            assert!(matches!(track.sync, SyncVerdict::Unchecked { .. }));
        }
        assert!(!tmp.path().join("work").exists(), "the work dir is removed");
    }

    #[tokio::test]
    async fn one_bad_stream_does_not_cost_the_others() {
        let tmp = tempfile::tempdir().unwrap();
        let stub = testing::write_stub(tmp.path(), false, Some(3));
        let streams = text_streams(&[
            probed(2, "subrip", None),
            probed(3, "subrip", None),
            probed(4, "subrip", None),
        ]);

        let tracks = extract(
            &stub.to_string_lossy(),
            "/lib/a.mkv",
            &streams,
            &tmp.path().join("work"),
            None,
        )
        .await
        .unwrap();

        assert_eq!(
            testing::calls(tmp.path()),
            4,
            "one pass, then one per stream"
        );
        assert!(tracks[0].offered() && tracks[2].offered());
        assert!(!tracks[1].offered());
        assert!(matches!(tracks[1].sync, SyncVerdict::Rejected { .. }));
    }

    #[tokio::test]
    async fn a_missing_ffmpeg_fails_every_stream_without_panicking() {
        let tmp = tempfile::tempdir().unwrap();
        let streams = text_streams(&[probed(2, "subrip", None)]);

        let tracks = extract(
            &tmp.path().join("no-such-ffmpeg").to_string_lossy(),
            "/lib/a.mkv",
            &streams,
            &tmp.path().join("work"),
            None,
        )
        .await
        .unwrap();

        assert_eq!(tracks.len(), 1);
        assert!(!tracks[0].offered());
    }
}
