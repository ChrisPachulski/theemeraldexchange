-- Per-impression attribution, visibility and interleaving for the funnel.
--
-- rec_log.impression_id: the opaque id /score mints per response; every pick
--   of that response shares it, and an outcome event that carries it credits
--   exactly that row (NULL on rows logged before this migration, which keep
--   the last-touch (sub, kind, tmdb_id) rule).
-- rec_log.arm: which ranker produced the pick when a strip is interleaved
--   ('a' = the active model_config, 'b' = the challenger); NULL otherwise.
-- rec_log.seen_at: when the client reported the card became visible.
-- rec_outcomes.via_impression: 1 when the outcome was matched by impression
--   id, 0 when it fell back to last-touch.
-- model_config.challenger: an explicit opt-in second ranker to interleave
--   against the active one. Nothing in the service ever sets it; with no
--   challenger row the strip is served by the active config alone.

ALTER TABLE rec_log ADD COLUMN impression_id TEXT;
ALTER TABLE rec_log ADD COLUMN arm TEXT CHECK (arm IS NULL OR arm IN ('a', 'b'));
ALTER TABLE rec_log ADD COLUMN seen_at TEXT;

CREATE INDEX IF NOT EXISTS rec_log_by_impression
  ON rec_log(impression_id, tmdb_id) WHERE impression_id IS NOT NULL;

ALTER TABLE rec_outcomes ADD COLUMN via_impression INTEGER NOT NULL DEFAULT 0;

ALTER TABLE model_config ADD COLUMN challenger INTEGER NOT NULL DEFAULT 0;

CREATE UNIQUE INDEX IF NOT EXISTS model_config_challenger_one
  ON model_config(challenger) WHERE challenger = 1;
