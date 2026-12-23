-- Episode text gate (src/scanner/text_gate.rs, src/episode_text.rs). The
-- duplicate gate (0020) cannot see a wrong programme whose audio no other
-- file shares (a special imported as S01E01); what is said in it can. The
-- gate reads an episode file's subtitle text (a sidecar .srt/.vtt beside
-- the file, or one in the subtitle store) against the names and overviews
-- of the show's TMDB episodes.
--
-- episode_text_checks: one row per episode file the gate has judged, so a
-- judged file costs no TMDB request again.
--   rule               TEXT_RULE the row was judged under; a bump re-judges.
--   size_bytes, mtime  the media file as judged.
--   source, text_bytes which subtitle was read ('sidecar' or 'store') and its
--                      size; a new or replaced subtitle is judged anew.
--   slot_season, slot_episode, tmdb_id
--                      where the file was filed, and on which series; a
--                      re-filed or re-matched file is judged anew.
--
-- episode_text_flags: one row per file whose text clearly matches another
-- episode of its show than the slot it is filed under. Like a duplicate
-- flag it is evidence for a person to read; nothing moves, removes or
-- unlinks a file because of it. Re-judging the file drops its flag first.
--   text_season, text_episode  the TMDB episode the text matches.
--   score, runner_up           that episode's score and the next best's.
--   terms                      JSON array of the matched words, heaviest
--                              first: what a person checks the claim by.
CREATE TABLE episode_text_checks (
  file_id INTEGER PRIMARY KEY REFERENCES media_files(id) ON DELETE CASCADE,
  rule INTEGER NOT NULL,
  size_bytes INTEGER NOT NULL,
  mtime TEXT NOT NULL,
  source TEXT NOT NULL,
  text_bytes INTEGER NOT NULL,
  slot_season INTEGER NOT NULL,
  slot_episode INTEGER NOT NULL,
  tmdb_id INTEGER NOT NULL,
  checked_at TEXT NOT NULL
);

CREATE TABLE episode_text_flags (
  file_id INTEGER PRIMARY KEY REFERENCES media_files(id) ON DELETE CASCADE,
  show_id INTEGER NOT NULL REFERENCES shows(id) ON DELETE CASCADE,
  rule INTEGER NOT NULL,
  slot_season INTEGER NOT NULL,
  slot_episode INTEGER NOT NULL,
  text_season INTEGER NOT NULL,
  text_episode INTEGER NOT NULL,
  score REAL NOT NULL,
  runner_up REAL NOT NULL,
  terms TEXT NOT NULL,
  source TEXT NOT NULL,
  detected_at TEXT NOT NULL
);

CREATE INDEX idx_episode_text_flags_show ON episode_text_flags(show_id);
