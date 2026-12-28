//! The one way these services start ffmpeg and ffprobe.
//!
//! No shell is involved, so a value can never split into several arguments.
//! What is left is a value ffmpeg itself reads as something else: a name that
//! starts with `-` (an option), `concat:` / `subfile,,` / `http:` (a protocol),
//! or a file whose contents name other files. [`command`] parses the finished
//! argument list the way ffmpeg does and refuses to start it unless every
//! input is one of the shapes below, under a protocol whitelist (and, for a
//! file, the containers in [`crate::local_input`]):
//!
//! - an absolute path, or one [`file_operand`] made inert with `file:`;
//! - an `http(s)://` URL, through the egress proxy;
//! - `pipe:0`, a broadcast this process feeds, read as MPEG-TS and nothing else;
//! - `concat:` of absolute paths, built by [`concat_operand`];
//! - the fixed lavfi test pattern the encoder probes use;
//! - raw samples on stdin (`-f f32le -i pipe:0`), which can name nothing.
//!
//! `crates/fuzz-harness/tests/launch_sites.rs` fails when code starts a process
//! anywhere else, and drives hostile values through every launch site.

use std::ffi::OsString;
use std::io;
use std::path::Path;
use std::process::Command;

use crate::local_input::LOCAL_INPUT;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tool {
    Ffmpeg,
    Ffprobe,
}

/// `path` as an operand that can only name a file. An absolute path already
/// is one; anything else could read as an option or a protocol, so it gets
/// the explicit `file:` protocol.
pub fn file_operand(path: impl AsRef<Path>) -> OsString {
    let path = path.as_ref();
    if path.is_absolute() {
        return path.into();
    }
    let mut out = OsString::from("file:");
    out.push(path);
    out
}

/// [`file_operand`] for an argument list built from strings.
pub fn file_arg(path: &str) -> String {
    if path.starts_with('/') {
        path.into()
    } else {
        format!("file:{path}")
    }
}

/// Whether `url` is a plain `http(s)://host...` operand.
fn is_http_operand(url: &str) -> bool {
    let rest = url
        .strip_prefix("http://")
        .or_else(|| url.strip_prefix("https://"));
    rest.is_some_and(|r| !r.is_empty() && !r.starts_with('/'))
        && !url.chars().any(|c| c.is_whitespace() || c.is_control())
}

/// `concat:a|b` over local segment files. None when a path could not be told
/// apart from the list's own syntax.
pub fn concat_operand(files: &[String]) -> Option<String> {
    let inert = |f: &String| f.starts_with('/') && !f.contains('|');
    (!files.is_empty() && files.iter().all(inert)).then(|| format!("concat:{}", files.join("|")))
}

/// Options that take no value.
const FLAGS: &[&str] = &[
    "hide_banner",
    "nostdin",
    "nostats",
    "y",
    "an",
    "vn",
    "sn",
    "dn",
    "re",
    "xerror",
    "encoders",
    "version",
    "show_format",
    "show_streams",
    "show_chapters",
    "show_frames",
    "show_data",
    "copyts",
    "start_at_zero",
    "copyinkf",
    "n",
];

