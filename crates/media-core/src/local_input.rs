//! How ffmpeg and ffprobe are told to open a file from disk.

/// Input options that go before a local file: it is read as a file, in one of
/// the media containers a library or a session directory holds. Anything else,
/// a text manifest say, is not media.
pub const LOCAL_INPUT: [&str; 4] = [
    "-protocol_whitelist",
    "file",
    "-format_whitelist",
    concat!(
        "matroska,webm,mov,mp4,avi,mpegts,mpeg,mpegvideo,h264,hevc,flv,asf,",
        "mp3,flac,ogg,wav,w64,aac,aiff,ac3,eac3,dts,wv,ape,caf,au,dsf,tta,mpc,mpc8,amr,truehd"
    ),
];

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn opens(path: &std::path::Path) -> bool {
        Command::new("ffprobe")
            .args(["-v", "error"])
            .args(LOCAL_INPUT)
            .arg(path)
            .status()
            .unwrap()
            .success()
    }

    /// Needs ffmpeg on PATH, as the transcoder's own media tests do.
    #[test]
    fn media_opens_and_a_text_manifest_does_not() {
        if Command::new("ffprobe").arg("-version").output().is_err() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        for ext in ["mkv", "mp4", "mov", "avi", "ts"] {
            let out = dir.path().join(format!("a.{ext}"));
            let made = Command::new("ffmpeg")
                .args(["-nostdin", "-v", "error", "-f", "lavfi", "-i"])
                .args(["color=c=black:s=64x64:d=0.2", "-c:v", "mpeg4"])
                .arg(&out)
                .status()
                .unwrap();
            assert!(made.success() && opens(&out), "{ext}");
        }
        let text = dir.path().join("b.mkv");
        std::fs::write(&text, "ffconcat version 1.0\nfile a.mkv\n").unwrap();
        assert!(!opens(&text));
    }
}
