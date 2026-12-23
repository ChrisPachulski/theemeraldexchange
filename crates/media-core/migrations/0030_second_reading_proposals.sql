-- Second reading dry run (src/scanner/second_reading.rs,
-- MEDIA_SECOND_READING). The path parser reads an episode number in names
-- the older readings find none in, and a film or show the first TMDB search
-- does not find is searched once more under its title. Under `dry-run`
-- (the default) none of that is applied: each change it would make is
-- listed here for a person to read first.
--
-- second_reading_proposals: one row per path with an open proposal. A
-- row is refreshed by each scan that proposes it again and removed when it
-- no longer applies (the file is gone, the title is matched or bound, the
-- file holds a numbered slot).
--   path   the file; for kind 'show', the show's folder (one row per show,
--          not per episode file).
--   kind   'episode': a season and episode for a file filed at episode 0.
--          'film':    a TMDB match for an unmatched film.
--          'show':    a TMDB match for an unmatched show.
--   standing_*   what the scanner reads and files by today: the film or
--                show name, the film's year, the episode's slot.
--   proposed_*   what the second reading gives instead.
--   proposed_tmdb_id, proposed_tmdb_title
--                for 'film' and 'show', the TMDB entry the search under
--                the proposed title found.
--   first_seen, last_seen  the first and the latest scan that proposed it.
CREATE TABLE second_reading_proposals (
  path TEXT PRIMARY KEY,
  kind TEXT NOT NULL CHECK (kind IN ('episode', 'film', 'show')),
  standing_title TEXT,
  standing_year INTEGER,
  standing_season INTEGER,
  standing_episode INTEGER,
  proposed_title TEXT,
  proposed_year INTEGER,
  proposed_season INTEGER,
  proposed_episode INTEGER,
  proposed_tmdb_id INTEGER,
  proposed_tmdb_title TEXT,
  first_seen TEXT NOT NULL,
  last_seen TEXT NOT NULL
);

CREATE INDEX idx_second_reading_proposals_kind ON second_reading_proposals(kind);
