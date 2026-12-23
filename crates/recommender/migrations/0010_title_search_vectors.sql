-- 0010_title_search_vectors.sql
-- The vectors plain-language search compares a request with. They are
-- separate from title_features, whose vectors belong to the recommender:
-- another model, another text (year, genres and keywords included), and only
-- filled where search is switched on.
--
-- part        0 is the vector of the catalog's own text. Other numbers are
--             free for further texts about the same title.
-- model       model, revision and text recipe. Rows of another model than the
--             running one count as missing and are replaced.
-- text_hash   of the text the vector was made from: a title whose text still
--             hashes to this needs no work.
-- embedding   384 int8 values; times scale gives the unit vector.

CREATE TABLE IF NOT EXISTS title_search_vectors (
  tmdb_id     INTEGER NOT NULL,
  kind        TEXT    NOT NULL,
  part        INTEGER NOT NULL DEFAULT 0,
  model       TEXT    NOT NULL,
  text_hash   INTEGER NOT NULL,
  scale       REAL    NOT NULL,
  embedding   BLOB    NOT NULL,
  computed_at TEXT    NOT NULL,
  PRIMARY KEY (tmdb_id, kind, part)
);
