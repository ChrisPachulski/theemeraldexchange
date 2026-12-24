//! Plain-language title search: "something funny under 90 minutes we
//! haven't seen" answered from memory, with no cloud call.
//!
//! [`parse`] turns the request into hard filters plus soft text (pure
//! token matching against [`lexicon`]); [`hints`] reads what a long
//! description gives away; [`index`] holds the catalog in RAM ([`load`] reads
//! it from exchange.db, [`vectors`] keeps search's own title vectors there);
//! [`rank`] filters, then scores meaning, words, anchors, tone and quality;
//! [`household`] is the seam to members, caps, watched and owned.
//! [`Service`] ties them together for `POST /search` and `search-eval`.

pub mod concepts;
pub mod eval;
pub mod hints;
pub mod household;
pub mod index;
pub mod lexicon;
pub mod load;
pub mod parse;
pub mod rank;
pub mod text;
pub mod vectors;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use sqlx::SqlitePool;

use crate::embed::Embedder;
use crate::{Error, Result};
use concepts::KeywordVectors;
use household::Household;
use index::Index;
use rank::{Evidence, Hit, MemberView};
use vectors::Space;

pub const DEFAULT_K: usize = 10;
pub const MAX_K: usize = 100;
/// Embedded soft texts kept; household phrasing repeats ("something funny").
const VECTOR_CACHE: usize = 512;
/// Words of a long description that are encoded: 200 find no more titles and
/// take twice as long.
const DESCRIPTION_WORDS: usize = 90;
/// The background work on title vectors keeps off the CPU this long after a
/// search, so people looking things up do not wait for it.
const QUIET_AFTER_SEARCH: Duration = Duration::from_secs(5);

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

/// What an index was built from; a different one means it is stale.
#[derive(Debug, PartialEq)]
struct Source {
    space: Space,
    tables: Vec<crate::db::TableGeneration>,
    /// Last write to search's own vectors, when they are in use.
    vectors: String,
}

/// An index with where it came from. Derefs to the [`Index`].
pub struct Loaded {
    index: Index,
    source: Source,
}

impl std::ops::Deref for Loaded {
    type Target = Index;
    fn deref(&self) -> &Index {
        &self.index
    }
}

/// An encoder that loads on first use.
#[derive(Default)]
enum Encoder {
    #[default]
    Unloaded,
    /// The files are not there or do not load; not tried again.
    Missing,
    Ready(Arc<Embedder>),
}

/// Keyword vectors ever embedded, and the model they belong to.
#[derive(Default)]
struct KeywordCache {
    model: String,
    vectors: HashMap<String, index::Quantized>,
}

/// The search engine as the server holds it: the index and the encoder load
/// once, on first use or at startup, and the index is swapped whole when the
/// catalog changes.
pub struct Service {
    pool: SqlitePool,
    /// The recommender's MiniLM, for as long as its vectors are searched.
    model_dir: PathBuf,
    /// Search's own model; None keeps search on the recommender's vectors.
    search_model_dir: Option<PathBuf>,
    /// Where search's own vectors are read from.
    vectors_table: String,
    index: RwLock<Option<Arc<Loaded>>>,
    /// One load at a time; a second caller waits for the first.
    loading: tokio::sync::Mutex<()>,
    base_encoder: Mutex<Encoder>,
    search_encoder: Mutex<Encoder>,
    household: tokio::sync::OnceCell<Household>,
    /// Embedded requests, by the current index's vector space.
    vectors: Mutex<HashMap<String, Arc<Vec<f32>>>>,
    /// Keyword vectors for the current index, and every keyword name ever
    /// embedded (so a refresh only encodes the new ones).
    concepts: RwLock<Arc<KeywordVectors>>,
    keyword_cache: Mutex<KeywordCache>,
    /// Where the keyword vectors are kept between runs, if anywhere.
    cache_dir: Option<PathBuf>,
    last_search: Mutex<Option<Instant>>,
    /// The catalog state the title vectors were last brought up to.
    kept_up: Mutex<Option<Vec<crate::db::TableGeneration>>>,
}

impl Service {
    pub fn new(pool: SqlitePool, model_dir: PathBuf) -> Self {
        Service {
            pool,
            model_dir,
            search_model_dir: None,
            vectors_table: vectors::TABLE.to_string(),
            index: RwLock::new(None),
            loading: tokio::sync::Mutex::new(()),
            base_encoder: Mutex::default(),
            search_encoder: Mutex::default(),
            household: tokio::sync::OnceCell::new(),
            vectors: Mutex::new(HashMap::new()),
            concepts: RwLock::new(Arc::default()),
            keyword_cache: Mutex::default(),
            cache_dir: None,
            last_search: Mutex::new(None),
            kept_up: Mutex::new(None),
        }
    }

    /// Keep keyword vectors in `dir` between runs: they are encoded once,
    /// and a later start only encodes keywords it has not seen.
    pub fn with_cache_dir(mut self, dir: PathBuf) -> Self {
        self.cache_dir = Some(dir);
        self
    }