/// Options followed by one value, without their `:stream` suffix. None of
/// them makes ffmpeg read a file or run a script named by the value, except
/// `vf`, whose only caller-influenced part is escaped by the transcoder, and
/// `filter_complex`, built from numbers and fixed names by [`crate::room`],
/// and the encoder `-params` lists, which are constants in the transcoder.
const VALUED: &[&str] = &[
    "a53cc",
    "ac",
    "af",
    "analyzeduration",
    "ar",
    "avoid_negative_ts",
    "b",
    "bf",
    "bsf",
    "bufsize",
    "c",
    "compression_level",
    "copypriorss",
    "copytb",
    "crf",
    "dts_delta_threshold",
    "f",
    "fflags",
    "filter",
    "filter_complex",
    "filter_hw_device",
    "filter_threads",
    "flush_packets",
    "force_key_frames",
    "forced-idr",
    "forced_idr",
    "format_whitelist",
    "fps_mode",
    "fpsprobesize",
    "frames",
    "fs",
    "g",
    "global_quality",
    "hls_flags",
    "hls_fmp4_init_filename",
    "hls_init_time",
    "hls_list_size",
    "hls_playlist_type",
    "hls_segment_filename",
    "hls_segment_options",
    "hls_segment_type",
    "hls_time",
    "http_proxy",
    "hwaccel",
    "hwaccel_device",
    "hwaccel_output_format",
    "init_hw_device",
    "itsoffset",
    "loglevel",
    "low_power",
    "map",
    "max_muxing_queue_size",
    "maxrate",
    "movflags",
    "mpegts_flags",
    "muxdelay",
    "muxpreload",
    "of",
    "output_ts_offset",
    "pix_fmt",
    "preset",
    "print_format",
    "probesize",
    "profile",
    "protocol_whitelist",
    "q",
    "rc_mode",
    "read_intervals",
    "readrate",
    "rw_timeout",
    "sc_threshold",
    "select_streams",
    "show_entries",
    "skip_frame",
    "skip_loop_filter",
    "ss",
    "start_number",
    "stream_loop",
    "strict",
    "svtav1-params",
    "t",
    "tag",
    "threads",
    "tune",
    "user_agent",
    "v",
    "vaapi_device",
    "vf",
    "x265-params",
];

fn check_input(
    value: &str,
    format: Option<&str>,
    whitelist: Option<&str>,
    containers: Option<&str>,
    proxied: bool,
) -> Result<(), String> {
    if format == Some("lavfi") {
        return if value.starts_with("color=c=black:") {
            Ok(())
        } else {
            Err("a lavfi input other than the test pattern".into())
        };
    }
    if (value, format) == ("pipe:0", Some("f32le")) {
        return Ok(());
    }
    let Some(list) = whitelist else {
        return Err("an input without -protocol_whitelist".into());
    };
    let allows = |p: &str| list.split(',').any(|l| l == p);
    if value == "pipe:0" {
        // The whitelist holds for whatever the demuxer opens next: no network.
        return (format == Some("mpegts") && list.split(',').all(|p| p == "file" || p == "pipe"))
            .then_some(())
            .ok_or_else(|| "a piped input that is not plain MPEG-TS".into());
    }
    if value.starts_with('/') || value.starts_with("file:") {
        // A private OCR snapshot can be read as NUT with only the file protocol.
        if (format, containers, list) == (Some("nut"), Some("nut"), "file") {
            return Ok(());
        }
        if containers != Some(LOCAL_INPUT[3]) {
            return Err("a file input without local_input::LOCAL_INPUT".into());
        }
        return allows("file")
            .then_some(())
            .ok_or_else(|| "a file input under a network whitelist".into());
    }
    if let Some(files) = value.strip_prefix("concat:") {
        return (allows("concat") && files.split('|').all(|f| f.starts_with('/')))
            .then_some(())
            .ok_or_else(|| "a concat input of something other than absolute paths".into());
    }
    if is_http_operand(value) {
        return (allows("http") && proxied)
            .then_some(())
            .ok_or_else(|| "a network input without the egress proxy".into());
    }
    Err("an input that is neither a file nor an http(s) URL".into())
}

fn check_output(value: &str) -> Result<(), String> {
    const FIXED: &[&str] = &[
        "-",
        "pipe:1",
        "pipe:3",
        "[select=v:f=rawvideo]pipe:1|[f=framecrc]pipe:2",
    ];
    let scheme = value
        .split('/')
        .next()
        .unwrap_or("")
        .contains([':', '|', ',']);
    if FIXED.contains(&value)
        || value.starts_with('/')
        || (!value.is_empty() && !value.starts_with(['-', '[']) && !scheme)
    {
        return Ok(());
    }
    Err("an output that is not a plain path".into())
}

