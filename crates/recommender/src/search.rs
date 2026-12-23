//! Plain-language title search: "something funny under 90 minutes we
//! haven't seen" answered from memory, with no cloud call.
//!
//! [`parse`] turns the request into hard filters plus soft text (pure
//! token matching against [`lexicon`]); [`index`] holds the catalog in RAM;
//! [`rank`] filters, then scores meaning, words, anchors, tone and quality;
//! [`household`] is the seam to members, caps, watched and owned.
//! [`Service`] ties them together for `POST /search` and `search-eval`.

pub mod concepts;
pub mod eval;
pub mod household;
pub mod index;
pub mod lexicon;
pub mod parse;
pub mod rank;
pub mod text;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock, RwLock};

use serde_json::{Value, json};
use sqlx::SqlitePool;

use crate::embed::Embedder;
use crate::{Error, Result};
use concepts::KeywordVectors;
use household::Household;
use index::Index;
use rank::{Evidence, Hit, MemberView};

pub const DEFAULT_K: usize = 10;
pub const MAX_K: usize = 100;
/// Embedded soft texts kept; household phrasing repeats ("something funny").
const VECTOR_CACHE: usize = 512;

#[derive(Clone, Debug, Default)]
pub struct Request {
    pub query: String,
    /// The asking member(s): whose watched state and rating caps apply.
    pub members: Vec<String>,
    pub k: usize,
    /// Rating caps the caller vouches for, by member; `None` inside means
    /// "this member is uncapped". Overrides the catalog's member table.
    pub caps: Option<HashMap<String, Option<String>>>,
}

pub struct Response {
    pub results: Vec<Hit>,
    pub parsed: Value,
    /// Milliseconds spent parsing (with the household lookups), encoding
    /// and ranking.
    pub timing: [f64; 3],
}

impl Response {
    /// The `POST /search` answer.
    pub fn to_json(&self) -> Value {
        let results: Vec<Value> = self
            .results
            .iter()
            .map(|h| {
                json!({
                    "tmdb_id": h.tmdb_id,
                    "kind": h.kind.as_str(),
                    "title": h.title,
                    "year": h.year,
                    "runtime": h.runtime,
                    "score": (f64::from(h.score) * 1000.0).round() / 1000.0,
                    "why": h.why,
                })
            })
            .collect();
        let ms = |v: f64| (v * 10.0).round() / 10.0;
        json!({
            "results": results,
            "parsed": self.parsed,
            "diag": {
                "parse_ms": ms(self.timing[0]),
                "encode_ms": ms(self.timing[1]),
                "rank_ms": ms(self.timing[2]),
            },
        })
    }
}

/// The search engine as the server holds it: the index and the encoder load
/// once, on first use or at startup, and the index is swapped whole when the
/// catalog changes.
pub struct Service {
    pool: SqlitePool,
    model_dir: PathBuf,
    index: RwLock<Option<Arc<Index>>>,
    /// One load at a time; a second caller waits for the first.
    loading: tokio::sync::Mutex<()>,
    /// None inside: the model could not be loaded and meaning is off.
    embedder: OnceLock<Option<Arc<Embedder>>>,
    household: tokio::sync::OnceCell<Household>,
    vectors: Mutex<HashMap<String, Arc<Vec<f32>>>>,
    /// Keyword vectors for the current index, and every keyword name ever
    /// embedded (so a refresh only encodes the new ones).
    concepts: RwLock<Arc<KeywordVectors>>,
    keyword_cache: Mutex<HashMap<String, concepts::Quantized>>,
    /// Where the keyword vectors are kept between runs, if anywhere.
    cache_dir: Option<PathBuf>,
}

impl Service {
    pub fn new(pool: SqlitePool, model_dir: PathBuf) -> Self {
        Service {
            pool,
            model_dir,
            index: RwLock::new(None),
            loading: tokio::sync::Mutex::new(()),
            embedder: OnceLock::new(),
            household: tokio::sync::OnceCell::new(),
            vectors: Mutex::new(HashMap::new()),
            concepts: RwLock::new(Arc::default()),
            keyword_cache: Mutex::new(HashMap::new()),
            cache_dir: None,
        }
    }

    /// Keep keyword vectors in `dir` between runs: they are encoded once,
    /// and a later start only encodes keywords it has not seen.
    pub fn with_cache_dir(mut self, dir: PathBuf) -> Self {
        self.cache_dir = Some(dir);
        self
    }

