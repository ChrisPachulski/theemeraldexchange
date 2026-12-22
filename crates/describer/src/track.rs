//! The ffmpeg call that adds the description as a second audio track.

/// Arguments for ffmpeg: keep the picture and the original sound untouched,
/// and add a second stereo track where the film's sound dips under the
/// describer's voice. The new track is tagged for players that look for
/// description (`visual_impaired` disposition, a title, a language).
///
/// `film` is input 0, `description_wav` (one timeline, film length) input 1.
pub fn mux_args(film: &str, description_wav: &str, out: &str, language: &str) -> Vec<String> {
    // The voice keys a compressor on the film sound, so the film dips only
    // while a line is spoken and returns between lines. The limiter keeps the
    // voice plus a loud scene from clipping.
    let graph = "[1:a]aresample=48000,pan=stereo|c0=c0|c1=c0,volume=-6dB,asplit=2[voice][key];\
                 [0:a:0]aresample=48000,aformat=channel_layouts=stereo[bed];\
                 [bed][key]sidechaincompress=threshold=0.02:ratio=8:attack=80:release=600[ducked];\
                 [ducked][voice]amix=inputs=2:normalize=0:duration=first,alimiter=limit=0.9:level=0[ad]";
    [
        "-hide_banner",
        "-nostdin",
        "-y",
        "-i",
        film,
        "-i",
        description_wav,
        "-filter_complex",
        graph,
        "-map",
        "0:v:0",
        "-map",
        "0:a:0",
        "-map",
        "[ad]",
        "-c:v",
        "copy",
        "-c:a:0",
        "copy",
        "-c:a:1",
        "aac",
        "-b:a:1",
        "160k",
        "-disposition:a:0",
        "default",
        "-disposition:a:1",
        "visual_impaired",
        "-metadata:s:a:1",
        &format!("language={language}"),
        "-metadata:s:a:1",
        "title=Audio description",
        "-movflags",
        "+faststart",
        out,
    ]
    .iter()
    .map(|s| s.to_string())
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_original_and_tags_the_new_track() {
        let a = mux_args("in.mp4", "ad.wav", "out.mp4", "eng");
        let joined = a.join(" ");
        assert!(joined.contains("-map 0:v:0 -map 0:a:0 -map [ad]"));
        assert!(joined.contains("-c:v copy -c:a:0 copy"));
        assert!(joined.contains("-disposition:a:1 visual_impaired"));
        assert!(joined.contains("-metadata:s:a:1 language=eng"));
        assert_eq!(a.last().unwrap(), "out.mp4");
        // Paths are single arguments: nothing is passed through a shell.
        let odd = mux_args("my film; rm.mp4", "ad.wav", "o.mp4", "eng");
        assert!(odd.contains(&"my film; rm.mp4".to_string()));
    }
}
