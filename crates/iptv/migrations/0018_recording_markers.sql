-- Skip markers for DVR recordings (ad breaks found by src/ad_detect.rs, and
-- manual corrections). Marks only: the recording file is never cut or altered.
--
-- Many rows per recording (one per ad break). Times are milliseconds from the
-- first timestamp in the file (ffprobe's start_time), which is where a player
-- puts zero.
CREATE TABLE IF NOT EXISTS recording_markers (
  id           INTEGER PRIMARY KEY AUTOINCREMENT,
  recording_id TEXT NOT NULL REFERENCES dvr_recordings(id) ON DELETE CASCADE,
  marker_type  TEXT NOT NULL CHECK (marker_type IN ('ad','intro','credits','recap')),
  start_ms     INTEGER NOT NULL CHECK (start_ms >= 0),
  end_ms       INTEGER NOT NULL,
  confidence   REAL NOT NULL DEFAULT 1.0 CHECK (confidence >= 0.0 AND confidence <= 1.0),
  -- 'detected' rows belong to the detector and are replaced on re-analysis;
  -- 'manual' rows are an admin's and the detector never touches them.
  source       TEXT NOT NULL DEFAULT 'detected' CHECK (source IN ('detected','manual','imported')),
  -- 1: an admin removed a detected marker. The row stays as a tombstone so a
  -- later analysis does not mark the same stretch again; never returned.
  suppressed   INTEGER NOT NULL DEFAULT 0 CHECK (suppressed IN (0,1)),
  rule_version INTEGER,
  updated_at   TEXT NOT NULL,
  CHECK (end_ms > start_ms)
);

CREATE INDEX IF NOT EXISTS recording_markers_by_recording
  ON recording_markers(recording_id, start_ms);

-- One row per analysed recording: what the detector concluded. A finished
-- recording with no row for the current rule version is analysed (on finish
-- and by the boot catch-up); an 'error' row is not retried until the rule
-- version changes.
CREATE TABLE IF NOT EXISTS recording_ad_state (
  recording_id TEXT PRIMARY KEY REFERENCES dvr_recordings(id) ON DELETE CASCADE,
  -- done: markers written. quiet: analysed, nothing sure enough to mark
  -- (reason says why). error: could not analyse (reason is the error).
  status       TEXT NOT NULL CHECK (status IN ('done','quiet','error')),
  reason       TEXT,
  rule_version INTEGER NOT NULL,
  markers      INTEGER NOT NULL DEFAULT 0,
  duration_ms  INTEGER,
  cpu_secs     REAL,
  wall_secs    REAL,
  -- Candidate breaks with their evidence (JSON), written or not, for tuning.
  detail       TEXT,
  analysed_at  TEXT NOT NULL
);

-- Audio fingerprints of the spots inside accepted ad breaks. A later
-- recording whose audio matches one (from a different recording) has strong
-- evidence that the stretch is an ad. `words` is little-endian u32 per 93 ms.
CREATE TABLE IF NOT EXISTS ad_audio_prints (
  id                INTEGER PRIMARY KEY AUTOINCREMENT,
  recording_id      TEXT NOT NULL,
  channel_stream_id INTEGER,
  start_ms          INTEGER NOT NULL,
  duration_ms       INTEGER NOT NULL,
  words             BLOB NOT NULL,
  -- Distinct later recordings this audio was heard in again.
  seen_count        INTEGER NOT NULL DEFAULT 0,
  first_seen        TEXT NOT NULL,
  last_seen         TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS ad_audio_prints_by_last_seen ON ad_audio_prints(last_seen);
CREATE INDEX IF NOT EXISTS ad_audio_prints_by_recording ON ad_audio_prints(recording_id);
