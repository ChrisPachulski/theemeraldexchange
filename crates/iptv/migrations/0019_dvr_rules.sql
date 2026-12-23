-- Series recording rules and the episode metadata they match on.
--
-- The XMLTV parser used to keep only title/description. Rules need to tell
-- episodes apart, so a guide row now also keeps the sub-title, season/episode
-- (xmltv_ns or an onscreen "S02E05"), the <new/>, <previously-shown> and
-- <live/> flags, the categories ('|'-joined), the feed's programme and series
-- ids (dd_progid) and the original air date. All nullable ADD COLUMNs: a feed
-- that carries none of it leaves them empty and rules fall back to the title.
ALTER TABLE epg_programs ADD COLUMN sub_title TEXT;
ALTER TABLE epg_programs ADD COLUMN season INTEGER;
ALTER TABLE epg_programs ADD COLUMN episode INTEGER;
ALTER TABLE epg_programs ADD COLUMN is_new INTEGER NOT NULL DEFAULT 0;
ALTER TABLE epg_programs ADD COLUMN is_repeat INTEGER NOT NULL DEFAULT 0;
ALTER TABLE epg_programs ADD COLUMN is_live INTEGER NOT NULL DEFAULT 0;
ALTER TABLE epg_programs ADD COLUMN category TEXT;
ALTER TABLE epg_programs ADD COLUMN series_id TEXT;
ALTER TABLE epg_programs ADD COLUMN program_id TEXT;
ALTER TABLE epg_programs ADD COLUMN original_air_date TEXT;

-- One rule records every (or every new) episode of a series. It matches by the
-- feed's series id when both sides have one, else by the normalised title;
-- on its channel only, or on any channel carrying it (any_channel = 1, with
-- channel_stream_id the preferred one). The expander turns the rule into
-- dvr_recordings rows after each EPG refresh.
CREATE TABLE IF NOT EXISTS dvr_rules (
  id                TEXT PRIMARY KEY,                 -- ulid
  title             TEXT NOT NULL,                    -- as shown
  title_norm        TEXT NOT NULL,                    -- match key
  series_id         TEXT,                             -- feed series id, when known
  channel_stream_id INTEGER,                          -- NULL only with any_channel = 1
  channel_name      TEXT,
  any_channel       INTEGER NOT NULL DEFAULT 0,
  new_only          INTEGER NOT NULL DEFAULT 0,
  keep_last         INTEGER,                          -- NULL keeps everything
  priority          INTEGER NOT NULL DEFAULT 0,
  pad_start_secs    INTEGER NOT NULL DEFAULT 60,
  pad_stop_secs     INTEGER NOT NULL DEFAULT 180,
  extend_mode       TEXT NOT NULL DEFAULT 'auto',     -- auto|always|never
  extend_secs       INTEGER NOT NULL DEFAULT 3600,
  enabled           INTEGER NOT NULL DEFAULT 1,
  created_at        TEXT NOT NULL,
  updated_at        TEXT NOT NULL
);

-- Episodes a rule has already recorded, kept after the recording itself is
-- deleted (keep-last-N retention, or by hand) so a repeat is not recorded
-- again.
CREATE TABLE IF NOT EXISTS dvr_rule_history (
  rule_id           TEXT NOT NULL,
  program_key       TEXT NOT NULL,
  series_key        TEXT,                             -- feed series id
  title_norm        TEXT,
  program_id        TEXT,
  sub_title         TEXT,
  season            INTEGER,
  episode           INTEGER,
  original_air_date TEXT,
  recorded_at       TEXT NOT NULL,
  PRIMARY KEY (rule_id, program_key)
);
