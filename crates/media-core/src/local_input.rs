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
                .args(["testsrc=s=320x240:d=2", "-c:v", "mpeg4"])
                .arg(&out)
                .status()
                .unwrap();
            assert!(made.success() && opens(&out), "{ext}");
        }
        let text = dir.path().join("b.mkv");
        std::fs::write(&text, "ffconcat version 1.0\nfile a.mkv\n").unwrap();
        assert!(!opens(&text));
    }

    /// Every launch that reads a file from disk states [`LOCAL_INPUT`].
    #[test]
    fn every_local_input_states_its_options() {
        for (name, text, inputs) in [
            ("probe", include_str!("probe.rs"), 1),
            ("dup_gate", include_str!("dup_gate.rs"), 1),
            ("marker_pass", include_str!("marker_pass.rs"), 1),
            (
                "ad_detect",
                include_str!("../../iptv/src/ad_detect/signal.rs"),
                1,
            ),
            ("args", include_str!("../../transcoder/src/args.rs"), 4),
            ("room", include_str!("routes/room.rs"), 2),
            (
                "subs/ocr",
                include_str!("../../transcoder/src/subs/ocr.rs"),
                1,
            ),
            (
                "subs/sync",
                include_str!("../../transcoder/src/subs/sync.rs"),
                1,
            ),
            (
                "subs/generate",
                include_str!("../../transcoder/src/subs/generate.rs"),
                2,
            ),
            (
                "trickplay",
                include_str!("../../transcoder/src/trickplay.rs"),
                3,
            ),
            ("dovi", include_str!("../../transcoder/src/dovi.rs"), 1),
            ("routes", include_str!("../../transcoder/src/routes.rs"), 4),
            (
                "session",
                include_str!("../../transcoder/src/session.rs"),
                2,
            ),
            (
                "keyframes",
                include_str!("../../transcoder/src/keyframes.rs"),
                2,
            ),
            ("langid", include_str!("../../transcoder/src/langid.rs"), 2),
            // One loop over both inputs.
            ("trailer", include_str!("../../gateway/src/trailer.rs"), 1),
            (
                "picture",
                include_str!("../../iptv/src/remux/picture.rs"),
                1,
            ),
        ] {
            let code = text.split("#[cfg(test)]\nmod tests").next().unwrap();
            assert_eq!(
                code.matches("local_input::LOCAL_INPUT").count(),
                inputs,
                "{name}"
            );
        }
    }
}
