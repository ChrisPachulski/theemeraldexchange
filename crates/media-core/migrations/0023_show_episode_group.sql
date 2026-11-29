-- TVDB-ordered shows (see src/episode_group.rs): TMDB's own seasons for a
-- show like One Piece split its episodes differently from TheTVDB, which is
-- how Sonarr numbers the files, so most rows were looked up at the wrong
-- TMDB episode (or a missing one). TMDB's "TVDB Order" episode group maps
-- each TVDB (season, episode) onto its TMDB episode.
--
-- tmdb_episode_group_key: "<tmdb_id>:<local max season>:<regular rows>" the
--                         group was last decided for. NULL = never decided.
-- tmdb_episode_group:     the TVDB order group id the show's episodes are
--                         looked up through; NULL when TMDB's own seasons
--                         fit the local rows or no TVDB order fits them.
ALTER TABLE shows ADD COLUMN tmdb_episode_group_key TEXT;
ALTER TABLE shows ADD COLUMN tmdb_episode_group TEXT;
