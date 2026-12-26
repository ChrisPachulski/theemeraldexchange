//! The zero-config wiring: the data folder, the saved media folder and the
//! environment each service reads its configuration from.
//!
//! Every variable is set only when the user has not exported it, so anything
//! the container deployment understands still overrides the default here.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use crate::tools::Tools;

/// The per-user data folder of this OS:
///   Linux    $XDG_DATA_HOME/emerald, else ~/.local/share/emerald
///   macOS    ~/Library/Application Support/Emerald
///   Windows  %LOCALAPPDATA%\Emerald
fn default_data_dir() -> Option<PathBuf> {
    let var = |k: &str| {
        std::env::var_os(k)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    };
    if cfg!(windows) {
        return var("LOCALAPPDATA")
            .or_else(|| var("APPDATA"))
            .map(|p| p.join("Emerald"));
    }
    if cfg!(target_os = "macos") {
        return var("HOME").map(|h| h.join("Library/Application Support/Emerald"));
    }
    var("XDG_DATA_HOME")
        .filter(|p| p.is_absolute())
        .or_else(|| var("HOME").map(|h| h.join(".local/share")))
        .map(|p| p.join("emerald"))
}

/// Resolve and create the data folder (`--data`, EMERALD_DATA_DIR, else the
/// OS default). A folder this call creates is private to the user on unix.
pub fn data_dir(from_args: Option<&Path>) -> Result<PathBuf, String> {
    let chosen = from_args
        .map(Path::to_path_buf)
        .or_else(|| {
            std::env::var_os("EMERALD_DATA_DIR")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        })
        .or_else(default_data_dir)
        .ok_or("cannot work out where to keep data (no home folder); pass --data <folder>")?;
    let dir = std::path::absolute(expand_home(&chosen))
        .map_err(|e| format!("data folder {}: {e}", chosen.display()))?;
    let existed = dir.is_dir();
    std::fs::create_dir_all(&dir)
        .map_err(|e| format!("cannot create the data folder {}: {e}", dir.display()))?;
    #[cfg(unix)]
    if !existed {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
    }
    #[cfg(not(unix))]
    let _ = existed;
    Ok(dir)
}

/// `~/x` → `<home>/x` (a shell does this, a prompt or a config file does not).
pub fn expand_home(path: &Path) -> PathBuf {
    let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" });
    match (path.strip_prefix("~"), home) {
        (Ok(rest), Some(home)) if !home.is_empty() => PathBuf::from(home).join(rest),
        _ => path.to_path_buf(),
    }
}

/// `<data>/emerald.conf`: one `media=<folder>` line per folder.
pub fn read_saved_media(file: &Path) -> Vec<PathBuf> {
    std::fs::read_to_string(file)
        .unwrap_or_default()
        .lines()
        .filter_map(|l| l.trim().strip_prefix("media="))
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .collect()
}

pub fn save_media(file: &Path, folders: &[PathBuf]) -> std::io::Result<()> {
    let mut text = String::from(
        "# The Emerald Exchange: the media folders, saved by the last start that named them.\n",
    );
    for folder in folders {
        text.push_str(&format!("media={}\n", folder.display()));
    }
    std::fs::write(file, text)
}

pub struct Wiring<'a> {
    pub data: &'a Path,
    pub media: &'a [PathBuf],
    pub web: &'a Path,
    pub port: u16,
    pub media_core_url: String,
    pub transcoder_url: String,
    pub iptv_url: String,
    pub recommender_url: String,
    pub tools: &'a Tools,
    pub verbose: bool,
}

/// Set a variable the user did not export (blank counts as not exported).
fn default(key: &str, value: impl Into<OsString>) {
    if std::env::var_os(key).is_none_or(|v| v.is_empty()) {
        // SAFETY: `apply` runs before the runtime, with no other thread alive.
        unsafe { std::env::set_var(key, value.into()) };
    }
}

/// Always set: these describe this process's own sockets and folders.
fn force(key: &str, value: impl Into<OsString>) {
    // SAFETY: as `default`.
    unsafe { std::env::set_var(key, value.into()) };
}

