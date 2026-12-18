-- Fix Match (src/routes/fix_match.rs, src/scanner/fix_match.rs): an admin
-- binds one movie or show to the TMDB title they picked, and no later scan
-- may undo that choice.
--
-- match_locked: 1 once an admin bound the row's tmdb_id. Every scanner pass
--               that could re-match, re-bind or fold the row leaves its
--               tmdb_id as it is; the files the row holds (and same-name
--               files beside them) are looked up on the bound title instead
--               of being searched. 0 for every row the scanner matched itself.
ALTER TABLE movies ADD COLUMN match_locked INTEGER NOT NULL DEFAULT 0;
ALTER TABLE shows ADD COLUMN match_locked INTEGER NOT NULL DEFAULT 0;