/// Read `args` as the tool will and reject any operand that could mean more
/// than the file or URL it stands for. The error never quotes a value: an
/// upstream URL carries the provider's credentials.
pub fn check<S: AsRef<std::ffi::OsStr>>(tool: Tool, args: &[S]) -> Result<(), String> {
    let args: Vec<_> = args.iter().map(|a| a.as_ref().to_string_lossy()).collect();
    let (mut format, mut whitelist, mut containers, mut proxied) = (None, None, None, false);
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        let name = arg.strip_prefix('-').filter(|n| !n.is_empty());
        let Some(name) = name else {
            if tool == Tool::Ffprobe {
                return Err("a bare ffprobe operand; pass the input with -i".into());
            }
            check_output(arg)?;
            continue;
        };
        let stem = name.split(':').next().unwrap_or(name);
        if FLAGS.contains(&stem) {
            continue;
        }
        let known = stem == "i" || VALUED.contains(&stem);
        if !known {
            // An option added without listing it here: a test failure, not a
            // reason to stop playback on a deployed server.
            if cfg!(debug_assertions) {
                return Err(format!(
                    "unlisted option -{stem} (add it to media_core::launch)"
                ));
            }
            tracing::error!(
                option = stem,
                "unlisted ffmpeg option; argument check skipped"
            );
            return Ok(());
        }
        let Some(value) = it.next() else {
            return Err(format!("-{stem} without a value"));
        };
        match stem {
            "i" => {
                check_input(value, format, whitelist, containers, proxied)?;
                (format, whitelist, containers, proxied) = (None, None, None, false);
            }
            "f" => format = Some(value.as_ref()),
            "format_whitelist" => containers = Some(value.as_ref()),
            "protocol_whitelist" => whitelist = Some(value.as_ref()),
            "http_proxy" => proxied = true,
            _ => {}
        }
    }
    Ok(())
}

fn refuse(e: String) -> io::Error {
    tracing::error!(reason = %e, "refused to start ffmpeg");
    io::Error::new(io::ErrorKind::InvalidInput, format!("refused: {e}"))
}

/// `bin args...`, checked. A blocking `std` command.
pub fn std_command<S: AsRef<std::ffi::OsStr>>(
    tool: Tool,
    bin: impl AsRef<std::ffi::OsStr>,
    args: &[S],
) -> io::Result<Command> {
    check(tool, args).map_err(refuse)?;
    let mut cmd = Command::new(bin);
    cmd.args(args);
    Ok(cmd)
}

/// `bin args...`, checked.
pub fn command<S: AsRef<std::ffi::OsStr>>(
    tool: Tool,
    bin: impl AsRef<std::ffi::OsStr>,
    args: &[S],
) -> io::Result<tokio::process::Command> {
    Ok(std_command(tool, bin, args)?.into())
}

/// `nice -n 19 bin args...`, checked: the child yields the CPU to transcodes.
pub fn niced<S: AsRef<std::ffi::OsStr>>(
    tool: Tool,
    bin: &str,
    args: &[S],
) -> io::Result<tokio::process::Command> {
    check(tool, args).map_err(refuse)?;
    let mut cmd = tokio::process::Command::new("nice");
    cmd.args(["-n", "19", bin]).args(args);
    Ok(cmd)
}

/// One launch site's finished arguments, for the hostile-value harness in
/// `crates/fuzz-harness/tests/launch_sites.rs`.
#[doc(hidden)]
pub struct Site {
    pub name: &'static str,
    /// None for a program that is not ffmpeg (whisper, yt-dlp).
    pub tool: Option<Tool>,
    pub args: Vec<String>,
}

