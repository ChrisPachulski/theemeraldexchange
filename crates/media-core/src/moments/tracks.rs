//! Which of a file's subtitles to index: the embedded tracks the scanner
//! recorded and the files beside it, in order of preference.
//!
//! Full dialogue before a hearing-impaired track before a forced one; English
//! before the language the file speaks before an unlabelled one before the
//! rest. At equal rank a separate file goes first: reading it costs nothing,
//! while an embedded track means reading the whole film off the disk.

use std::path::{Path, PathBuf};

use crate::lang_gate::whisper_code;
use crate::models::SubtitleTrack;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    /// Beside the video, or in a `Subs` folder there.
    File(PathBuf),
    /// Downloaded or transcribed earlier (`config.subtitles_dir`).
    Saved(PathBuf),
    /// Absolute stream index in the video file.
    Embedded(i64),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Track {
    pub source: Source,
    pub language: Option<&'static str>,
    pub impaired: bool,
    pub forced: bool,
}

/// Subtitle codecs that are text. The bitmap ones (PGS, VobSub, DVB) are not.
fn is_text(codec: &str) -> bool {
    matches!(
        codec,
        "subrip" | "srt" | "ass" | "ssa" | "mov_text" | "webvtt" | "text"
    )
}

pub fn is_subtitle_file(name: &str) -> bool {
    name.rsplit_once('.').is_some_and(|(_, ext)| {
        ["srt", "vtt", "ass", "ssa"].contains(&ext.to_ascii_lowercase().as_str())
    })
}

/// What a track's title or a file's name says about it.
#[derive(Default)]
struct Label {
    language: Option<&'static str>,
    impaired: bool,
    forced: bool,
    commentary: bool,
}

fn read_label(text: &str) -> Label {
    let mut l = Label::default();
    for word in text
        .to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
    {
        match word {
            "forced" | "foreign" | "signs" | "songs" => l.forced = true,
            "sdh" | "cc" | "hearing" | "impaired" => l.impaired = true,
            // Hindi, unless a language came first: "en.hi.srt".
            "hi" if l.language.is_some() => l.impaired = true,
            "commentary" => l.commentary = true,
            _ => l.language = l.language.or_else(|| language(word)),
        }
    }
    l
}

fn language(tag: &str) -> Option<&'static str> {
    match tag {
        "english" => Some("en"),
        "spanish" | "espanol" => Some("es"),
        "french" | "francais" => Some("fr"),
        "german" | "deutsch" => Some("de"),
        "italian" | "italiano" => Some("it"),
        "portuguese" => Some("pt"),
        "japanese" => Some("ja"),
        "dutch" => Some("nl"),
        _ => whisper_code(tag.split('-').next().unwrap_or(tag)),
    }
}

/// The file's text subtitles worth trying, best first. `spoken` is its audio
/// language; `beside` and `saved` are subtitle files, `beside` ones with what
/// follows the video's name.
pub fn ranked(
    embedded: &[SubtitleTrack],
    beside: &[(PathBuf, String)],
    saved: &[PathBuf],
    spoken: Option<&'static str>,
) -> Vec<Track> {
    let mut tracks: Vec<Track> = Vec::new();
    let mut add = |source: Source, l: Label| {
        if !l.commentary {
            tracks.push(Track {
                source,
                language: l.language,
                impaired: l.impaired,
                forced: l.forced,
            });
        }
    };
    for (path, tail) in beside {
        let name = tail.rsplit_once('.').map_or(tail.as_str(), |(n, _)| n);
        add(Source::File(path.clone()), read_label(name));
    }
    for path in saved {
        // {kind}_{id}_{lang}_{source}.vtt
        let name = path.file_stem().unwrap_or_default().to_string_lossy();
        let lang = name.split('_').nth(2).and_then(language);
        add(
            Source::Saved(path.clone()),
            Label {
                language: lang,
                ..Label::default()
            },
        );
    }
    for t in embedded {
        if !t.codec.as_deref().is_some_and(is_text) {
            continue;
        }
        let mut l = read_label(t.title.as_deref().unwrap_or_default());
        l.forced |= t.forced;
        // The tag, over a language the title mentions.
        l.language = t
            .language
            .as_deref()
            .filter(|tag| *tag != "und")
            .and_then(language)
            .or(l.language);
        add(Source::Embedded(t.index), l);
    }
    // Stable: within a rank, files as named and streams as muxed.
    tracks.sort_by_key(|t| {
        let language = match t.language {
            Some("en") => 0,
            l if l.is_some() && l == spoken => 1,
            None => 2,
            Some(_) => 3,
        };
        (t.forced, language, t.impaired)
    });
    tracks
}

