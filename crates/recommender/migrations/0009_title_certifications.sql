-- 0009_title_certifications.sql
-- The US age certificate of each title, so a member's rating cap can be
-- applied to search (and anything else that lists titles).
--
-- One row per title the ingest has looked at: the certificate as TMDB gives
-- it ('PG-13', 'TV-MA', 'NR', ...), or '' when TMDB has none for the US.
-- No row means "not looked at yet", which is what the certificate backfill
-- (`ingest --mode certifications`) works through. Either way a title without
-- a certificate on the parental scale is not shown to a capped member.
--
-- Movies: release_dates.results[US].release_dates[].certification.
-- TV:     content_ratings.results[US].rating.

CREATE TABLE IF NOT EXISTS title_certifications (
  tmdb_id       INTEGER NOT NULL,
  kind          TEXT    NOT NULL,
  certification TEXT    NOT NULL,
  PRIMARY KEY (tmdb_id, kind)
);
