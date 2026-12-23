-- When the first complete segment was listed: the closest engine-side moment
-- to a picture. first_segment_ms is only when its file was opened.
-- The rebuild also widens the outcome list: 'film' rows failed the old CHECK
-- and were dropped, and 'probe' is a launch repeated with the longer probe.
CREATE TABLE remux_runs_new (
  id                INTEGER PRIMARY KEY,
  ended_ms          INTEGER NOT NULL,
  lived_ms          INTEGER NOT NULL,
  first_segment_ms  INTEGER,
  segments          INTEGER NOT NULL DEFAULT 0,
  clock_warning     INTEGER NOT NULL DEFAULT 0,
  static_picture    INTEGER NOT NULL DEFAULT 0,
  resumed           INTEGER NOT NULL DEFAULT 0,
  retry_spawned     INTEGER NOT NULL DEFAULT 0,
  outcome           TEXT NOT NULL CHECK (outcome IN
    ('stop','eof','error','reencode','startup_timeout','stall','freeze','film','probe')),
  provider_sent     TEXT CHECK (provider_sent IN
    ('video','unreadable','refused','nothing')),
  http_status       INTEGER,
  first_listed_ms   INTEGER
) STRICT;
INSERT INTO remux_runs_new
  (id,ended_ms,lived_ms,first_segment_ms,segments,clock_warning,static_picture,
   resumed,retry_spawned,outcome,provider_sent,http_status)
  SELECT id,ended_ms,lived_ms,first_segment_ms,segments,clock_warning,static_picture,
   resumed,retry_spawned,outcome,provider_sent,http_status FROM remux_runs;
DROP TABLE remux_runs;
ALTER TABLE remux_runs_new RENAME TO remux_runs;
CREATE TRIGGER trim_remux_runs AFTER INSERT ON remux_runs BEGIN
  DELETE FROM remux_runs WHERE id <= NEW.id - 512 OR ended_ms < NEW.ended_ms - 604800000;
END;
