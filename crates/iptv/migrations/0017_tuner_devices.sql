-- 0016_tuner_devices.sql — HDHomeRun-class network tuners as a second live source.
--
-- tuner_devices: one row per device (DeviceID from discover.json). `slot` is the
-- device's block in the reserved channel-id range and is never reassigned, so a
-- channel keeps its id across rescans, address changes and restarts:
--   stream_id = 9000000000000 + slot * 100000000 + major * 1000 + minor
-- which no Xtream id reaches and which gives every device its own source group
-- (stream_id / 100000000).
--
-- tuner_lineup: the device's unprotected lineup. Protected entries (DRM) are
-- never stored; only their count is kept on the device row. The enabled rows are
-- projected into `channels` with source = 'tuner', so every catalog and guide
-- read keeps working unchanged and a disabled channel is simply not listed.

CREATE TABLE IF NOT EXISTS tuner_devices (
  device_id         TEXT    PRIMARY KEY,
  slot              INTEGER NOT NULL UNIQUE,
  base_url          TEXT    NOT NULL,
  lineup_url        TEXT    NOT NULL,
  stream_authority  TEXT,
  tuner_count       INTEGER NOT NULL DEFAULT 1,
  name              TEXT,
  model             TEXT,
  firmware          TEXT,
  origin            TEXT    NOT NULL DEFAULT 'discovered'
                    CHECK (origin IN ('configured','discovered','manual')),
  skipped_protected INTEGER NOT NULL DEFAULT 0,
  skipped_invalid   INTEGER NOT NULL DEFAULT 0,
  last_seen         TEXT    NOT NULL,
  last_lineup_at    TEXT
);

CREATE TABLE IF NOT EXISTS tuner_lineup (
  stream_id    INTEGER PRIMARY KEY,
  device_id    TEXT    NOT NULL REFERENCES tuner_devices(device_id) ON DELETE CASCADE,
  guide_number TEXT    NOT NULL,
  name         TEXT    NOT NULL,
  url          TEXT    NOT NULL,
  video_codec  TEXT,
  audio_codec  TEXT,
  hd           INTEGER NOT NULL DEFAULT 0,
  atsc3        INTEGER NOT NULL DEFAULT 0,
  enabled      INTEGER NOT NULL DEFAULT 1,
  fetched_at   TEXT    NOT NULL,
  UNIQUE (device_id, guide_number)
);
CREATE INDEX IF NOT EXISTS tuner_lineup_guide ON tuner_lineup(guide_number);

ALTER TABLE channels ADD COLUMN source TEXT NOT NULL DEFAULT 'xtream';
ALTER TABLE channels ADD COLUMN guide_number TEXT;
ALTER TABLE channels ADD COLUMN video_codec TEXT;
ALTER TABLE channels ADD COLUMN audio_codec TEXT;
CREATE INDEX IF NOT EXISTS channels_source ON channels(source);
