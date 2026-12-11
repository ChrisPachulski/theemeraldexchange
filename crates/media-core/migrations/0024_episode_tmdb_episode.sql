-- A row on TMDB's own seasons can be titled by another TMDB episode of its
-- season than its slot's (src/scanner.rs, season_titles): its file name
-- titles that one, or the gap rule gave it the season's one unclaimed
-- episode. The gateway's /api/tmdb/stills shows that episode's still at the
-- row's slot instead of the slot's own.
--
-- tmdb_episode: the TMDB episode number (of the row's own season) the row's
--               title came from. NULL = the slot's own episode, or a show on
--               a TVDB order or split chain.
ALTER TABLE episodes ADD COLUMN tmdb_episode INTEGER;
