-- Nightly subtitle preparation (src/subtitle_prep.rs). The transcoder reads,
-- checks and caches every subtitle track of a file; media-core decides which
-- file is next and remembers the outcome here.
--
-- media_subtitle_prep: one row per episode or movie file already prepared.
--   rule              PREP_RULE the row was prepared under; a bump prepares
--                     every file once more.
--   size_bytes, mtime the file as prepared; a mismatch with media_files marks
--                     the row stale.
--   sidecars          fingerprint of the subtitle files beside the video, so a
--                     file added next to an unchanged video is picked up.
--   generation        none    a usable track exists, nothing to generate
--                     pending no usable track; transcribe the audio
--                     done    transcribed
--                     failed  transcription was tried and gave nothing usable;
--                             not retried until the file changes
--   offered           tracks a viewer can choose.
--   tracks_json       the transcoder's summary, one entry per track with its
--                     source, language, cue count and sync verdict (no text).
--   error             why preparation failed; not retried until the file or
--                     the rule changes.
CREATE TABLE media_subtitle_prep (
  file_id INTEGER PRIMARY KEY REFERENCES media_files(id) ON DELETE CASCADE,
  rule INTEGER NOT NULL,
  size_bytes INTEGER NOT NULL,
  mtime TEXT NOT NULL,
  sidecars TEXT NOT NULL,
  generation TEXT NOT NULL,
  offered INTEGER NOT NULL,
  tracks_json TEXT NOT NULL,
  seconds REAL NOT NULL,
  error TEXT,
  prepared_at TEXT NOT NULL
);

CREATE INDEX idx_media_subtitle_prep_generation ON media_subtitle_prep(generation);
