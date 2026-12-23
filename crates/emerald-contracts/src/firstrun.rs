//! Zero-config first run: the boot secrets nobody should have to write.
//!
//! A fresh install has no `.env`. Every secret the services refuse to boot
//! without ([`SECRET_NAMES`]) that is absent from the environment is generated
//! once, kept in `<dir>/secrets.env` (0600 on unix) and read back on every
//! later start, so sessions and device sign-ins survive a restart.
//!
//! An explicit environment value always wins and is never written to the
//! file: a deployment that already sets all of them never gets a secrets file
//! at all.
//!
//! The file is created with a hard link from a finished temp file, so of
//! several processes that share `dir` and start at once, exactly one writes it
//! and the rest read that copy: the shared secrets
//! (`INTERNAL_PRINCIPAL_SECRET`, `STREAM_TOKEN_SECRET`,
//! `RECOMMENDER_EVENT_SECRET`) cannot desync.

use std::collections::BTreeMap;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;

/// Every secret a production boot requires, across all five services.
pub const SECRET_NAMES: [&str; 5] = [
    "SESSION_SECRET",
    "STREAM_TOKEN_SECRET",
    "DEVICE_TOKEN_SECRET",
    "INTERNAL_PRINCIPAL_SECRET",
    "RECOMMENDER_EVENT_SECRET",
];

/// The file inside the data dir.
pub const SECRETS_FILE: &str = "secrets.env";

/// A directory shared by every service of one install. When set, each service
/// fills its missing secrets from `<dir>/secrets.env`.
pub const SECRETS_DIR_ENV: &str = "EMERALD_SECRETS_DIR";

/// 48 random bytes, base64: the documented `openssl rand -base64 48`.
fn generate() -> String {
    STANDARD.encode(rand::random::<[u8; 48]>())
}

fn parse(text: &str) -> BTreeMap<String, String> {
    text.lines()
        .filter_map(|line| {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                return None;
            }
            let (k, v) = line.split_once('=')?;
            let v = v.trim();
            (!v.is_empty()).then(|| (k.trim().to_string(), v.to_string()))
        })
        .collect()
}

fn render(secrets: &BTreeMap<String, String>) -> String {
    let mut out = String::from(
        "# The Emerald Exchange: generated on first start. Keep this file private and\n\
         # back it up with the rest of the data folder. Deleting it signs everyone out.\n",
    );
    for (k, v) in secrets {
        out.push_str(k);
        out.push('=');
        out.push_str(v);
        out.push('\n');
    }
    out
}

/// A new file nobody else can read (0600 on unix; on Windows the data dir's
/// ACL, which is per-user under %LOCALAPPDATA%, is the protection).
fn create_private(path: &Path) -> io::Result<std::fs::File> {
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts.open(path)
}

fn write_temp(dir: &Path, secrets: &BTreeMap<String, String>) -> io::Result<PathBuf> {
    let tmp = dir.join(format!(
        ".{SECRETS_FILE}.{}.{}.tmp",
        std::process::id(),
        STANDARD
            .encode(rand::random::<[u8; 6]>())
            .replace(['/', '+'], "_")
    ));
    let mut file = create_private(&tmp)?;
    file.write_all(render(secrets).as_bytes())?;
    file.sync_all()?;
    Ok(tmp)
}

/// The install's secrets: read from `<dir>/secrets.env`, generating the file
/// (or any name it lacks) first. Always returns every [`SECRET_NAMES`] entry.
pub fn load_or_create(dir: &Path) -> io::Result<BTreeMap<String, String>> {
    std::fs::create_dir_all(dir)?;
    let path = dir.join(SECRETS_FILE);
    let mut secrets = match std::fs::read_to_string(&path) {
        Ok(text) => parse(&text),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            let fresh: BTreeMap<String, String> = SECRET_NAMES
                .iter()
                .map(|k| (k.to_string(), generate()))
                .collect();
            let tmp = write_temp(dir, &fresh)?;
            // hard_link refuses an existing target: the first writer wins and
            // everyone (this process included) reads the winner's file.
            let linked = std::fs::hard_link(&tmp, &path);
            let _ = std::fs::remove_file(&tmp);
            match linked {
                Ok(()) => return Ok(fresh),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                // A filesystem without hard links: plain exclusive create.
                Err(_) => match create_private(&path) {
                    Ok(mut f) => {
                        f.write_all(render(&fresh).as_bytes())?;
                        f.sync_all()?;
                        return Ok(fresh);
                    }
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(e) => return Err(e),
                },
            }
            parse(&std::fs::read_to_string(&path)?)
        }
        Err(e) => return Err(e),
    };
    // A file from an older build may lack a newer name: add it, keep the rest.
    let before = secrets.len();
    for name in SECRET_NAMES {
        secrets.entry(name.to_string()).or_insert_with(generate);
    }
    if secrets.len() != before {
        let tmp = write_temp(dir, &secrets)?;
        std::fs::rename(&tmp, &path)?;
    }
    Ok(secrets)
}

