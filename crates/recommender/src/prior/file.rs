//! The prior file: a versioned little-endian binary of item-level aggregates.
//!
//! ```text
//! "EEXPRIOR" | u32 version | u32 header bytes | header JSON
//! n_items   x (i64 tmdb_id, u32 n_ratings, f32 mean_rating)   ascending tmdb_id
//! n_vectors x  i64 tmdb_id                                    ascending
//! n_vectors x dim x f32
//! sha256 of everything above
//! ```
//!
//! It holds no user rows, no user ids and no timestamps, and the same input
//! and flags always produce the same bytes. The header names the dataset
//! (`--dataset`, else the input directory's name), so a renamed directory is
//! a different file with the same numbers in it.

use std::path::Path;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::io_err;
use super::movielens::{FileStats, Split};
use crate::{Error, Result};

/// A header float at nine decimals: short enough that its JSON text reads
/// back as the same f64, so a file and its re-read header are identical.
pub fn r9(x: f64) -> f64 {
    (x * 1e9).round() / 1e9
}

pub const MAGIC: &[u8; 8] = b"EEXPRIOR";
pub const VERSION: u32 = 1;

pub const LICENCE_NOTE: &str = "Derived from a GroupLens MovieLens dataset: non-commercial \
research use, and redistributing the data needs GroupLens' permission. These item-level \
aggregates stay on the owner's machines unless the owner decides otherwise.";

/// Which dataset a prior was built from, so its licence provenance is explicit.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Dataset {
    /// The owner's `--dataset` label, or the directory name (e.g. "ml-32m").
    pub name: String,
    pub ratings: FileStats,
    pub links: FileStats,
    /// The newest rating's Unix time: which release of the dataset this is.
    pub max_timestamp: i64,
    pub licence: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Method {
    pub name: String,
    pub dim: usize,
    pub iters: usize,
    /// Extra confidence of a liked title (and of a household positive at fold-in).
    pub alpha: f32,
    /// Extra confidence that a disliked title scores 0.
    pub neg_alpha: f32,
    /// A 2.5 to 3.5 star rating's share of `alpha`.
    pub mid_weight: f32,
    /// Regularization, scaled per row by (alpha * its ratings + rows on the other side).
    pub reg: f32,
    /// Training ratings a title needs before it gets a vector.
    pub min_count: u32,
    /// Pseudo-ratings pulling a title's mean toward the global mean.
    pub shrink: f32,
}

/// Counts only: how many users each slice held.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Users {
    pub train: u64,
    pub heldout: u64,
    pub heldout_sealed: u64,
    pub newhousehold: u64,
    pub calibration: u64,
}

