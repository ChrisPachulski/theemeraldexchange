-- 0012_watch_history.sql
-- Titles members finished some time ago, sent by the gateway from media.db
-- (Emerald plays and the imported Plex plays). Only the Tonight row reads
-- them. They stay out of user_feedback because its 'watched' rows are
-- positives of /score: a household's old plays must not reshape the
-- suggestion strip it already has.
CREATE TABLE IF NOT EXISTS watch_history (
  sub     TEXT    NOT NULL,
  kind    TEXT    NOT NULL CHECK (kind IN ('movie','tv')),
  tmdb_id INTEGER NOT NULL,
  ts      TEXT    NOT NULL,
  PRIMARY KEY (sub, kind, tmdb_id)
) WITHOUT ROWID;
