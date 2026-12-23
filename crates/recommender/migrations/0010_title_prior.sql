-- 0011_title_prior.sql
-- The public-ratings prior (crates/recommender/src/prior.rs): item-level
-- aggregates learned from a MovieLens-format dataset the owner supplied and
-- built locally with `eex-recommender build-prior`, imported with
-- `eex-recommender load-prior`. No user rows ever land here. Both tables are
-- empty until the owner loads a prior, and only the `ranker_prior` recipe
-- reads them.

-- One row per title the public users rated: the scalar priors, and the
-- co-engagement vector (native-endian f32 x title_prior_meta.dim) when the
-- title had enough ratings to learn one, NULL otherwise.
CREATE TABLE IF NOT EXISTS title_prior (
  kind        TEXT    NOT NULL,
  tmdb_id     INTEGER NOT NULL,
  n_ratings   INTEGER NOT NULL,
  mean_rating REAL    NOT NULL,
  vector      BLOB,
  PRIMARY KEY (kind, tmdb_id)
) WITHOUT ROWID;

-- One row per kind with a loaded prior: where it came from (dataset name and
-- file hashes in header_json, for licence provenance) and how to read it.
CREATE TABLE IF NOT EXISTS title_prior_meta (
  kind        TEXT    NOT NULL PRIMARY KEY,
  dataset     TEXT    NOT NULL,
  dim         INTEGER NOT NULL,
  n_titles    INTEGER NOT NULL,
  n_vectors   INTEGER NOT NULL,
  header_json TEXT    NOT NULL,
  file_sha256 TEXT    NOT NULL,
  loaded_at   TEXT    NOT NULL
);
