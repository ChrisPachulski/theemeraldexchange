//! Finding ffmpeg and ffprobe: beside this program first (a release bundle
//! ships them there), then on PATH.

use std::net::{IpAddr, UdpSocket};
use std::path::{Path, PathBuf};

/// Where a release bundle may put the two programs, relative to `emerald`.
const BESIDE: [&str; 3] = ["", "bin", "ffmpeg"];

pub struct Tools {
    pub ffmpeg: PathBuf,
    /// Set when they were found beside the program (or in
    /// EMERALD_FFMPEG_DIR): the directory to put first on PATH, so every
    /// service's bare `ffmpeg`/`ffprobe` resolves to the bundled pair.
    pub prepend_path: Option<PathBuf>,
    /// The `ffprobe -version` token, e.g. "7.1".
    pub version: Option<String>,
}

impl Tools {
    pub fn describe(&self) -> String {
        let version = self.version.as_deref().unwrap_or("unknown version");
        let old = match major(version) {
            Some(m) if m < 6 => " (older than 6.0: trailers are off, playback is unaffected)",
            _ => "",
        };
        format!("{} ({version}){old}", self.ffmpeg.display())
    }
}

fn exe_name(tool: &str) -> String {
    format!("{tool}{}", std::env::consts::EXE_SUFFIX)
}

fn pair_in(dir: &Path) -> Option<(PathBuf, PathBuf)> {
    let (ffmpeg, ffprobe) = (dir.join(exe_name("ffmpeg")), dir.join(exe_name("ffprobe")));
    (ffmpeg.is_file() && ffprobe.is_file()).then_some((ffmpeg, ffprobe))
}

fn major(version: &str) -> Option<u32> {
    let digits: String = version.chars().take_while(char::is_ascii_digit).collect();
    // A git snapshot ("N-12345-g...") has no leading number: treat as current.
    digits.parse().ok()
}

fn version_of(ffprobe: &Path) -> Option<String> {
    let out = std::process::Command::new(ffprobe)
        .arg("-version")
        .stdin(std::process::Stdio::null())
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    let rest = text.lines().next()?.split("version ").nth(1)?;
    Some(rest.split_whitespace().next()?.to_string())
}

const MISSING: &str = "\
ffmpeg and ffprobe were not found.
  Emerald uses them to read your files and to convert what a device cannot
  play directly. Install ffmpeg, then start emerald again:
      Debian / Ubuntu   sudo apt install ffmpeg
      Fedora            sudo dnf install ffmpeg-free
      macOS             brew install ffmpeg
      Windows           winget install Gyan.FFmpeg
  or put the ffmpeg and ffprobe programs in the same folder as emerald.";

pub fn discover() -> Result<Tools, String> {
    let mut beside: Vec<PathBuf> = Vec::new();
    if let Some(dir) = std::env::var_os("EMERALD_FFMPEG_DIR").filter(|v| !v.is_empty()) {
        beside.push(PathBuf::from(dir));
    }
    if let Some(exe_dir) = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf))
    {
        beside.extend(BESIDE.iter().map(|sub| exe_dir.join(sub)));
    }
    for dir in beside {
        if let Some((ffmpeg, ffprobe)) = pair_in(&dir) {
            let version = version_of(&ffprobe);
            return Ok(Tools {
                ffmpeg,
                prepend_path: Some(dir),
                version,
            });
        }
    }
    for dir in std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        if let Some((ffmpeg, ffprobe)) = pair_in(&dir) {
            let version = version_of(&ffprobe);
            return Ok(Tools {
                ffmpeg,
                prepend_path: None,
                version,
            });
        }
    }
    Err(MISSING.into())
}

/// This machine's address on the home network, for the "open on another
/// device" line. Connecting a UDP socket sends nothing; it only makes the OS
/// pick the outbound interface (192.0.2.1 is a documentation address).
pub fn lan_address() -> Option<IpAddr> {
    let socket = UdpSocket::bind("0.0.0.0:0").ok()?;
    socket.connect("192.0.2.1:9").ok()?;
    let ip = socket.local_addr().ok()?.ip();
    (!ip.is_loopback() && !ip.is_unspecified()).then_some(ip)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn major_reads_release_versions_and_skips_snapshots() {
        assert_eq!(major("6.1.1-3ubuntu5"), Some(6));
        assert_eq!(major("5.1.6"), Some(5));
        assert_eq!(major("N-118000-gdeadbeef"), None);
    }

    #[test]
    fn a_pair_needs_both_programs() {
        let dir = std::env::temp_dir().join(format!("eex-tools-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(exe_name("ffmpeg")), b"").unwrap();
        assert!(pair_in(&dir).is_none());
        std::fs::write(dir.join(exe_name("ffprobe")), b"").unwrap();
        assert!(pair_in(&dir).is_some());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
