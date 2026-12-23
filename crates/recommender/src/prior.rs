//! The public-ratings prior: item vectors and popularity / quality scalars
//! learned from a MovieLens-format dataset the owner supplies locally, so a
//! household of one can borrow what many public users did together.
//!
//! * [`build`] (`eex-recommender build-prior`) streams ratings.csv, splits the
//!   users by a seeded hash, factorizes the training users' co-engagement and
//!   writes one file of item-level aggregates (no user rows).
//! * [`eval`] (`eex-recommender prior-eval`) scores that file on the users the
//!   build never saw.
//! * [`store`] (`eex-recommender load-prior`) imports it into exchange.db
//!   (migration 0011), where the `ranker_prior` recipe reads it.
//!
//! Nothing here runs unless the owner builds and loads a prior, and nothing
//! reads one unless the owner makes `ranker_prior` the active recipe.

pub mod build;
pub mod calib;
pub mod eval;
pub mod file;
pub mod index;
pub mod logit;
pub mod movielens;
pub mod store;

#[cfg(test)]
pub(crate) mod tests;

/// `--flag value` pairs and bare flags, in the crate's hand-rolled CLI style.
pub(crate) struct Args<'a> {
    rest: &'a [String],
    bare: &'static [&'static str],
}

impl<'a> Args<'a> {
    pub(crate) fn new(rest: &'a [String], bare: &'static [&'static str]) -> Self {
        Self { rest, bare }
    }

    /// Every (flag, value); a bare flag's value is None.
    pub(crate) fn pairs(&self) -> crate::Result<Vec<(&'a str, Option<&'a str>)>> {
        let mut out = Vec::new();
        let mut it = self.rest.iter();
        while let Some(flag) = it.next() {
            if !flag.starts_with("--") {
                return Err(crate::Error::Invalid(format!(
                    "unexpected argument {flag:?}"
                )));
            }
            if self.bare.contains(&flag.as_str()) {
                out.push((flag.as_str(), None));
            } else {
                let v = it
                    .next()
                    .ok_or_else(|| crate::Error::Invalid(format!("{flag} needs a value")))?;
                out.push((flag.as_str(), Some(v.as_str())));
            }
        }
        Ok(out)
    }
}

pub(crate) fn parse<T: std::str::FromStr>(flag: &str, v: Option<&str>) -> crate::Result<T> {
    v.and_then(|v| v.parse().ok())
        .ok_or_else(|| crate::Error::Invalid(format!("{flag}: bad value {v:?}")))
}

pub(crate) fn io_err(what: impl std::fmt::Display, e: impl std::fmt::Display) -> crate::Error {
    crate::Error::Invalid(format!("{what}: {e}"))
}

/// A rayon pool capped at `threads` (the NAS shares its cores).
pub(crate) fn thread_pool(threads: usize) -> crate::Result<rayon::ThreadPool> {
    rayon::ThreadPoolBuilder::new()
        .num_threads(threads.max(1))
        .thread_name(|i| format!("prior-{i}"))
        .build()
        .map_err(|e| io_err("thread pool", e))
}

/// The default worker count: every core up to four.
pub(crate) fn default_threads() -> usize {
    std::thread::available_parallelism()
        .map_or(1, |n| n.get())
        .min(4)
}