/// The subtitle files belonging to `video` among `names`, the files of its
/// folder, and `subs`, those of a `Subs` folder there: named after the video,
/// or, in `Subs`, anything when the video is alone in its folder. Each with
/// the part of its name after the video's.
pub fn beside(
    video: &Path,
    names: &[String],
    subs: &[PathBuf],
    alone: bool,
) -> Vec<(PathBuf, String)> {
    let dir = video.parent().unwrap_or(Path::new(""));
    let stem = video.file_stem().unwrap_or_default().to_string_lossy();
    let tail = |name: &str| {
        name.strip_prefix(&*stem)
            .filter(|t| t.starts_with('.'))
            .map(String::from)
    };
    let mut out: Vec<(PathBuf, String)> = names
        .iter()
        .filter(|n| is_subtitle_file(n))
        .filter_map(|n| Some((dir.join(n), tail(n)?)))
        .collect();
    for path in subs {
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        // Subs/<video>/2_English.srt, as season packs have it.
        let own_folder = path.parent().and_then(Path::file_name) == Some(stem.as_ref().as_ref());
        if let Some(t) = tail(&name).or_else(|| (alone || own_folder).then(|| name.into_owned())) {
            out.push((path.clone(), t));
        }
    }
    out.sort();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn track(index: i64, codec: &str, language: &str, title: &str, forced: bool) -> SubtitleTrack {
        SubtitleTrack {
            index,
            codec: Some(codec.into()),
            language: (!language.is_empty()).then(|| language.into()),
            title: (!title.is_empty()).then(|| title.into()),
            forced,
        }
    }

    fn streams(tracks: &[Track]) -> Vec<i64> {
        tracks
            .iter()
            .map(|t| match t.source {
                Source::Embedded(i) => i,
                _ => -1,
            })
            .collect()
    }

    #[test]
    fn full_english_dialogue_comes_first_and_bitmaps_never() {
        let tracks = [
            track(2, "subrip", "eng", "Forced", true),
            track(3, "subrip", "eng", "English SDH", false),
            track(4, "hdmv_pgs_subtitle", "eng", "", false),
            track(5, "subrip", "fre", "", false),
            track(6, "ass", "jpn", "", false),
            track(7, "subrip", "", "", false),
            track(8, "subrip", "eng", "", false),
            track(9, "subrip", "eng", "Director's Commentary", false),
            track(10, "ass", "eng", "Signs & Songs", false),
        ];
        assert_eq!(
            streams(&ranked(&tracks, &[], &[], Some("ja"))),
            [8, 3, 6, 7, 5, 2, 10]
        );
        assert!(ranked(&tracks[2..3], &[], &[], None).is_empty());
    }

    #[test]
    fn files_beside_the_video_are_told_apart_by_their_names() {
        let names: Vec<String> = [
            "Film (2001).mkv",
            "Film (2001).en.srt",
            "Film (2001).en.hi.srt",
            "Film (2001).pt-BR.srt",
            "Film (2001).eng.forced.srt",
            "Film (2001) 2.srt",
            "poster.jpg",
        ]
        .map(String::from)
        .into();
        let video = Path::new("/m/Film (2001)/Film (2001).mkv");
        let found = beside(video, &names, &[], true);
        assert_eq!(found.len(), 4);
        let order: Vec<String> = ranked(
            &[track(3, "subrip", "eng", "", false)],
            &found,
            &[],
            Some("en"),
        )
        .into_iter()
        .map(|t| match t.source {
            Source::File(p) => p.to_string_lossy()["/m/Film (2001)/Film (2001).".len()..].into(),
            Source::Embedded(i) => format!("#{i}"),
            Source::Saved(_) => unreachable!(),
        })
        .collect();
        assert_eq!(
            order,
            ["en.srt", "#3", "en.hi.srt", "pt-BR.srt", "eng.forced.srt"]
        );
    }

    #[test]
    fn a_subs_folder_belongs_to_a_lone_film_or_to_the_named_episode() {
        let subs = [
            PathBuf::from("/s/Subs/Show.S01E01/2_English.srt"),
            PathBuf::from("/s/Subs/3_English.srt"),
        ];
        let at = |video: &str, alone| {
            beside(Path::new(video), &[], &subs, alone)
                .into_iter()
                .map(|(_, t)| t)
                .collect::<Vec<_>>()
        };
        assert_eq!(at("/s/Show.S01E01.mkv", false), ["2_English.srt"]);
        assert!(at("/s/Show.S01E02.mkv", false).is_empty());
        assert_eq!(at("/s/Film.mkv", true).len(), 2);
    }

    #[test]
    fn saved_files_carry_their_language() {
        let saved = [PathBuf::from("/d/movie_7_en_opensubtitles.vtt")];
        assert_eq!(ranked(&[], &[], &saved, None)[0].language, Some("en"));
    }
}