#[doc(hidden)]
impl Site {
    pub fn new<S: AsRef<std::ffi::OsStr>>(
        name: &'static str,
        tool: Option<Tool>,
        args: &[S],
    ) -> Site {
        let args = args
            .iter()
            .map(|a| a.as_ref().to_string_lossy().into_owned())
            .collect();
        Site { name, tool, args }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const P: &str = LOCAL_INPUT[0];
    const F: &str = LOCAL_INPUT[2];
    const C: &str = LOCAL_INPUT[3];

    fn ffmpeg(args: &[&str]) -> Result<(), String> {
        check(Tool::Ffmpeg, args)
    }

    #[test]
    fn nut_snapshot_demux_is_confined_to_local_files() {
        let mut args = [
            "-protocol_whitelist",
            "file",
            "-format_whitelist",
            "nut",
            "-f",
            "nut",
            "-i",
            "/scratch/preview.nut",
        ];
        assert!(ffmpeg(&args).is_ok());
        args[1] = "file,http";
        assert!(ffmpeg(&args).is_err());
        args[1] = "file";
        args[7] = "http://example.invalid/preview.nut";
        assert!(ffmpeg(&args).is_err());
    }

    #[test]
    fn plain_inputs_pass() {
        ffmpeg(&[
            "-nostdin",
            P,
            "file",
            F,
            C,
            "-i",
            "/lib/a -i b: |.mkv",
            "-c:v",
            "copy",
            "/s/i.m3u8",
        ])
        .unwrap();
        ffmpeg(&[
            "-protocol_whitelist",
            "file,concat",
            "-i",
            "concat:/a.ts|/b.ts",
            "-f",
            "s16le",
            "pipe:1",
        ])
        .unwrap();
        ffmpeg(&[
            "-protocol_whitelist",
            "http,tcp",
            "-http_proxy",
            "http://127.0.0.1:1",
            "-i",
            "http://h/1.ts",
            "-",
        ])
        .unwrap();
        ffmpeg(&[
            "-f",
            "lavfi",
            "-i",
            "color=c=black:s=64x64:d=0.1",
            "-f",
            "null",
            "-",
        ])
        .unwrap();
        check(
            Tool::Ffprobe,
            &["-v", "error", P, "file", F, C, "-i", "file:-x.mkv"],
        )
        .unwrap();
    }

    #[test]
    fn inputs_that_mean_more_than_a_file_are_refused() {
        for input in [
            "-y",
            "relative.mkv",
            "concat:/a|http://h/",
            "subfile,,start,0,end,9,,:/etc/passwd",
            "pipe:0",
            "data:,x",
            "http://h/a b",
            "HTTP://h/",
            "http:///x",
            "",
            "@list",
            "concat:relative.ts",
            "crypto:/x",
            "lavfi",
        ] {
            assert!(
                ffmpeg(&[P, "file,concat,http", F, C, "-i", input, "/o"]).is_err(),
                "{input}"
            );
        }
        assert!(ffmpeg(&["-i", "/a.mkv", "/o"]).is_err(), "no whitelist");
        assert!(
            ffmpeg(&[P, "file", "-i", "/a.mkv", "/o"]).is_err(),
            "any container"
        );
        // The whitelist belongs to one input, as in ffmpeg.
        assert!(ffmpeg(&[P, "file", F, C, "-i", "/a", "-i", "/b", "/o"]).is_err());
        assert!(
            ffmpeg(&["-protocol_whitelist", "http", "-i", "http://h/1.ts", "/o"]).is_err(),
            "no proxy"
        );
        assert!(ffmpeg(&["-f", "lavfi", "-i", "movie=/etc/passwd", "-"]).is_err());
    }

    #[test]
    fn a_pipe_is_read_as_mpegts_without_a_network_or_not_at_all() {
        let pipe = |list: &str, f: &[&str]| {
            let mut a = vec![P, list];
            a.extend_from_slice(f);
            a.extend(["-i", "pipe:0", "/o"]);
            ffmpeg(&a)
        };
        pipe("file,pipe", &["-f", "mpegts"]).unwrap();
        assert!(pipe("file,pipe", &[]).is_err(), "any container");
        assert!(pipe("file,pipe", &["-f", "hls"]).is_err());
        assert!(pipe("pipe,http,tcp", &["-f", "mpegts"]).is_err());
    }

    #[test]
    fn stray_operands_and_options_are_refused() {
        for out in [
            "-filter_script",
            "http://h/x",
            "tee:x",
            "[f=x]/y",
            "",
            "a:b",
        ] {
            assert!(
                ffmpeg(&[P, "file", F, C, "-i", "/a", out]).is_err(),
                "{out}"
            );
        }
        assert!(ffmpeg(&["-map"]).is_err());
        assert!(check(Tool::Ffprobe, &["-v", "error", "/a.mkv"]).is_err());
    }

    #[test]
    fn operand_builders_never_produce_an_option_or_protocol() {
        assert_eq!(file_operand("/a/-i"), "/a/-i");
        assert_eq!(file_operand("-i"), "file:-i");
        assert_eq!(file_arg("http://h/"), "file:http://h/");
        assert_eq!(
            concat_operand(&["/a".into(), "/b".into()]).as_deref(),
            Some("concat:/a|/b")
        );
        assert_eq!(concat_operand(&["/a|http://h".into()]), None);
        assert_eq!(concat_operand(&["-a".into()]), None);
        assert_eq!(concat_operand(&[]), None);
    }
}
