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

use std::io::{self, BufRead, Write};

use media_core::filename::{self, ParsedName};
use serde_json::{Value, json};

fn main() -> io::Result<()> {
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
        let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
        let parsed = match filename::parse_filename(name) {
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
