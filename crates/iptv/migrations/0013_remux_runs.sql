-- Local playback diagnostics. No channel, viewer, session, URL, picture,
-- audio or arbitrary message column. One bounded summary per exited child.
CREATE TABLE remux_runs (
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
    ('stop','eof','error','reencode','startup_timeout','stall','freeze'))
) STRICT;

-- Prune with the insert, including on the first launch after a long idle.
CREATE TRIGGER trim_remux_runs AFTER INSERT ON remux_runs BEGIN
  DELETE FROM remux_runs WHERE id <= NEW.id - 512 OR ended_ms < NEW.ended_ms - 604800000;
END;
