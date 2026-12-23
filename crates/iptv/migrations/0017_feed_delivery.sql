-- How evenly a channel's feed has delivered, so an early start it has earned
-- outlives a restart. No viewer or session, and days (since 1970, UTC), not
-- times. A row is dropped two weeks after the feed was last seen.
CREATE TABLE feed_delivery (
  stream_id       TEXT PRIMARY KEY,
  steady_ms       INTEGER NOT NULL,
  pause_ms        INTEGER NOT NULL DEFAULT 0,
  pause_until_day INTEGER NOT NULL DEFAULT 0,
  seen_day        INTEGER NOT NULL
) STRICT, WITHOUT ROWID;
