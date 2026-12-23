-- Skip-marker detection (src/marker_detect.rs, src/marker_pass.rs).
--
-- 1. media_markers is rebuilt (SQLite cannot alter a CHECK) so that
--    marker_type also allows 'recap', and gains start_ms / end_ms so an edge
--    keeps its sub-second position. Every existing row is carried over with
--    start_ms = start_secs * 1000 (and the same for the end). The columns are
--    nullable so a writer that predates them still inserts; readers fall back
--    to the whole seconds. start_secs / end_secs stay: older clients read them.
CREATE TABLE media_markers_v2 (
  media_kind  TEXT NOT NULL CHECK (media_kind IN ('movie','episode')),
  media_id    INTEGER NOT NULL,
  marker_type TEXT NOT NULL CHECK (marker_type IN ('intro','credits','recap')),
  start_secs  INTEGER NOT NULL,
  end_secs    INTEGER NOT NULL,
  source      TEXT NOT NULL DEFAULT 'manual',
  updated_at  TEXT NOT NULL,
  start_ms    INTEGER,
  end_ms      INTEGER,
  PRIMARY KEY (media_kind, media_id, marker_type)
);

INSERT INTO media_markers_v2
  (media_kind, media_id, marker_type, start_secs, end_secs, source, updated_at, start_ms, end_ms)
SELECT media_kind, media_id, marker_type, start_secs, end_secs, source, updated_at,
       start_secs * 1000, end_secs * 1000
FROM media_markers;

DROP TABLE media_markers;
ALTER TABLE media_markers_v2 RENAME TO media_markers;
CREATE INDEX media_markers_by_item ON media_markers(media_kind, media_id);

-- 2. marker_fingerprints: one row per episode file the detector has decoded.
--   rule              marker_detect::FINGERPRINT_RULE the row was computed
--                     under; a bump re-fingerprints every file once.
--   size_bytes, mtime the file as fingerprinted; a mismatch with media_files
--                     marks the row stale and the next pass redoes it.
--   duration_ms       running time of the audio as decoded.
--   head_fp           hashed words of the opening region from 0 ms: one
--                     little-endian u16 per 46 ms.
--   tail_start_ms, tail_fp  the closing region, same shape.
--   head_silence, tail_silence  silent stretches of each region as pairs of
--                     little-endian u32 (first word, word count).
--   body_fp           every 4th word of the whole file (one per 186 ms), for
--                     the recap search; NULL when the file was decoded with
--                     the recap pass off.
--   error             why no fingerprint exists (too short, decode failed);
--                     NULL on success. Not retried until the file changes or
--                     the rule is bumped.
CREATE TABLE marker_fingerprints (
  file_id INTEGER PRIMARY KEY REFERENCES media_files(id) ON DELETE CASCADE,
  rule INTEGER NOT NULL,
  size_bytes INTEGER NOT NULL,
  mtime TEXT NOT NULL,
  duration_ms INTEGER,
  head_fp BLOB,
  head_silence BLOB,
  tail_start_ms INTEGER,
  tail_fp BLOB,
  tail_silence BLOB,
  body_fp BLOB,
  error TEXT,
  computed_at TEXT NOT NULL
);

-- 3. marker_detections: what the detector concluded for each file and marker
-- type, whether or not it wrote a marker, so coverage and the reasons for
-- staying quiet can be reported.
--   outcome     'detected' (a span above the confidence threshold) or 'quiet'.
--   reason      for 'quiet': why (no_shared_audio, too_few_partners,
--               low_confidence, ...); for 'detected': NULL, or
--               'kept_manual' / 'kept_imported' when a person's marker was
--               left in place and nothing was written.
--   start_ms, end_ms, confidence   the span found, also when it fell under
--               the threshold.
--   supporters, partners   episodes that shared the span / episodes compared.
CREATE TABLE marker_detections (
  file_id INTEGER NOT NULL REFERENCES media_files(id) ON DELETE CASCADE,
  marker_type TEXT NOT NULL CHECK (marker_type IN ('intro','credits','recap')),
  rule INTEGER NOT NULL,
  outcome TEXT NOT NULL CHECK (outcome IN ('detected','quiet')),
  reason TEXT,
  start_ms INTEGER,
  end_ms INTEGER,
  confidence REAL,
  supporters INTEGER NOT NULL DEFAULT 0,
  partners INTEGER NOT NULL DEFAULT 0,
  judged_at TEXT NOT NULL,
  PRIMARY KEY (file_id, marker_type)
);
