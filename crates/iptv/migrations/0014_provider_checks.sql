-- Failed provider account checks, kept after the container's logs are gone.
-- Fixed labels and numbers only: no URL, credential, channel, viewer or body.
CREATE TABLE provider_checks (
  id             INTEGER PRIMARY KEY,
  at_ms          INTEGER NOT NULL,
  took_ms        INTEGER NOT NULL,
  cause          TEXT NOT NULL CHECK (cause IN
    ('http','timeout','connect','redirect')),
  http_status    INTEGER,
  retry_after_s  INTEGER,
  -- 1 when playback was tried anyway, 0 when the viewer was refused.
  tried          INTEGER NOT NULL
) STRICT;

-- Prune with the insert, as remux_runs does: 512 rows, 30 days.
CREATE TRIGGER trim_provider_checks AFTER INSERT ON provider_checks BEGIN
  DELETE FROM provider_checks WHERE id <= NEW.id - 512 OR at_ms < NEW.at_ms - 2592000000;
END;