/// Write the environment the five services read. Must run before any other
/// thread exists.
pub fn apply(w: &Wiring) -> Result<(), String> {
    let data = |name: &str| w.data.join(name).into_os_string();
    let media_list = std::env::join_paths(w.media).map_err(|e| {
        format!(
            "a media folder name contains the path-list separator of this OS ({e}); \
             rename the folder or link it under a simpler name"
        )
    })?;

    // Bundled ffmpeg first on PATH: every bare `ffmpeg`/`ffprobe` spawn in
    // any service then resolves to the pair shipped beside this program.
    if let Some(dir) = &w.tools.prepend_path {
        let mut path = vec![dir.clone()];
        path.extend(std::env::split_paths(
            &std::env::var_os("PATH").unwrap_or_default(),
        ));
        if let Ok(joined) = std::env::join_paths(path) {
            force("PATH", joined);
        }
    }

    // The secrets the services refuse to boot without: generated on the
    // first start, read back afterwards; exported values win.
    emerald_contracts::firstrun::apply_env(w.data, &emerald_contracts::firstrun::SECRET_NAMES)
        .map_err(|e| {
            format!(
                "cannot read or create {}: {e}",
                w.data
                    .join(emerald_contracts::firstrun::SECRETS_FILE)
                    .display()
            )
        })?;

    // The production posture: strong-secret checks and enforced internal
    // principals between the services, as in the container deployment.
    default("NODE_ENV", "production");
    default("MEDIA_INTERNAL_PRINCIPAL_MODE", "enforce");
    default("RECOMMENDER_INTERNAL_PRINCIPAL_MODE", "enforce");
    default(
        "EEX_RELEASE",
        crate::BUILD_RELEASE.unwrap_or(concat!("emerald-", env!("CARGO_PKG_VERSION"))),
    );
    default(
        "RUST_LOG",
        // Quiet by default: a household needs the address, not the services'
        // operator warnings (no telemetry DSN, GPU encoders not present).
        if w.verbose { "info" } else { "error" },
    );

    // The web app, same-origin (so no ALLOWED_ORIGINS is needed).
    force("SERVE_SPA", "1");
    force("EEX_SPA_DIR", w.web.as_os_str());
    force("PORT", w.port.to_string());

    // This process's own internal services.
    force("USE_MEDIA_CORE", "1");
    force("MEDIA_CORE_URL", &w.media_core_url);
    force("MEDIA_TRANSCODER_URL", &w.transcoder_url);
    force("IPTV_SERVICE_URL", &w.iptv_url);
    default("USE_LOCAL_RECOMMENDER", "1");
    force("RECOMMENDER_URL", &w.recommender_url);

    // The library. The transcoder may read exactly the same folders.
    force("MEDIA_LIBRARY_PATHS", &media_list);
    force("TRANSCODER_MEDIA_ROOT", &media_list);
    default("TRANSCODER_FFMPEG_BIN", w.tools.ffmpeg.as_os_str());
    default("IPTV_FFMPEG_BIN", w.tools.ffmpeg.as_os_str());

    // Every database, log and cache inside the data folder.
    default("SERVER_DB_PATH", data("server.db"));
    default("MEDIA_DB_PATH", data("media.db"));
    default("IPTV_DB_PATH", data("iptv.db"));
    default("RECOMMENDER_DB_PATH", data("exchange.db"));
    default("DB_BACKUP_DIR", data("backups"));
    default("DVR_DIR", data("recordings"));
    default("REJECTIONS_PATH", data("rejections.json"));
    default("USER_FEEDBACK_PATH", data("user-feedback.json"));
    default("USER_WATCHLIST_PATH", data("user-watchlist.json"));
    default("USER_POLICIES_PATH", data("user-policies.json"));
    default("USAGE_LOG_PATH", data("usage.jsonl"));
    default("GRAB_LOG_PATH", data("grabs.jsonl"));
    let cache = w.data.join("cache");
    default(
        "TRANSCODER_TMP_DIR",
        cache.join("transcode").into_os_string(),
    );
    default(
        "IPTV_REMUX_TMP_DIR",
        cache.join("iptv-remux").into_os_string(),
    );
    // The recommender's optional MiniLM files: beside the program when a
    // bundle ships them, else the data folder (absent: its embedding job
    // logs an error nightly and everything else works).
    let model_beside = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join("minilm")))
        .filter(|d| d.is_dir());
    default(
        "RECOMMENDER_MODEL_DIR",
        model_beside
            .unwrap_or_else(|| w.data.join("minilm"))
            .into_os_string(),
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saved_media_round_trips() {
        let file = std::env::temp_dir().join(format!("eex-conf-{}", std::process::id()));
        let folders = vec![
            PathBuf::from("/srv/media"),
            PathBuf::from("/mnt/more films"),
        ];
        save_media(&file, &folders).unwrap();
        assert_eq!(read_saved_media(&file), folders);
        std::fs::remove_file(&file).unwrap();
        assert!(read_saved_media(&file).is_empty());
    }

    #[test]
    fn expand_home_only_touches_a_leading_tilde() {
        assert_eq!(expand_home(Path::new("/a/~/b")), PathBuf::from("/a/~/b"));
        assert_eq!(
            expand_home(Path::new("relative")),
            PathBuf::from("relative")
        );
    }
}
