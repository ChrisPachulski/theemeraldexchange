-- moments.db (src/moments): the spoken lines of the library, in a file of
-- their own beside media.db because they outweigh everything else in it. All of
-- it is rebuilt from the subtitles, so it is not backed up and may be deleted.
--
-- files:  one row per movie or episode file looked at, whatever came of it.
--   rule        moments::RULE when indexed; a bump indexes every file again.
--   size_bytes, mtime  the file as indexed (media_files' own values).
--   sidecars    names, sizes and times of the subtitle files beside it; a
--               change (one added, replaced or deleted) indexes it again.
--   status      ok | no_text (nothing but bitmap subtitles, or none) | error.
--   source      embedded:<stream> | file:<name> | saved:<name>.
CREATE TABLE files (
  file_id INTEGER PRIMARY KEY,
  rule INTEGER NOT NULL,
  size_bytes INTEGER NOT NULL,
  mtime TEXT NOT NULL,
  sidecars TEXT NOT NULL,
  status TEXT NOT NULL,
  source TEXT,
  language TEXT,
  lines INTEGER NOT NULL DEFAULT 0,
  error TEXT,
  indexed_at TEXT NOT NULL
);

-- Consecutive lines of one file, up to eight passages, deflated together
-- (moments::store::pack). Ids are consecutive within a file.
CREATE TABLE blocks (
  id INTEGER PRIMARY KEY,
  file_id INTEGER NOT NULL,
  body BLOB NOT NULL
);
CREATE INDEX idx_blocks_file ON blocks(file_id);

-- One row per passage of about a minute: rowid = block id * 8 + passage. It
-- holds keys (moments::words), not text, and no positions: closeness is judged
-- on the text itself.
CREATE VIRTUAL TABLE passages USING fts5(
  keys,
  content='', contentless_delete=1, detail=none,
  tokenize="unicode61 remove_diacritics 0 tokenchars '_'"
);

-- In how many passages a key occurs, to look up the rarest first. An
-- estimate: passages of replaced files stay counted.
CREATE TABLE keys (key TEXT PRIMARY KEY, n INTEGER NOT NULL) WITHOUT ROWID;
