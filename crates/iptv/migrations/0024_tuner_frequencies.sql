-- Which antenna channels share a broadcast frequency, and whether that
-- frequency can be tuned whole (IPTV_TUNER_WHOLE, tuner/carrier.rs).
--
-- tuner_protected: numbers of the lineup's protected (DRM) entries. Nothing
-- else of them is stored. A frequency that carries one is never tuned whole.
--
-- tuner_frequencies: what a test, or use, of a frequency came to. 'whole' is
-- the only state in which it is used; 'protected' is final.
--
-- tuner_programmes: where the device found a channel, and its programme number
-- in the broadcast (from the broadcast's own channel table; NULL until then).
CREATE TABLE IF NOT EXISTS tuner_protected (
  device_id    TEXT NOT NULL REFERENCES tuner_devices(device_id) ON DELETE CASCADE,
  guide_number TEXT NOT NULL,
  PRIMARY KEY (device_id, guide_number)
);

CREATE TABLE IF NOT EXISTS tuner_frequencies (
  device_id  TEXT    NOT NULL REFERENCES tuner_devices(device_id) ON DELETE CASCADE,
  frequency  INTEGER NOT NULL,
  state      TEXT    NOT NULL
             CHECK (state IN ('whole','protected','refused','single','missing','no_table')),
  checked_at TEXT    NOT NULL,
  PRIMARY KEY (device_id, frequency)
);

CREATE TABLE IF NOT EXISTS tuner_programmes (
  stream_id INTEGER PRIMARY KEY,
  device_id TEXT    NOT NULL REFERENCES tuner_devices(device_id) ON DELETE CASCADE,
  frequency INTEGER NOT NULL,
  programme INTEGER
);
