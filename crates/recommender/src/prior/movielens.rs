//! MovieLens-format input: `ratings.csv` (userId,movieId,rating,timestamp)
//! and `links.csv` (movieId,imdbId,tmdbId), read as streams, and the seeded
//! user split every command shares.

use std::collections::{BTreeMap, HashMap};
use std::io::{BufRead, BufReader};
use std::path::Path;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::io_err;
use crate::{Error, Result};

/// Half-star ratings as integers: 0.5 stars = 1 .. 5 stars = 10.
pub type Stars2 = u8;
/// Liked: 4 stars and up.
pub const LIKED: Stars2 = 8;
/// A household positive (owned / watched without complaint): 3 stars and up.
pub const POSITIVE: Stars2 = 6;
/// Disliked: 2 stars and down.
pub const DISLIKED: Stars2 = 4;

pub fn splitmix64(mut z: u64) -> u64 {
    z = z.wrapping_add(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// A unit-interval draw from 64 hashed bits.
pub fn unit(bits: u64) -> f64 {
    (bits >> 11) as f64 / (1u64 << 53) as f64
}

/// The user's position in [0, 1): the whole split rule.
pub fn user_unit(seed: u64, user: u32) -> f64 {
    unit(splitmix64(
        seed ^ u64::from(user).wrapping_mul(0x9E37_79B9_7F4A_7C15),
    ))
}

pub const SPLIT_RULE: &str = "u = (splitmix64(seed XOR userId * 0x9E3779B97F4A7C15) >> 11) / 2^53. \
u < newhousehold: brand-new-household slice. newhousehold <= u < newhousehold + heldout: held-out \
slice, whose last sealed_fraction (by u) is reserved for the grader. The next calibration share \
fits five feature weights and never trains vectors. Every other user trains.";

/// The user split: a hash rule and a seed, never user data.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Split {
    pub rule: String,
    pub seed: u64,
    pub newhousehold: f64,
    pub heldout: f64,
    pub calibration: f64,
    pub sealed_fraction: f64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Slice {
    NewHousehold,
    /// `sealed`: in the held-out tail reserved for the grader.
    Heldout {
        sealed: bool,
    },
    Calibration,
    Train,
}

impl Split {
    pub fn new(seed: u64, newhousehold: f64, heldout: f64, calibration: f64, sealed: f64) -> Self {
        Self {
            rule: SPLIT_RULE.into(),
            seed,
            newhousehold,
            heldout,
            calibration,
            sealed_fraction: sealed,
        }
    }

    pub fn validate(&self) -> Result<()> {
        let unit = |x: f64| (0.0..=1.0).contains(&x);
        if ![
            self.newhousehold,
            self.heldout,
            self.calibration,
            self.sealed_fraction,
        ]
        .into_iter()
        .all(unit)
            || self.newhousehold + self.heldout + self.calibration >= 1.0
        {
            return Err(Error::Invalid(
                "split fractions must lie in [0, 1] and leave users to train on".into(),
            ));
        }
        Ok(())
    }

    pub fn slice(&self, user: u32) -> Slice {
        let u = user_unit(self.seed, user);
        let held_end = self.newhousehold + self.heldout;
        if u < self.newhousehold {
            Slice::NewHousehold
        } else if u < held_end {
            Slice::Heldout {
                sealed: u >= held_end - self.sealed_fraction * self.heldout,
            }
        } else if u < held_end + self.calibration {
            Slice::Calibration
        } else {
            Slice::Train
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Rating {
    pub user: u32,
    pub movie: u32,
    pub stars2: Stars2,
    pub ts: i64,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct FileStats {
    pub rows: u64,
    pub sha256: String,
}

fn hex(d: &[u8]) -> String {
    d.iter().map(|b| format!("{b:02x}")).collect()
}

fn field<'a>(it: &mut impl Iterator<Item = &'a [u8]>) -> Option<&'a str> {
    std::str::from_utf8(it.next()?).ok().map(str::trim)
}

/// Each data line of a CSV; the header (a first
/// line whose first field is not a number) and blank lines are skipped.
fn each_line(path: &Path, mut f: impl FnMut(u64, &[u8]) -> Result<()>) -> Result<FileStats> {
    let file = std::fs::File::open(path).map_err(|e| io_err(path.display(), e))?;
    let mut rd = BufReader::with_capacity(1 << 20, file);
    let mut hasher = Sha256::new();
    let mut line = Vec::with_capacity(128);
    let (mut n, mut rows) = (0u64, 0u64);
    loop {
        line.clear();
        if rd
            .read_until(b'\n', &mut line)
            .map_err(|e| io_err(path.display(), e))?
            == 0
        {
            break;
        }
        hasher.update(&line);
        n += 1;
        let body = line.trim_ascii();
        if body.is_empty() || (n == 1 && !body[0].is_ascii_digit()) {
            continue;
        }
        rows += 1;
        f(n, body)?;
    }
    Ok(FileStats {
        rows,
        sha256: hex(&hasher.finalize()),
    })
}

/// Stream ratings.csv through `f`. A malformed line is an error naming it.
pub fn read_ratings(path: &Path, mut f: impl FnMut(Rating)) -> Result<FileStats> {
    each_line(path, |n, line| {
        let it = &mut line.split(|b| *b == b',');
        let bad = || Error::Invalid(format!("{}: line {n} is not a rating", path.display()));
        let user = field(it).and_then(|s| s.parse().ok()).ok_or_else(bad)?;
        let movie = field(it).and_then(|s| s.parse().ok()).ok_or_else(bad)?;
        let stars: f32 = field(it).and_then(|s| s.parse().ok()).ok_or_else(bad)?;
        let ts = field(it).and_then(|s| s.parse().ok()).ok_or_else(bad)?;
        if !(0.0..=5.0).contains(&stars) {
            return Err(bad());
        }
        f(Rating {
            user,
            movie,
            stars2: (stars * 2.0).round() as Stars2,
            ts,
        });
        Ok(())
    })
}

/// links.csv as movieId -> tmdbId; rows without a tmdbId are skipped.
pub fn read_links(path: &Path) -> Result<(HashMap<u32, i64>, FileStats)> {
    let mut map = HashMap::new();
    let stats = each_line(path, |n, line| {
        let it = &mut line.split(|b| *b == b',');
        let bad = || Error::Invalid(format!("{}: line {n} is not a link", path.display()));
        let movie: u32 = field(it).and_then(|s| s.parse().ok()).ok_or_else(bad)?;
        let _imdb = it.next();
        if let Some(tmdb) = field(it).filter(|s| !s.is_empty()) {
            map.insert(movie, tmdb.parse::<i64>().map_err(|_| bad())?);
        }
        Ok(())
    })?;
    Ok((map, stats))
}

/// One judgment of an evaluation user, by TMDB id.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Event {
    pub ts: i64,
    pub tmdb: i64,
    pub stars2: Stars2,
}

/// Evaluation users' histories, each in time order, keyed (and so iterated)
/// by user id.
pub type Histories = BTreeMap<u32, Vec<Event>>;

pub fn sort_histories(h: &mut Histories) {
    for v in h.values_mut() {
        v.sort_by_key(|e| (e.ts, e.tmdb));
    }
}

/// The share of a history, by time, that stands in for "the household so far".
pub const EARLY_SHARE: f64 = 0.8;

/// (early, late) of a time-ordered history.
pub fn time_split(events: &[Event]) -> (&[Event], &[Event]) {
    events.split_at((events.len() as f64 * EARLY_SHARE).floor() as usize)
}
