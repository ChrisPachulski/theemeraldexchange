//! Offline scoring hook for the file-name parser.
//!
//! Reads one JSON object per line on stdin (`{"path": "..."}`), parses the
//! path's file name with [`media_core::filename::parse_filename`] and writes
//! one JSON object per line on stdout. A grader outside the repository
//! compares the output with labelled corpora; no corpus is committed.
//!
//! ```text
//! cargo run -p media-core --example matcher_eval < names.jsonl > parsed.jsonl
//! ```
//!
//! With `--new` the whole path goes through
//! [`media_core::release_name::parse_path`] instead and every field is
//! written, `null` where the parser found nothing.
//!
//! With `--wired` the path is classified as the scanner classifies it
//! ([`media_core::filename::classify_with`]), under the library root the
//! row's own `"type"` says it would sit in (`"episode"`: a Shows root,
//! `"movie"`: a Movies root, anything else: no root). `--old-rooted` is the
//! same call without the path parser's second reading, so the two outputs
//! differ only where that reading acted. Neither reads the file system: a
//! show folder's season folders are the one the path itself shows, if any.

use std::io::{self, BufRead, Write};
use std::path::Path;

use media_core::filename::{self, ParsedName, RootKind};
use media_core::release_name::{self, ReleaseKind};
use serde_json::{Value, json};

/// The season folders of `folder` as far as `file`'s own path shows them:
/// the file's "Season N" folder when it sits directly in `folder`, else none.
fn path_season_dirs(file: &Path, folder: &Path) -> Vec<i64> {
    let parent = file.parent();
    let season = parent
        .filter(|p| p.parent() == Some(folder))
        .and_then(|p| p.file_name()?.to_str())
        .and_then(media_core::show_match::season_dir_number)
        .filter(|s| *s > 0);
    season.into_iter().collect()
}

/// The scanner's classification of `row`'s path under the root its label
/// implies, with or without the path parser's second reading.
fn rooted(row: &Value, path: &str, fallback: bool) -> ParsedName {
    let kind = match row.get("type").and_then(Value::as_str) {
        Some("episode") => RootKind::Shows,
        Some("movie") => RootKind::Movies,
        _ => RootKind::Auto,
    };
    let file = Path::new(path);
    let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
    let dirs = |folder: &Path| Some(path_season_dirs(file, folder));
    if fallback {
        filename::classify_with(kind, file, name, &dirs)
    } else {
        filename::classify_without_fallback_with(kind, file, name, &dirs)
    }
}

fn main() -> io::Result<()> {
    let flag = |name: &str| std::env::args().skip(1).any(|a| a == name);
    let (new, wired, old_rooted) = (flag("--new"), flag("--wired"), flag("--old-rooted"));
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut out = stdout.lock();
    for line in stdin.lock().lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let row: Value = serde_json::from_str(&line).unwrap_or(Value::Null);
        let path = row.get("path").and_then(Value::as_str).unwrap_or("");
        if new {
            let p = release_name::parse_path(path);
            let kind = match p.kind {
                ReleaseKind::Movie => "movie",
                ReleaseKind::Episode => "episode",
                ReleaseKind::Unknown => "unknown",
            };
            let title = (p.kind != ReleaseKind::Unknown).then_some(p.title);
            let parsed = json!({
                "path": path, "type": kind, "title": title,
                "year": p.year, "season": p.season, "episode": p.episode,
            });
            writeln!(out, "{parsed}")?;
            continue;
        }
        let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
        let read = if wired || old_rooted {
            rooted(&row, path, wired)
        } else {
            filename::parse_filename(name)
        };
        let parsed = match read {
            ParsedName::Movie { title, year } => {
                json!({"path": path, "type": "movie", "title": title, "year": year})
            }
            ParsedName::Episode {
                show,
                season,
                episode,
            } => json!({
                "path": path, "type": "episode", "title": show,
                "season": season, "episode": episode,
            }),
            ParsedName::Unknown => json!({"path": path, "type": "unknown"}),
        };
        writeln!(out, "{parsed}")?;
    }
    Ok(())
}
