#!/usr/bin/env bash
# Checks scripts/matcher-export.sh against a throwaway media.db and Plex
# database: every table lands, Plex paths are re-rooted, ids come through as
# stored, deleted Plex rows are skipped, and neither source is written to.
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
tmp="$(mktemp -d)"; trap 'rm -rf "$tmp"' EXIT
export MEDIA_DB="$tmp/media.db" PLEX_DB="$tmp/plex with space.db"

sqlite3 "$MEDIA_DB" "
CREATE TABLE media_files (id INTEGER PRIMARY KEY, path TEXT, duration_secs INTEGER);
CREATE TABLE movies (id INTEGER PRIMARY KEY, tmdb_id INTEGER, title TEXT, year INTEGER, file_id INTEGER, match_locked INTEGER NOT NULL DEFAULT 0);
CREATE TABLE shows (id INTEGER PRIMARY KEY, tmdb_id INTEGER, tvdb_id INTEGER, title TEXT, year INTEGER, match_locked INTEGER NOT NULL DEFAULT 0);
CREATE TABLE episodes (id INTEGER PRIMARY KEY, show_id INTEGER, season INTEGER, episode INTEGER, file_id INTEGER, tmdb_episode INTEGER);
CREATE TABLE match_overrides (path TEXT PRIMARY KEY, kind TEXT, tmdb_id INTEGER, set_at TEXT);
INSERT INTO media_files VALUES (1,'/media/movies/A (1999)/A.mkv',7000),(2,'/media/tv/B/Season 01/B - S01E02.mkv',1300),
  (3,'/media/tv/B/Season 01/extra.mkv',60),(4,'/elsewhere/x.mkv',5);
INSERT INTO movies VALUES (1,603,'A',1999,1,1);
INSERT INTO shows VALUES (1,1396,81189,'B',2008,0);
INSERT INTO episodes VALUES (1,1,1,2,2,62086);
INSERT INTO match_overrides VALUES ('/media/movies/A (1999)/A.mkv','movie',603,'2026-12-17T00:00:00Z');"

sqlite3 "$PLEX_DB" "
CREATE TABLE metadata_items (id INTEGER PRIMARY KEY, parent_id INTEGER, metadata_type INTEGER, guid TEXT, title TEXT, year INTEGER, \"index\" INTEGER, deleted_at INTEGER);
CREATE TABLE media_items (id INTEGER PRIMARY KEY, metadata_item_id INTEGER);
CREATE TABLE media_parts (id INTEGER PRIMARY KEY, media_item_id INTEGER, file TEXT, deleted_at INTEGER);
CREATE TABLE tags (id INTEGER PRIMARY KEY, tag TEXT, tag_type INTEGER);
CREATE TABLE taggings (id INTEGER PRIMARY KEY, metadata_item_id INTEGER, tag_id INTEGER);
INSERT INTO metadata_items VALUES (10,NULL,1,'plex://movie/abc','A',1999,NULL,NULL),
  (20,NULL,2,'plex://show/def','B',2008,NULL,NULL),(21,20,3,'plex://season/s1',NULL,NULL,1,NULL),
  (22,21,4,'plex://episode/e2','Ep',NULL,2,NULL),(30,NULL,1,'com.plexapp.agents.themoviedb://11?lang=en','Gone',1977,NULL,NULL);
INSERT INTO media_items VALUES (1,10),(2,22),(3,30);
INSERT INTO media_parts VALUES (1,1,'/data/media/movies/A (1999)/A.mkv',NULL),(2,2,'/data/media/tv/B/Season 01/B - S01E02.mkv',NULL),
  (3,3,'/data/media/movies/Gone/Gone.mkv',1700000000),(4,1,'/other/A.mkv',NULL);
INSERT INTO tags VALUES (1,'tmdb://603',314),(2,'imdb://tt0133093',314),(3,'tvdb://81189',314),(4,'Drama',1);
INSERT INTO taggings VALUES (1,10,1),(2,10,2),(3,20,3),(4,10,4);"

before="$(cksum "$MEDIA_DB" "$PLEX_DB")"
out="$tmp/out.db"
"$here/matcher-export.sh" "$out" >/dev/null
[ "$before" = "$(cksum "$MEDIA_DB" "$PLEX_DB")" ] || { echo "FAIL: a source database changed"; exit 1; }

fail=0
check() { got="$(sqlite3 "$out" "$2")"; [ "$got" = "$3" ] || { echo "FAIL $1: got '$got' want '$3'"; fail=1; }; }
check movies "SELECT path||'|'||tmdb_id||'|'||match_locked||'|'||duration_secs FROM emerald_movies" "/media/movies/A (1999)/A.mkv|603|1|7000"
check episodes "SELECT show_tmdb_id||'|'||show_tvdb_id||'|'||season||'|'||episode||'|'||tmdb_episode FROM emerald_episodes" "1396|81189|1|2|62086"
check unmatched "SELECT group_concat(path) FROM emerald_unmatched" "/media/tv/B/Season 01/extra.mkv"
check overrides "SELECT kind||'|'||tmdb_id FROM match_overrides" "movie|603"
check plex_count "SELECT count(*) FROM plex_items" "2"
check plex_movie "SELECT path||'|'||(ids LIKE '%tmdb://603%')||'|'||(ids LIKE '%imdb://tt0133093%')||'|'||(ids NOT LIKE '%Drama%') FROM plex_items WHERE kind='movie'" "/media/movies/A (1999)/A.mkv|1|1|1"
check plex_episode "SELECT path||'|'||season||'|'||episode||'|'||show_ids||'|'||show_title FROM plex_items WHERE kind='episode'" "/media/tv/B/Season 01/B - S01E02.mkv|1|2|tvdb://81189|B"
if "$here/matcher-export.sh" "$out" >/dev/null 2>&1; then echo "FAIL: overwrote an existing export"; fail=1; fi
score="$(python3 "$here/matcher_score.py" "$out" --list 5)"
want_line() { grep -qF -- "$1" <<<"$score" || { echo "FAIL score: missing '$1'"; printf '%s\n' "$score"; fail=1; }; }
want_line "films agreeing with Plex  1 of 1 (100.0%)"
want_line "episodes agreeing         1 of 1 (100.0%)"
want_line "with no title row         1 of 3 (33.3%)"
want_line "overrides honoured        1 of 1 (100.0%)"
[ "$fail" = 0 ] && echo "matcher-export: ok"
exit "$fail"