    /// Search with gte-small from `dir`, once every title has its vector.
    pub fn with_search_model(mut self, dir: PathBuf) -> Self {
        self.search_model_dir = Some(dir);
        self
    }

    /// Read search's own vectors from `table` instead of exchange.db's.
    pub fn with_vectors_table(mut self, table: &str) -> Self {
        self.vectors_table = table.to_string();
        self
    }

    /// Is there an index to answer from right now?
    pub fn is_ready(&self) -> bool {
        self.current().is_some()
    }

    fn current(&self) -> Option<Arc<Loaded>> {
        self.index.read().expect("index lock").clone()
    }

    /// The index, loading it if this is the first call.
    pub async fn index(self: &Arc<Self>) -> Result<Arc<Loaded>> {
        if let Some(ix) = self.current() {
            return Ok(ix);
        }
        let _gate = self.loading.lock().await;
        if let Some(ix) = self.current() {
            return Ok(ix);
        }
        let source = self.source().await?;
        self.rebuild(source).await
    }

    /// What an index built now would be built from.
    async fn source(self: &Arc<Self>) -> Result<Source> {
        let own = self.search_model_dir.is_some()
            && vectors::ready(&self.pool, &self.vectors_table).await?
            && self
                .encoder_async(Space::Search {
                    table: self.vectors_table.clone(),
                })
                .await?
                .is_some();
        let (space, vectors) = if own {
            let table = self.vectors_table.clone();
            let written = vectors::last_write(&self.pool, &table).await?;
            (Space::Search { table }, written)
        } else {
            (Space::Features, String::new())
        };
        Ok(Source {
            space,
            tables: load::generation(&self.pool).await?,
            vectors,
        })
    }

    async fn rebuild(self: &Arc<Self>, source: Source) -> Result<Arc<Loaded>> {
        let t0 = Instant::now();
        self.vectors.lock().expect("vector cache").clear();
        if source.space != Space::Features {
            // The recommender's encoder has done its work here.
            *self.base_encoder.lock().expect("encoder lock") = Encoder::Unloaded;
        }
        let ix = Arc::new(Loaded {
            index: load::load(&self.pool, &source.space).await?,
            source,
        });
        tracing::info!(
            "search index loaded: {} titles in {:.1}s (rss {} MB)",
            ix.len(),
            t0.elapsed().as_secs_f64(),
            rss_mb()
        );
        *self.index.write().expect("index lock") = Some(ix.clone());
        // Searches already run on the new index; keyword vectors follow.
        let (me, built) = (self.clone(), ix.clone());
        let concepts = tokio::task::spawn_blocking(move || me.keyword_vectors(&built))
            .await
            .map_err(|e| Error::Embed(e.to_string()))??;
        tracing::info!(
            "search keyword vectors ready: {} in {:.1}s total (rss {} MB)",
            concepts.len(),
            t0.elapsed().as_secs_f64(),
            rss_mb()
        );
        *self.concepts.write().expect("concepts lock") = Arc::new(concepts);
        release_freed_memory();
        Ok(ix)
    }

    /// Embed the index's keywords, reusing every vector already known.
    fn keyword_vectors(&self, ix: &Loaded) -> Result<KeywordVectors> {
        let Some(embedder) = self.encoder(&ix.source.space) else {
            return Ok(KeywordVectors::default());
        };
        let (model, scale) = match ix.source.space {
            Space::Features => (crate::featurize::model_identity(), concepts::MINILM),
            Space::Search { .. } => (vectors::identity(), concepts::GTE),
        };
        let mut cache = self.keyword_cache.lock().expect("keyword cache");
        let file = self
            .cache_dir
            .as_ref()
            .map(|d| d.join(concepts::CACHE_FILE));
        if cache.model != model {
            cache.vectors = file
                .as_ref()
                .map(|f| concepts::load_cache(f, &model))
                .unwrap_or_default();
            cache.model = model;
        }
        let had = cache.vectors.len();
        let built = KeywordVectors::build(ix, &embedder, &mut cache.vectors, scale)?;
        if cache.vectors.len() > had
            && let Some(file) = &file
            && let Err(e) = concepts::save_cache(file, &cache.model, &cache.vectors)
        {
            tracing::warn!("search keyword vectors not saved to {file:?}: {e}");
        }
        Ok(built)
    }

    /// Rebuild when the catalog tables moved since the index was built. The
    /// check is a handful of COUNT/MAX queries. The stale index is dropped
    /// before the new one is built, so memory never holds two: for those
    /// seconds search is not ready, which a nightly catalog change can afford
    /// and a 1.5 GB container cannot. Returns whether it rebuilt.
    pub async fn refresh(self: &Arc<Self>) -> Result<bool> {
        let _gate = self.loading.lock().await;
        let source = self.source().await?;
        if self.current().is_some_and(|ix| ix.source == source) {
            return Ok(false);
        }
        *self.index.write().expect("index lock") = None;
        *self.concepts.write().expect("concepts lock") = Arc::default();
        self.rebuild(source).await?;
        Ok(true)
    }

