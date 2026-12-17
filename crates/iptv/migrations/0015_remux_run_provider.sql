-- What the provider sent to one ffmpeg launch, so a stall or a start without
-- video can be told apart from a refusal. Fixed labels, no message text.
-- NULL on rows written before this migration.
ALTER TABLE remux_runs ADD COLUMN provider_sent TEXT CHECK (provider_sent IN
  ('video','unreadable','refused','nothing'));
ALTER TABLE remux_runs ADD COLUMN http_status INTEGER;
