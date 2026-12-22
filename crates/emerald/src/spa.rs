//! The web app, embedded at build time (see build.rs) and unpacked into the
//! data folder so the gateway serves it exactly as it serves `./dist` in the
//! container image.

use std::path::{Path, PathBuf};

mod embedded {
    include!(concat!(env!("OUT_DIR"), "/spa.rs"));
}

const STAMP_FILE: &str = ".emerald-web-stamp";

const PLACEHOLDER: &str = "<!doctype html><meta charset=\"utf-8\"><title>The Emerald Exchange</title>\
<body style=\"font-family:system-ui;margin:3rem;max-width:40rem\">\
<h1>The Emerald Exchange is running</h1>\
<p>This build of <code>emerald</code> was compiled without the web app, so there is no page to \
show. The API is up at <a href=\"/api/health\">/api/health</a>.</p>\
<p>To bundle the web app, run <code>npm ci &amp;&amp; npm run build</code> in the repository and \
build <code>emerald</code> again.</p></body>";

/// Whether this build carries the real web app.
pub fn bundled() -> bool {
    !embedded::FILES.is_empty()
}

/// Write the embedded app to `dir` (skipped when `dir` already holds this
/// build's copy) and return `dir`.
pub fn unpack(dir: &Path) -> std::io::Result<PathBuf> {
    let stamp = dir.join(STAMP_FILE);
    if std::fs::read_to_string(&stamp).is_ok_and(|s| s == embedded::STAMP)
        && dir.join("index.html").is_file()
    {
        return Ok(dir.to_path_buf());
    }
    // A different build's files: replace them all, so no stale hashed asset
    // lingers beside the new index.html.
    if dir.exists() {
        std::fs::remove_dir_all(dir)?;
    }
    std::fs::create_dir_all(dir)?;
    if embedded::FILES.is_empty() {
        std::fs::write(dir.join("index.html"), PLACEHOLDER)?;
    }
    for (rel, bytes) in embedded::FILES {
        let path = rel
            .split('/')
            .fold(dir.to_path_buf(), |p, part| p.join(part));
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(path, bytes)?;
    }
    std::fs::write(stamp, embedded::STAMP)?;
    Ok(dir.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unpack_writes_an_index_and_is_idempotent() {
        let dir = std::env::temp_dir().join(format!("eex-spa-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        unpack(&dir).unwrap();
        assert!(dir.join("index.html").is_file());
        // A stray file survives a second unpack of the same build (no rewrite).
        std::fs::write(dir.join("marker"), b"x").unwrap();
        unpack(&dir).unwrap();
        assert!(dir.join("marker").is_file());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
