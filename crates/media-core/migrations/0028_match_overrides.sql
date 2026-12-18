-- Fix Match per file (src/scanner/fix_match.rs): the title an admin bound a
-- file to, kept by path so it outlives the movie or show row. A row's
-- match_locked (0027) dies with the row: when every file of a locked title
-- is pruned and Radarr or Sonarr later puts a file back at the same path,
-- or when a merge leaves a file without a row, the scan would match the
-- file by its name again. An override is consulted before any search.
--
-- path:    the file's path, as media_files.path stores it.
-- kind:    'movie' or 'show' (an episode file of the show).
-- tmdb_id: the TMDB movie or series the admin picked.
-- set_at:  RFC 3339, when the Fix Match wrote it. A later Fix Match of the
--          same title rewrites its files' rows.
CREATE TABLE match_overrides (
  path TEXT PRIMARY KEY,
  kind TEXT NOT NULL CHECK (kind IN ('movie', 'show')),
  tmdb_id INTEGER NOT NULL,
  set_at TEXT NOT NULL
);
