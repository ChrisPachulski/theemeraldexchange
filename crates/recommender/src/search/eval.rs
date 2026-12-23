//! `eex-recommender search-eval`: the offline grader's door. Loads the
//! catalog and the model once, then answers one JSON request per stdin line
//! with one JSON line on stdout, flushed, in order:
//!
//! in:  `{"id", "query", "member"?, "members"?, "k"?}`
//! out: `{"id", "results": [{"tmdb_id", "kind"}]}`
//!
//! The catalog is opened read-only and never migrated. `--cache DIR` keeps the
//! keyword vectors between runs. `--search-model DIR` turns search's own model
//! on; its title vectors come from the catalog's `title_search_vectors`, or
//! from another SQLite file's with `--vectors FILE`.

use std::io::{BufRead, Write};
use std::path::PathBuf;
use std::sync::Arc;

use serde_json::{Value, json};

use super::{DEFAULT_K, MAX_K, Request, Service};
use crate::Result;

fn request(line: &Value) -> Request {
    let mut members: Vec<String> = Vec::new();
    let named = line["member"].as_str().into_iter();
    let listed = line["members"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str);
    for m in named.chain(listed) {
        if !m.is_empty() && !members.iter().any(|have| have == m) {
            members.push(m.to_string());
        }
    }
    Request {
        query: line["query"].as_str().unwrap_or_default().to_string(),
        members,
        k: line["k"]
            .as_u64()
            .map_or(DEFAULT_K, |k| (k as usize).clamp(1, MAX_K)),
        caps: None,
    }
}

#[derive(Default)]
pub struct Opts {
    pub db: PathBuf,
    pub model_dir: PathBuf,
    pub search_model_dir: Option<PathBuf>,
    pub vectors: Option<PathBuf>,
    pub cache_dir: Option<PathBuf>,
}

pub async fn run(opts: Opts) -> Result<()> {
    let pool = match &opts.vectors {
        Some(file) => crate::db::open_read_only_with(&opts.db, file).await?,
        None => crate::db::open_read_only(&opts.db).await?,
    };
    let mut service = Service::new(pool.clone(), opts.model_dir);
    if let Some(dir) = opts.search_model_dir {
        service = service.with_search_model(dir);
    }
    if opts.vectors.is_some() {
        service = service.with_vectors_table(&format!("side.{}", super::vectors::TABLE));
    }
    // Nothing is written next to a catalog unless a cache directory is named.
    if let Some(dir) = opts.cache_dir {
        service = service.with_cache_dir(dir);
    }
    let service = Arc::new(service);
    service.warm().await?;
    let trace = std::env::var_os("SEARCH_EVAL_TRACE").is_some();
    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout();
    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        // A bad line still gets its answer line, so the grader stays in step.
        let parsed: Value = serde_json::from_str(&line).unwrap_or(Value::Null);
        let results: Vec<Value> = match service.search(request(&parsed)).await {
            Ok(res) => {
                // SEARCH_EVAL_TRACE=1: what the parser understood, on stderr.
                if trace {
                    eprintln!("{} {:?} {}", parsed["id"], res.timing, res.parsed);
                }
                res
            }
            .results
            .iter()
            .map(|h| json!({ "tmdb_id": h.tmdb_id, "kind": h.kind.as_str() }))
            .collect(),
            Err(e) => {
                tracing::error!("search-eval: {e}");
                Vec::new()
            }
        };
        let out = json!({ "id": parsed["id"], "results": results });
        if writeln!(stdout, "{out}")
            .and_then(|()| stdout.flush())
            .is_err()
        {
            break;
        }
    }
    pool.close().await;
    Ok(())
}
