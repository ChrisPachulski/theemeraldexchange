-- Duplicate-episode gate (src/dup_gate.rs). A mislabelled release (a copy of
-- S12E02 posted as S05E02) passes every name check Sonarr can make; the first
-- place its content can be compared is here, after the scanner indexed it.
--
-- media_fingerprints: one row per episode file the gate has looked at.
--   rule              FINGERPRINT_RULE the row was computed under; a bump
--                     re-fingerprints every file once.
--   size_bytes, mtime the file as fingerprinted; a mismatch with media_files
--                     marks the row stale and the next pass redoes it.
--   start_a_ms, fp_a  first window: start offset and the hashed words (one
--                     little-endian u32 per 93 ms hop); NULL fp = silent.
--   start_b_ms, fp_b  second window, same shape.
--   error             why no fingerprint exists (too short, decode failed);
--                     NULL on success. A failed row is not retried until the
--                     file changes or the rule is bumped.
--
-- episode_duplicate_flags: one row per pair of distinct files of one show
-- whose audio matched in both windows. A flag is evidence for a person to
-- read; nothing removes or unlinks a file because of it. Re-fingerprinting
-- either file drops its flags first, so a replaced file is judged anew.
CREATE TABLE media_fingerprints (
  file_id INTEGER PRIMARY KEY REFERENCES media_files(id) ON DELETE CASCADE,
  rule INTEGER NOT NULL,
  size_bytes INTEGER NOT NULL,
  mtime TEXT NOT NULL,
  start_a_ms INTEGER,
  fp_a BLOB,
  start_b_ms INTEGER,
  fp_b BLOB,
  error TEXT,
  computed_at TEXT NOT NULL
);

CREATE TABLE episode_duplicate_flags (
  file_id INTEGER NOT NULL REFERENCES media_files(id) ON DELETE CASCADE,
  other_file_id INTEGER NOT NULL REFERENCES media_files(id) ON DELETE CASCADE,
  show_id INTEGER NOT NULL REFERENCES shows(id) ON DELETE CASCADE,
  rule INTEGER NOT NULL,
  ber_a REAL NOT NULL,
  ber_b REAL NOT NULL,
  offset_ms INTEGER NOT NULL,
  detected_at TEXT NOT NULL,
  PRIMARY KEY (file_id, other_file_id),
  CHECK (file_id < other_file_id)
);

CREATE INDEX idx_episode_duplicate_flags_other ON episode_duplicate_flags(other_file_id);
CREATE INDEX idx_episode_duplicate_flags_show ON episode_duplicate_flags(show_id);
