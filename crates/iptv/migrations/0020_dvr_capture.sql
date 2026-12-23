-- DVR: crash-safe capture, padding and series links on a recording.
--
-- A recording is now a directory of numbered part files (one per ffmpeg
-- attempt, never reopened) with an fsync'd journal, so file_path may name a
-- directory. The coverage columns say what actually reached the disk:
-- captured/gap seconds over the programme window, bytes, and the intervals and
-- gaps as JSON. start_utc/stop_utc stay the hard programme time; the pads and
-- the live-event extension are extra time around it that yields to a
-- higher-priority recording when tuners are short. Rows scheduled before this
-- migration keep no padding (0), as they were recorded. All ADD COLUMN.
ALTER TABLE dvr_recordings ADD COLUMN pad_start_secs INTEGER NOT NULL DEFAULT 0;
ALTER TABLE dvr_recordings ADD COLUMN pad_stop_secs INTEGER NOT NULL DEFAULT 0;
ALTER TABLE dvr_recordings ADD COLUMN extend_secs INTEGER NOT NULL DEFAULT 0;
ALTER TABLE dvr_recordings ADD COLUMN priority INTEGER NOT NULL DEFAULT 0;
ALTER TABLE dvr_recordings ADD COLUMN protected INTEGER NOT NULL DEFAULT 0;

-- The series rule that scheduled it (dvr_rules.id; NULL for a one-off) and the
-- programme it follows. EPG rows are deleted and re-inserted on every sync, so
-- the programme is identified by value, never by a foreign key.
ALTER TABLE dvr_recordings ADD COLUMN rule_id TEXT;
ALTER TABLE dvr_recordings ADD COLUMN program_key TEXT;
ALTER TABLE dvr_recordings ADD COLUMN epg_channel_id TEXT;
ALTER TABLE dvr_recordings ADD COLUMN series_key TEXT;
ALTER TABLE dvr_recordings ADD COLUMN program_id TEXT;
ALTER TABLE dvr_recordings ADD COLUMN sub_title TEXT;
ALTER TABLE dvr_recordings ADD COLUMN season INTEGER;
ALTER TABLE dvr_recordings ADD COLUMN episode INTEGER;
ALTER TABLE dvr_recordings ADD COLUMN original_air_date TEXT;
ALTER TABLE dvr_recordings ADD COLUMN is_live INTEGER NOT NULL DEFAULT 0;

ALTER TABLE dvr_recordings ADD COLUMN captured_secs REAL;
ALTER TABLE dvr_recordings ADD COLUMN gap_secs REAL;
ALTER TABLE dvr_recordings ADD COLUMN bytes INTEGER;
ALTER TABLE dvr_recordings ADD COLUMN partial INTEGER NOT NULL DEFAULT 0;
ALTER TABLE dvr_recordings ADD COLUMN coverage_json TEXT;

CREATE INDEX IF NOT EXISTS dvr_by_rule ON dvr_recordings(rule_id);