    /// Bring search's own title vectors up to date: hours on a catalog that
    /// has none, seconds after a nightly change, nothing when nothing moved.
    /// Works half the time at most and pauses while people search. The next
    /// [`refresh`](Self::refresh) picks the result up.
    pub async fn keep_up_vectors(self: &Arc<Self>) -> Result<usize> {
        if self.search_model_dir.is_none() {
            return Ok(0);
        }
        let now = load::generation(&self.pool).await?;
        if self.kept_up.lock().expect("kept up").as_ref() == Some(&now) {
            return Ok(0);
        }
        let space = Space::Search {
            table: vectors::TABLE.to_string(),
        };
        let Some(embedder) = self.encoder_async(space).await? else {
            return Ok(0);
        };
        let written = vectors::catch_up(&self.pool, embedder, None, |worked| {
            let searched = self.last_search.lock().expect("last search");
            let quiet = searched.map_or(Duration::ZERO, |t| {
                QUIET_AFTER_SEARCH.saturating_sub(t.elapsed())
            });
            worked.max(quiet)
        })
        .await?;
        *self.kept_up.lock().expect("kept up") = Some(now);
        release_freed_memory();
        Ok(written)
    }

    /// The encoder of a vector space, loaded on first use. Without the model
    /// files search still answers from words, tone and filters.
    fn encoder(&self, space: &Space) -> Option<Arc<Embedder>> {
        let (slot, dir) = match space {
            Space::Features => (&self.base_encoder, &self.model_dir),
            Space::Search { .. } => (&self.search_encoder, self.search_model_dir.as_ref()?),
        };
        let mut slot = slot.lock().expect("encoder lock");
        if let Encoder::Unloaded = *slot {
            *slot = match Embedder::load(dir) {
                Ok(e) => Encoder::Ready(Arc::new(e)),
                Err(e) => {
                    tracing::warn!("search cannot use the model in {dir:?}: {e}");
                    Encoder::Missing
                }
            };
        }
        match &*slot {
            Encoder::Ready(e) => Some(e.clone()),
            _ => None,
        }
    }

    async fn encoder_async(self: &Arc<Self>, space: Space) -> Result<Option<Arc<Embedder>>> {
        let me = self.clone();
        tokio::task::spawn_blocking(move || me.encoder(&space))
            .await
            .map_err(|e| Error::Embed(e.to_string()))
    }

    /// Load the index and the model now rather than on the first request.
    pub async fn warm(self: &Arc<Self>) -> Result<()> {
        // The model first: loading it briefly holds the weights twice, and
        // the index build then reuses that memory instead of adding to it.
        let space = self.source().await?.space;
        self.encoder_async(space).await?;
        tracing::info!("search encoder loaded (rss {} MB)", rss_mb());
        self.index().await?;
        Ok(())
    }

    fn embed(&self, space: &Space, soft: &str) -> Option<Arc<Vec<f32>>> {
        if let Some(v) = self.vectors.lock().expect("vector cache").get(soft) {
            return Some(v.clone());
        }
        let embedder = self.encoder(space)?;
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
        let t0 = Instant::now();
        *self.last_search.lock().expect("last search") = Some(t0);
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
        let mut parsed = parse::parse(&req.query, &ix.index, &ctx);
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
            let t1 = Instant::now();
            let space = &ix.source.space;
            // Search's own vectors read a whole description; the
            // recommender's do better on its opening alone.
            let hints = (parsed.descriptive && *space != Space::Features)
                .then(|| hints::read(&req.query, ix.now_year));
            let vec = if hints.is_some() {
                let words: Vec<&str> = req
                    .query
                    .split_whitespace()
                    .take(DESCRIPTION_WORDS)
                    .collect();
                me.embed(space, &words.join(" "))
            } else if parsed.soft.is_empty() {
                None
            } else {
                me.embed(space, &parsed.soft)
            };
            // Keywords are matched on the literal words ("heist" of "funny
            // heist"); a long description is not about any one keyword.
            let concepts = if parsed.descriptive || parsed.words.is_empty() {
                Vec::new()
            } else {
                let keywords = me.concepts.read().expect("concepts lock").clone();
                me.embed(space, &parsed.words)
                    .map(|v| keywords.nearest(&v))
                    .unwrap_or_default()
            };
            let evidence = Evidence {
                query_vec: vec.as_deref().map(Vec::as_slice),
                concepts,
                own_vectors: *space != Space::Features,
                hints,
            };
            let encode_ms = t1.elapsed().as_secs_f64() * 1000.0;
            let t2 = Instant::now();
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

/// Hand memory freed by a load or a long encoding run back to the system:
/// glibc otherwise keeps it, some 150 MB the container could use.
fn release_freed_memory() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    // SAFETY: malloc_trim takes no pointers and may be called at any time.
    unsafe {
        libc::malloc_trim(0);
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