    /// Is there an index to answer from right now?
    pub fn is_ready(&self) -> bool {
        self.current().is_some()
    }

    fn current(&self) -> Option<Arc<Index>> {
        self.index.read().expect("index lock").clone()
    }

    /// The index, loading it if this is the first call.
    pub async fn index(self: &Arc<Self>) -> Result<Arc<Index>> {
        if let Some(ix) = self.current() {
            return Ok(ix);
        }
        let _gate = self.loading.lock().await;
        if let Some(ix) = self.current() {
            return Ok(ix);
        }
        self.rebuild().await
    }

    async fn rebuild(self: &Arc<Self>) -> Result<Arc<Index>> {
        let t0 = std::time::Instant::now();
        let ix = Arc::new(Index::load(&self.pool).await?);
        tracing::info!(
            "search index loaded: {} titles in {:.1}s (rss {} MB)",
            ix.len(),
            t0.elapsed().as_secs_f64(),
            rss_mb()
        );
        *self.index.write().expect("index lock") = Some(ix.clone());
        // Searches already run on the new index; keyword vectors follow.
        let (me, built) = (self.clone(), ix.clone());
        let concepts = tokio::task::spawn_blocking(move || -> Result<KeywordVectors> {
            let Some(embedder) = me.embedder() else {
                return Ok(KeywordVectors::default());
            };
            let mut cache = me.keyword_cache.lock().expect("keyword cache");
            let model = crate::featurize::model_identity();
            let file = me.cache_dir.as_ref().map(|d| d.join(concepts::CACHE_FILE));
            if cache.is_empty()
                && let Some(file) = &file
            {
                *cache = concepts::load_cache(file, &model);
            }
            let had = cache.len();
            let vectors = KeywordVectors::build(&built, &embedder, &mut cache)?;
            if cache.len() > had
                && let Some(file) = &file
                && let Err(e) = concepts::save_cache(file, &model, &cache)
            {
                tracing::warn!("search keyword vectors not saved to {file:?}: {e}");
            }
            Ok(vectors)
        })
        .await
        .map_err(|e| Error::Embed(e.to_string()))??;
        tracing::info!(
            "search keyword vectors ready: {} in {:.1}s total (rss {} MB)",
            concepts.len(),
            t0.elapsed().as_secs_f64(),
            rss_mb()
        );
        *self.concepts.write().expect("concepts lock") = Arc::new(concepts);
        Ok(ix)
    }

    /// Rebuild when the catalog tables moved since the index was built. The
    /// check is five COUNT/MAX queries. The stale index is dropped before
    /// the new one is built, so memory never holds two: for those seconds
    /// search is not ready, which a nightly catalog change can afford and a
    /// 1.5 GB container cannot. Returns whether it rebuilt.
    pub async fn refresh(self: &Arc<Self>) -> Result<bool> {
        let _gate = self.loading.lock().await;
        if let Some(ix) = self.current()
            && ix.generation == index::generation(&self.pool).await?
        {
            return Ok(false);
        }
        *self.index.write().expect("index lock") = None;
        *self.concepts.write().expect("concepts lock") = Arc::default();
        self.rebuild().await?;
        Ok(true)
    }

    /// The encoder, loaded on first use. Without the model files search
    /// still answers from words, tone and filters.
    fn embedder(&self) -> Option<Arc<Embedder>> {
        self.embedder
            .get_or_init(|| match Embedder::load(&self.model_dir) {
                Ok(e) => Some(Arc::new(e)),
                Err(e) => {
                    tracing::warn!("search runs without semantic ranking: {e}");
                    None
                }
            })
            .clone()
    }

    /// Load the index and the model now rather than on the first request.
    pub async fn warm(self: &Arc<Self>) -> Result<()> {
        // The model first: loading it briefly holds the weights twice, and
        // the index build then reuses that memory instead of adding to it.
        let me = self.clone();
        tokio::task::spawn_blocking(move || me.embed("warm up"))
            .await
            .map_err(|e| Error::Embed(e.to_string()))?;
        tracing::info!("search encoder loaded (rss {} MB)", rss_mb());
        self.index().await?;
        Ok(())
    }

