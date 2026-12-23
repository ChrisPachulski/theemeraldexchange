-- What the Plex import (src/plex_import) has already carried over, so a second
-- run leaves alone what a member changed here since: a title marked unwatched
-- has no media_watch_state row left to compare with, and a title taken out of
-- a collection leaves no trace either.
--
-- scope:   'watch:<member sub>' or 'collection:<Plex name, lowercased>'.
-- seen_at: the Plex play the row stands for (unix seconds, 0 = undated); a
--          later play in Plex is news and is imported. 0 for a collection.
-- Erasing a member's history (DELETE /watch) erases their rows here too.
CREATE TABLE plex_import_seen (
  scope TEXT NOT NULL,
  media_kind TEXT NOT NULL CHECK (media_kind IN ('movie', 'episode', 'show')),
  media_id INTEGER NOT NULL,
  seen_at INTEGER NOT NULL,
  PRIMARY KEY (scope, media_kind, media_id)
) WITHOUT ROWID;
