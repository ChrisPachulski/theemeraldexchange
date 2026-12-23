//! Keyword vectors: the bridge from how people ask to how TMDB tags. The
//! lexicon covers the common tones by hand; this covers the long tail. Every
//! keyword used by enough titles is embedded once ("journalism", "greek
//! mythology", "submarine"); a request's soft text is then compared with all
//! of them, and the nearest keywords vouch for the titles that carry them.
//! "Reporters chasing a story" finds "journalist" without anyone listing it.
//!
//! Built at index load with the same encoder as the title vectors: a few
//! thousand short strings, tens of seconds on two threads. Names already
//! embedded are kept across index refreshes, so a refresh only pays for
//! keywords that are new. A production migration could persist them next to
//! `title_features`; nothing requires it.

use std::collections::HashMap;

use super::index::Index;
use crate::Result;
use crate::db::EMBED_DIM;
use crate::embed::Embedder;

/// Keywords on fewer titles than this are too thin to vouch for anything.
const MIN_TITLES: usize = 5;
/// Cosine below which a keyword is not about the request at all.
const MIN_COSINE: f32 = 0.5;
/// Cosine at which a keyword counts in full.
const FULL_COSINE: f32 = 0.8;
const NEAREST: usize = 8;

#[derive(Default)]
pub struct KeywordVectors {
    slots: Vec<u32>,
    /// Row-major unit vectors, one per entry of `slots`.
    vecs: Vec<f32>,
}

impl KeywordVectors {
    /// Embed every keyword of the index worth matching. `cache` maps keyword
    /// name to vector and is updated in place.
    pub fn build(
        ix: &Index,
        embedder: &Embedder,
        cache: &mut HashMap<String, Vec<f32>>,
    ) -> Result<Self> {
        let wanted: Vec<(u32, &str)> = ix
            .keyword_names()
            .filter(|&(slot, _)| ix.keyword_docs(slot).len() >= MIN_TITLES)
            .collect();
        let missing: Vec<String> = wanted
            .iter()
            .filter(|(_, name)| !cache.contains_key(*name))
            .map(|(_, name)| name.to_string())
            .collect();
        if !missing.is_empty() {
            let vecs = embedder.encode(&missing)?;
            cache.extend(missing.into_iter().zip(vecs));
        }
        let mut out = KeywordVectors::default();
        for (slot, name) in wanted {
            if let Some(v) = cache.get(name) {
                out.slots.push(slot);
                out.vecs.extend_from_slice(v);
            }
        }
        Ok(out)
    }

    pub fn len(&self) -> usize {
        self.slots.len()
    }

    pub fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }

    /// The keywords nearest `query` (unit length), each with a 0..1 weight.
    pub fn nearest(&self, query: &[f32]) -> Vec<(u32, f32)> {
        let mut hits: Vec<(u32, f32)> = self
            .vecs
            .chunks_exact(EMBED_DIM)
            .zip(&self.slots)
            .filter_map(|(v, &slot)| {
                let cos: f32 = v.iter().zip(query).map(|(a, b)| a * b).sum();
                (cos >= MIN_COSINE).then_some((slot, cos))
            })
            .collect();
        hits.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
        hits.truncate(NEAREST);
        for h in &mut hits {
            h.1 = ((h.1 - MIN_COSINE) / (FULL_COSINE - MIN_COSINE)).clamp(0.15, 1.0);
        }
        hits
    }
}