/// The `names` the lookup leaves unset or blank.
pub fn missing<'a>(names: &[&'a str], get: impl Fn(&str) -> Option<String>) -> Vec<&'a str> {
    names
        .iter()
        .copied()
        .filter(|k| get(k).is_none_or(|v| v.trim().is_empty()))
        .collect()
}

/// Fill those of `names` the process environment lacks from
/// `<dir>/secrets.env` (creating it on the first start). Returns the names it
/// filled; with none missing the directory is not touched.
///
/// Call it first thing in `main`, before any thread exists: it writes the
/// process environment.
pub fn apply_env<'a>(dir: &Path, names: &[&'a str]) -> io::Result<Vec<&'a str>> {
    let need = missing(names, |k| std::env::var(k).ok());
    if need.is_empty() {
        return Ok(need);
    }
    let secrets = load_or_create(dir)?;
    for name in &need {
        if let Some(value) = secrets.get(*name) {
            // SAFETY: documented to run before any other thread is started.
            unsafe { std::env::set_var(name, value) };
        }
    }
    Ok(need)
}

/// [`apply_env`] for one service's `main`: the shared [`SECRETS_DIR_ENV`]
/// directory when set, else `fallback` (the gateway passes its data dir; the
/// internal services pass None, because a secret only they generated would
/// not match the gateway's). A failure is returned as the boot error text.
pub fn apply_env_for_service(fallback: Option<&Path>, names: &[&str]) -> Result<(), String> {
    let dir = std::env::var(SECRETS_DIR_ENV)
        .ok()
        .filter(|v| !v.trim().is_empty())
        .map(PathBuf::from)
        .or_else(|| fallback.map(Path::to_path_buf));
    let Some(dir) = dir else { return Ok(()) };
    match apply_env(&dir, names) {
        Ok(filled) => {
            if !filled.is_empty() {
                eprintln!(
                    "[first-run] {} not set in the environment: using {}",
                    filled.join(", "),
                    dir.join(SECRETS_FILE).display()
                );
            }
            Ok(())
        }
        Err(e) => Err(format!(
            "could not read or create {}: {e}",
            dir.join(SECRETS_FILE).display()
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "eex-firstrun-{name}-{}-{}",
            std::process::id(),
            STANDARD
                .encode(rand::random::<[u8; 6]>())
                .replace(['/', '+'], "_")
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn generates_once_then_rereads_the_same_values() {
        let dir = scratch("reread");
        let first = load_or_create(&dir).unwrap();
        assert_eq!(first.len(), SECRET_NAMES.len());
        for name in SECRET_NAMES {
            // 48 bytes of base64: clears the 32-character production gate.
            assert_eq!(first[name].len(), 64, "{name}");
        }
        // Pairwise distinct (the auth config refuses a shared value).
        let distinct: std::collections::BTreeSet<_> = first.values().collect();
        assert_eq!(distinct.len(), SECRET_NAMES.len());
        assert_eq!(load_or_create(&dir).unwrap(), first);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn the_file_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = scratch("mode");
        load_or_create(&dir).unwrap();
        let mode = std::fs::metadata(dir.join(SECRETS_FILE))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
        // No temp file is left behind.
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_name_missing_from_an_older_file_is_added_and_the_rest_kept() {
        let dir = scratch("upgrade");
        std::fs::write(
            dir.join(SECRETS_FILE),
            "# old\nSESSION_SECRET=keep-me\nSTREAM_TOKEN_SECRET=\n",
        )
        .unwrap();
        let got = load_or_create(&dir).unwrap();
        assert_eq!(got["SESSION_SECRET"], "keep-me");
        assert_eq!(got["STREAM_TOKEN_SECRET"].len(), 64);
        assert_eq!(got.len(), SECRET_NAMES.len());
        assert_eq!(load_or_create(&dir).unwrap(), got);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn concurrent_first_starts_agree_on_one_file() {
        let dir = scratch("race");
        let handles: Vec<_> = (0..8)
            .map(|_| {
                let dir = dir.clone();
                std::thread::spawn(move || load_or_create(&dir).unwrap())
            })
            .collect();
        let all: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        for other in &all[1..] {
            assert_eq!(other, &all[0]);
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn missing_counts_blank_as_unset() {
        let env = |k: &str| match k {
            "SESSION_SECRET" => Some("set".to_string()),
            "STREAM_TOKEN_SECRET" => Some("  ".to_string()),
            _ => None,
        };
        let need = missing(&SECRET_NAMES, env);
        assert!(!need.contains(&"SESSION_SECRET"));
        assert!(need.contains(&"STREAM_TOKEN_SECRET"));
        assert_eq!(need.len(), 4);
    }
}
