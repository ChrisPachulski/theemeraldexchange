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
const MIN_TITLES: usize = 8;
/// Cosine below which a keyword is not about the request at all.
const MIN_COSINE: f32 = 0.5;
/// Cosine at which a keyword counts in full.
const FULL_COSINE: f32 = 0.8;
const NEAREST: usize = 8;

/// A keyword's unit vector scaled to fill i8, with the factor that undoes
/// it: a quarter of the f32 size, and ranking keywords needs no more.
pub type Quantized = (Vec<i8>, f32);

fn quantize(v: &[f32]) -> Quantized {
    let max = v.iter().fold(0f32, |m, x| m.max(x.abs()));
    if max == 0.0 || !max.is_finite() {
        return (vec![0; v.len()], 0.0);
    }
    let k = 127.0 / max;
    (v.iter().map(|x| (x * k).round() as i8).collect(), 1.0 / k)
}

const CACHE_MAGIC: &[u8; 8] = b"EEXKWV01";
/// The cache file inside the search cache directory.
pub const CACHE_FILE: &str = "search-keyword-vectors.bin";

/// Read the keyword vectors a previous run saved. Anything unexpected (no
/// file, another model, a torn write) is an empty cache: it only costs the
/// encoding again.
pub fn load_cache(path: &std::path::Path, model: &str) -> HashMap<String, Quantized> {
    let mut out = HashMap::new();
    let Ok(bytes) = std::fs::read(path) else {
        return out;
    };
    let mut at = 0usize;
    let mut take = |n: usize| -> Option<&[u8]> {
        let slice = bytes.get(at..at.checked_add(n)?)?;
        at += n;
        Some(slice)
    };
    let mut read = || -> Option<()> {
        if take(8)? != CACHE_MAGIC {
            return None;
        }
        let n = u32::from_le_bytes(take(4)?.try_into().ok()?) as usize;
        if take(n)? != model.as_bytes() {
            return None;
        }
        let count = u32::from_le_bytes(take(4)?.try_into().ok()?);
        for _ in 0..count {
            let n = u32::from_le_bytes(take(4)?.try_into().ok()?) as usize;
            let name = std::str::from_utf8(take(n)?).ok()?.to_string();
            let scale = f32::from_le_bytes(take(4)?.try_into().ok()?);
            let v: Vec<i8> = take(EMBED_DIM)?.iter().map(|&b| b as i8).collect();
            out.insert(name, (v, scale));
        }
        Some(())
    };
    if read().is_none() {
        out.clear();
    }
    out
}

/// Write the cache whole, to a temporary file renamed into place, so a
/// crash leaves the old file or the new one.
pub fn save_cache(
    path: &std::path::Path,
    model: &str,
    cache: &HashMap<String, Quantized>,
) -> std::io::Result<()> {
    let mut bytes = Vec::with_capacity(cache.len() * (EMBED_DIM + 32));
    bytes.extend_from_slice(CACHE_MAGIC);
    bytes.extend_from_slice(&(model.len() as u32).to_le_bytes());
    bytes.extend_from_slice(model.as_bytes());
    bytes.extend_from_slice(&(cache.len() as u32).to_le_bytes());
    for (name, (v, scale)) in cache {
        bytes.extend_from_slice(&(name.len() as u32).to_le_bytes());
        bytes.extend_from_slice(name.as_bytes());
        bytes.extend_from_slice(&scale.to_le_bytes());
        bytes.extend(v.iter().map(|&x| x as u8));
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("bin.tmp");
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(tmp, path)
}

#[derive(Default)]
pub struct KeywordVectors {
    slots: Vec<u32>,
    /// Row-major quantised vectors, one per entry of `slots`.
    vecs: Vec<i8>,
    scales: Vec<f32>,
}

impl KeywordVectors {
    /// Embed every keyword of the index worth matching. `cache` maps keyword
    /// name to vector and is updated in place.
    pub fn build(
        ix: &Index,
        embedder: &Embedder,
        cache: &mut HashMap<String, Quantized>,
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
        // In modest batches, so the encoder's output never piles up.
        for chunk in missing.chunks(512) {
            let vecs = embedder.encode(chunk)?;
            cache.extend(chunk.iter().cloned().zip(vecs.iter().map(|v| quantize(v))));
        }
        let mut out = KeywordVectors::default();
        for (slot, name) in wanted {
            if let Some((v, scale)) = cache.get(name) {
                out.slots.push(slot);
                out.vecs.extend_from_slice(v);
                out.scales.push(*scale);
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
            .zip(self.slots.iter().zip(&self.scales))
            .filter_map(|(v, (&slot, &scale))| {
                let dot: f32 = v.iter().zip(query).map(|(&a, b)| f32::from(a) * b).sum();
                let cos = dot * scale;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_round_trips_and_rejects_another_model() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join(CACHE_FILE);
        let mut cache: HashMap<String, Quantized> = HashMap::new();
        cache.insert("heist".into(), (vec![7i8; EMBED_DIM], 0.01));
        cache.insert("time travel".into(), (vec![-3i8; EMBED_DIM], 0.02));
        save_cache(&path, "model@rev", &cache).unwrap();
        assert_eq!(load_cache(&path, "model@rev"), cache);
        // Vectors of another model are not this model's vectors.
        assert!(load_cache(&path, "other@rev").is_empty());
        // A torn file is an empty cache, not an error.
        let bytes = std::fs::read(&path).unwrap();
        std::fs::write(&path, &bytes[..bytes.len() - 10]).unwrap();
        assert!(load_cache(&path, "model@rev").is_empty());
        assert!(load_cache(&dir.path().join("absent"), "model@rev").is_empty());
    }
}
