#!/usr/bin/env bash
# Export what the matcher decided, what the owner corrected and what Plex
# holds for the same files, as one small SQLite file for offline scoring.
#
#   scripts/matcher-export.sh [out.db]      on the NAS; default ./matcher-export.db
#
# Read-only: media.db and Plex's library database are both opened with
# mode=ro, and the only file written is the output. It holds file paths,
# title ids, season and episode numbers, durations and the two correction
# records (migrations 0027 and 0028). No media, no accounts, no watch state.
# The output is labelled data about a private library: keep it out of the
# repository.
#
# Tables written:
#   emerald_movies    path, tmdb_id, title, year, match_locked, duration_secs
#   emerald_episodes  path, show_tmdb_id, show_tvdb_id, show_title, show_year,
#                     season, episode, tmdb_episode, match_locked, duration_secs
#   emerald_unmatched path, duration_secs        scanned files with no title row
#   match_overrides   path, kind, tmdb_id, set_at
#   plex_items        path, kind, guid, ids, title, year, season, episode,
#                     show_guid, show_ids, show_title, show_year
#
# Plex keeps its ids two ways: the old agents in metadata_items.guid
# ("com.plexapp.agents.thetvdb://74582/1/2"), the new ones as guid tags
# (tag_type 314: "tmdb://603", "tvdb://74582", "imdb://tt0133093"). Both are
# exported as stored, and read offline.
set -euo pipefail

appdata=/mnt/user/appdata
db="${MEDIA_DB:-$appdata/exchange-backend/media-core-db/media.db}"
plex="${PLEX_DB:-$appdata/Plex-Media-Server/Library/Application Support/Plex Media Server/Plug-in Support/Databases/com.plexapp.plugins.library.db}"
# Plex sees the library under this prefix, media-core under the other.
plex_prefix="${PLEX_MEDIA_PREFIX:-/data/media/}"
emerald_prefix="${EMERALD_MEDIA_PREFIX:-/media/}"
out="${1:-./matcher-export.db}"

[ -r "$db" ] || { echo "media.db not readable: $db" >&2; exit 2; }
[ -r "$plex" ] || { echo "Plex database not readable: $plex" >&2; exit 2; }
[ ! -e "$out" ] || { echo "refusing to overwrite $out" >&2; exit 2; }
case "$plex_prefix$emerald_prefix$out$db" in *\'*) echo "quote in a path" >&2; exit 2 ;; esac

uri() { printf '%s' "$1" | sed -e 's/%/%25/g' -e 's/ /%20/g' -e 's/?/%3f/g' -e 's/#/%23/g'; }

sqlite3 -bail "$out" <<SQL
.timeout 10000
ATTACH 'file:$(uri "$db")?mode=ro' AS em;
ATTACH 'file:$(uri "$plex")?mode=ro' AS px;

CREATE TABLE emerald_movies AS
  SELECT f.path, m.tmdb_id, m.title, m.year, m.match_locked, f.duration_secs
  FROM em.movies m JOIN em.media_files f ON f.id = m.file_id;

CREATE TABLE emerald_episodes AS
  SELECT f.path, s.tmdb_id AS show_tmdb_id, s.tvdb_id AS show_tvdb_id,
         s.title AS show_title, s.year AS show_year, e.season, e.episode,
         e.tmdb_episode, s.match_locked, f.duration_secs
  FROM em.episodes e JOIN em.shows s ON s.id = e.show_id
  JOIN em.media_files f ON f.id = e.file_id;

CREATE TABLE emerald_unmatched AS
  SELECT f.path, f.duration_secs FROM em.media_files f
  WHERE NOT EXISTS (SELECT 1 FROM em.movies m WHERE m.file_id = f.id)
    AND NOT EXISTS (SELECT 1 FROM em.episodes e WHERE e.file_id = f.id)
    AND f.path LIKE '$emerald_prefix%';

CREATE TABLE match_overrides AS SELECT path, kind, tmdb_id, set_at FROM em.match_overrides;

CREATE TEMP TABLE ids AS
  SELECT tg.metadata_item_id AS item, group_concat(t.tag, ' ') AS ids
  FROM px.taggings tg JOIN px.tags t ON t.id = tg.tag_id AND t.tag_type = 314
  GROUP BY 1;

CREATE TABLE plex_items AS
  SELECT '$emerald_prefix' || substr(mp.file, length('$plex_prefix') + 1) AS path,
         CASE m.metadata_type WHEN 1 THEN 'movie' ELSE 'episode' END AS kind,
         m.guid, i.ids, m.title, m.year,
         CASE m.metadata_type WHEN 4 THEN season."index" END AS season,
         CASE m.metadata_type WHEN 4 THEN m."index" END AS episode,
         show.guid AS show_guid, si.ids AS show_ids, show.title AS show_title,
         show.year AS show_year
  FROM px.media_parts mp
  JOIN px.media_items mi ON mi.id = mp.media_item_id
  JOIN px.metadata_items m ON m.id = mi.metadata_item_id
  LEFT JOIN px.metadata_items season ON m.metadata_type = 4 AND season.id = m.parent_id
  LEFT JOIN px.metadata_items show ON show.id = season.parent_id
  LEFT JOIN ids i ON i.item = m.id
  LEFT JOIN ids si ON si.item = show.id
  WHERE m.metadata_type IN (1, 4) AND mp.deleted_at IS NULL AND m.deleted_at IS NULL
    AND mp.file LIKE '$plex_prefix%';

SELECT 'emerald_movies', count(*) FROM emerald_movies
UNION ALL SELECT 'emerald_episodes', count(*) FROM emerald_episodes
UNION ALL SELECT 'emerald_unmatched', count(*) FROM emerald_unmatched
UNION ALL SELECT 'match_overrides', count(*) FROM match_overrides
UNION ALL SELECT 'locked_titles', (SELECT count(*) FROM em.movies WHERE match_locked = 1)
                                + (SELECT count(*) FROM em.shows WHERE match_locked = 1)
UNION ALL SELECT 'plex_items', count(*) FROM plex_items;
SQL
echo "wrote $out"
