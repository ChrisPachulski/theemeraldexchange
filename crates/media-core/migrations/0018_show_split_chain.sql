-- Split TMDB shows (see src/tmdb_split.rs): one TVDB series that TMDB carries
-- as several same-name entries, e.g. The Great British Bake Off (TVDB 184871,
-- UK series 1-17) = TMDB 34549 (7 seasons) + 87012 (10 seasons). Episode
-- enrichment asked the one matched entry for "season N", so every season was
-- labelled from the wrong series.
--
-- tmdb_split_key:   "<tmdb_id>:<local max season>" the chain was last decided
--                   for. NULL = never decided; the post-scan pass decides it
--                   (one /tv/{id} request per show) and re-decides only when
--                   the match or the local max season changes.
-- tmdb_split_chain: the chain as JSON ({"links":[{"tmdb_id","first_season"}]}),
--                   NULL when the show is not split. Episode lookups map local
--                   (season, episode) through it.
ALTER TABLE shows ADD COLUMN tmdb_split_key TEXT;
ALTER TABLE shows ADD COLUMN tmdb_split_chain TEXT;