/// Feature weights learned from the calibration users (never from held-out
/// or brand-new-household users): the household model's starting point.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Calibration {
    pub features: Vec<String>,
    /// Standardized-feature weights, liked vs disliked.
    pub weights: Vec<f64>,
    /// The public mean and spread each feature was standardized by; the
    /// household model standardizes its prior columns the same way, so the
    /// weights mean the same thing and a small household estimates nothing.
    pub mean: Vec<f64>,
    pub std: Vec<f64>,
    /// (quality, log count) weights for a household with nothing: a later
    /// liked title against a random one.
    pub day_one: [f64; 2],
    pub users: u64,
    pub rows: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Header {
    pub kind: String,
    pub dim: usize,
    pub n_items: usize,
    pub n_vectors: usize,
    pub dataset: Dataset,
    pub method: Method,
    pub split: Split,
    pub users: Users,
    pub train_ratings: u64,
    pub global_mean: f64,
    pub calibration: Option<Calibration>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Scalar {
    pub tmdb_id: i64,
    pub n_ratings: u32,
    pub mean_rating: f32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PriorFile {
    pub header: Header,
    /// Every title a training user rated, ascending tmdb_id.
    pub scalars: Vec<Scalar>,
    /// The titles with a vector, ascending tmdb_id.
    pub vec_ids: Vec<i64>,
    /// `vec_ids.len() * dim` factors.
    pub vectors: Vec<f32>,
}

impl PriorFile {
    pub fn to_bytes(&self) -> Vec<u8> {
        let header = serde_json::to_vec(&self.header).expect("header serializes");
        let mut out = Vec::with_capacity(
            48 + header.len()
                + self.scalars.len() * 16
                + self.vec_ids.len() * 8
                + self.vectors.len() * 4,
        );
        out.extend_from_slice(MAGIC);
        out.extend_from_slice(&VERSION.to_le_bytes());
        out.extend_from_slice(&(header.len() as u32).to_le_bytes());
        out.extend_from_slice(&header);
        for s in &self.scalars {
            out.extend_from_slice(&s.tmdb_id.to_le_bytes());
            out.extend_from_slice(&s.n_ratings.to_le_bytes());
            out.extend_from_slice(&s.mean_rating.to_le_bytes());
        }
        for id in &self.vec_ids {
            out.extend_from_slice(&id.to_le_bytes());
        }
        for v in &self.vectors {
            out.extend_from_slice(&v.to_le_bytes());
        }
        let digest = Sha256::digest(&out);
        out.extend_from_slice(&digest);
        out
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        let bad = |what: &str| Error::Invalid(format!("not a prior file: {what}"));
        if bytes.len() < 48 || &bytes[..8] != MAGIC {
            return Err(bad("missing EEXPRIOR magic"));
        }
        let (body, digest) = bytes.split_at(bytes.len() - 32);
        if Sha256::digest(body).as_slice() != digest {
            return Err(bad("checksum mismatch (truncated or edited)"));
        }
        let u32_at = |at: usize| u32::from_le_bytes(body[at..at + 4].try_into().unwrap());
        let version = u32_at(8);
        if version != VERSION {
            return Err(bad(&format!(
                "format version {version}, this binary reads {VERSION}"
            )));
        }
        let hlen = u32_at(12) as usize;
        let rest = body.get(16..).ok_or_else(|| bad("short header"))?;
        if rest.len() < hlen {
            return Err(bad("short header"));
        }
        let (hjson, mut rest) = rest.split_at(hlen);
        let header: Header =
            serde_json::from_slice(hjson).map_err(|e| bad(&format!("header: {e}")))?;
        let want = header.n_items * 16 + header.n_vectors * 8 + header.n_vectors * header.dim * 4;
        if rest.len() != want {
            return Err(bad("body length does not match the header"));
        }
        let mut take = |n: usize| {
            let (a, b) = rest.split_at(n);
            rest = b;
            a
        };
        let scalars = take(header.n_items * 16)
            .chunks_exact(16)
            .map(|c| Scalar {
                tmdb_id: i64::from_le_bytes(c[..8].try_into().unwrap()),
                n_ratings: u32::from_le_bytes(c[8..12].try_into().unwrap()),
                mean_rating: f32::from_le_bytes(c[12..].try_into().unwrap()),
            })
            .collect();
        let vec_ids = take(header.n_vectors * 8)
            .chunks_exact(8)
            .map(|c| i64::from_le_bytes(c.try_into().unwrap()))
            .collect();
        let vectors = take(header.n_vectors * header.dim * 4)
            .chunks_exact(4)
            .map(|c| f32::from_le_bytes(c.try_into().unwrap()))
            .collect();
        Ok(Self {
            header,
            scalars,
            vec_ids,
            vectors,
        })
    }

    pub fn write(&self, path: &Path) -> Result<()> {
        std::fs::write(path, self.to_bytes()).map_err(|e| io_err(path.display(), e))
    }

    pub fn read(path: &Path) -> Result<Self> {
        Self::from_bytes(&std::fs::read(path).map_err(|e| io_err(path.display(), e))?)
    }
}

/// The split manifest written beside a prior: the hash rule, the seed and
/// per-slice user counts. No user ids.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Manifest {
    pub dataset: String,
    pub split: Split,
    pub users: Users,
}

pub fn manifest_path(prior: &Path) -> std::path::PathBuf {
    let mut name = prior.file_name().unwrap_or_default().to_os_string();
    name.push(".split.json");
    prior.with_file_name(name)
}