    fn embed(&self, soft: &str) -> Option<Arc<Vec<f32>>> {
        if let Some(v) = self.vectors.lock().expect("vector cache").get(soft) {
            return Some(v.clone());
        }
        let embedder = self.embedder()?;
        let v = match embedder.encode(&[soft.to_string()]) {
            Ok(mut vs) => Arc::new(vs.pop()?),
            Err(e) => {
                tracing::warn!("query embedding failed: {e}");
                return None;
            }
        };
        let mut cache = self.vectors.lock().expect("vector cache");
        if cache.len() >= VECTOR_CACHE {
            cache.clear();
        }
        cache.insert(soft.to_string(), v.clone());
        Some(v)
    }

    pub async fn search(self: &Arc<Self>, req: Request) -> Result<Response> {
        let t0 = std::time::Instant::now();
        let ix = self.index().await?;
        let household = self
            .household
            .get_or_try_init(|| Household::detect(self.pool.clone()))
            .await?;
        let names = household.member_names().await?;
        let ctx = parse::Context {
            now_year: ix.now_year,
            members: &names,
        };
        let mut parsed = parse::parse(&req.query, &*ix, &ctx);
        let mut notes: Vec<&str> = Vec::new();

        let cap = household.cap(&req.members, req.caps.as_ref()).await?;
        let mut view = MemberView {
            cap,
            ..MemberView::default()
        };
        let flags = |rows: Vec<(String, i64)>| {
            let mut v = vec![false; ix.len()];
            for (kind, id) in rows {
                if let Some(doc) = ix.doc_of(&kind, id) {
                    v[doc as usize] = true;
                }
            }
            v
        };
        if parsed.watched.is_some() {
            // "that sam hasn't seen" names its subject; otherwise the askers.
            let watchers = if parsed.watchers.is_empty() {
                &req.members
            } else {
                &parsed.watchers
            };
            if watchers.is_empty() {
                // Nobody to check against: say so instead of guessing.
                parsed.watched = None;
                notes.push("watched filter ignored: no member given");
            }
            for member in watchers {
                view.watched
                    .push((member.clone(), flags(household.watched(member).await?)));
            }
        }
        if parsed.owned.is_some() {
            view.owned = Some(flags(household.owned().await?));
        }

        let k = if req.k == 0 {
            DEFAULT_K
        } else {
            req.k.min(MAX_K)
        };
        let me = self.clone();
        let parse_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let (results, parsed, encode_ms, rank_ms) = tokio::task::spawn_blocking(move || {
            let t1 = std::time::Instant::now();
            let vec = (!parsed.soft.is_empty())
                .then(|| me.embed(&parsed.soft))
                .flatten();
            // Keywords are matched on the literal words ("heist" of "funny
            // heist"); a long description is not about any one keyword.
            let concepts = if parsed.descriptive || parsed.words.is_empty() {
                Vec::new()
            } else {
                let keywords = me.concepts.read().expect("concepts lock").clone();
                me.embed(&parsed.words)
                    .map(|v| keywords.nearest(&v))
                    .unwrap_or_default()
            };
            let evidence = Evidence {
                query_vec: vec.as_deref().map(Vec::as_slice),
                concepts,
            };
            let encode_ms = t1.elapsed().as_secs_f64() * 1000.0;
            let t2 = std::time::Instant::now();
            let hits = rank::rank(&ix, &parsed, &view, &evidence, k);
            let rank_ms = t2.elapsed().as_secs_f64() * 1000.0;
            (hits, parsed, encode_ms, rank_ms)
        })
        .await
        .map_err(|e| Error::Invalid(format!("search task failed: {e}")))?;

        let mut parsed = parsed.to_json();
        if let Some(cap) = cap {
            parsed["rating_cap"] = json!(lexicon::severity_label(cap));
        }
        if !notes.is_empty() {
            parsed["notes"] = json!(notes);
        }
        Ok(Response {
            results,
            parsed,
            timing: [parse_ms, encode_ms, rank_ms],
        })
    }
}

/// Resident memory of this process, for the load log; 0 where /proc is not.
fn rss_mb() -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find_map(|l| l.strip_prefix("VmRSS:"))
                .and_then(|v| v.trim().trim_end_matches("kB").trim().parse::<u64>().ok())
        })
        .map_or(0, |kb| kb / 1024)
}

#[cfg(test)]
mod tests;
