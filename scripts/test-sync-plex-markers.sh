#!/usr/bin/env bash
# Runs sync-plex-markers.sh against throwaway databases; media_markers is built
# by media-core's own migration.
set -euo pipefail
cd "$(dirname "$0")"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
export MEDIA_DB="$tmp/media.db" PLEX_DB="$tmp/plex lib.db"
mkdir "$tmp/bin"
export PATH="$tmp/bin:$PATH"
printf '#!/bin/sh\necho true\n' > "$tmp/bin/docker"
chmod +x "$tmp/bin/docker"
fail() { echo "FAIL $1" >&2; exit 1; }

sqlite3 "$MEDIA_DB" < ../crates/media-core/migrations/0004_media_markers.sql
sqlite3 "$MEDIA_DB" "
CREATE TABLE media_files (id INTEGER PRIMARY KEY, path TEXT);
CREATE TABLE episodes (id INTEGER PRIMARY KEY, file_id INTEGER);
CREATE TABLE movies (id INTEGER PRIMARY KEY, file_id INTEGER);
INSERT INTO media_files VALUES (1,'/media/tv/new.mkv'),(2,'/media/tv/replaced.mkv'),(3,'/media/tv/typed.mkv'),
  (4,'/media/movies/film.mkv'),(5,'/media/tv/unknown.mkv'),(6,'/media/tv/gone.mkv');
INSERT INTO episodes VALUES (11,1),(12,2),(13,3),(15,5),(16,6);
INSERT INTO movies VALUES (11,4);
INSERT INTO media_markers VALUES
  ('episode',12,'intro',5,65,'imported','x'),('episode',13,'intro',7,70,'manual','x'),
  ('episode',15,'intro',1,2,'imported','x');"
sqlite3 "$PLEX_DB" "
CREATE TABLE taggings (metadata_item_id INTEGER, text TEXT, time_offset INTEGER, end_time_offset INTEGER, extra_data TEXT);
CREATE TABLE media_items (id INTEGER PRIMARY KEY, metadata_item_id INTEGER);
CREATE TABLE media_parts (media_item_id INTEGER, file TEXT, deleted_at INTEGER);
INSERT INTO media_items VALUES (1,101),(2,102),(3,103),(4,104),(6,106);
INSERT INTO media_parts VALUES (1,'/data/media/tv/new.mkv',NULL),(2,'/data/media/tv/replaced.mkv',NULL),
  (3,'/data/media/tv/typed.mkv',NULL),(4,'/data/media/movies/film.mkv',NULL),(6,'/data/media/tv/gone.mkv',1);
INSERT INTO taggings VALUES
  (101,'intro',1500,99001,NULL),(101,'credits',1246000,1365000,'{\"pv:final\":\"1\"}'),
  (102,'intro',30000,90000,NULL),(103,'intro',1000,2000,NULL),
  (104,'credits',6000000,6100000,'{\"pv:final\":\"1\"}'),(104,'credits',6200000,6300000,'{}'),
  (104,'chapter',0,1000,NULL),(106,'intro',1000,2000,NULL);"
rows() { sqlite3 "$MEDIA_DB" "SELECT media_kind, media_id, marker_type, start_secs, end_secs, source FROM media_markers ORDER BY 1, 2, 3"; }

./sync-plex-markers.sh > "$tmp/log" || fail "first run"
grep -q "added 3 changed 1$" "$tmp/log" || fail "first run: $(cat "$tmp/log")"
[[ "$(rows)" == "episode|11|credits|1246|1365|imported
episode|11|intro|1|100|imported
episode|12|intro|30|90|imported
episode|13|intro|7|70|manual
episode|15|intro|1|2|imported
movie|11|credits|6000|6100|imported" ]] || fail "wrong markers: $(rows)"
echo "ok adds, follows a replaced file, prefers the final credits, keeps a typed marker"

before=$(rows)
[[ -z "$(./sync-plex-markers.sh)" && "$(rows)" == "$before" ]] || fail "second run wrote again"
echo "ok a second run has nothing to do"

sqlite3 "$MEDIA_DB" "DELETE FROM media_markers WHERE media_id = 12"
for stopped in Plex-Media-Server exchange-media-core; do
  printf '#!/bin/sh\n[ "$*" = "inspect -f {{.State.Running}} %s" ] && echo false\n' "$stopped" > "$tmp/bin/docker"
  [[ -z "$(./sync-plex-markers.sh)" ]] || fail "wrote while $stopped was stopped"
done
echo "ok a stopped container is left alone"
rm "$tmp/bin/docker"
mv "$PLEX_DB" "$PLEX_DB.gone"
if ./sync-plex-markers.sh > /dev/null 2>&1; then fail "a missing Plex database passed"; fi
echo "ok a missing Plex database is an error"
