#!/usr/bin/env bash
# Runs import-plex-watch.sh --sync against throwaway Plex and Emerald databases.
set -euo pipefail
cd "$(dirname "$0")"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
export PLEX_SYNC_DIR="$tmp/state dir" MEDIA_DB="$tmp/media.db" PLEX_DB="$tmp/plex lib.db" UNRAID_NOTIFY="$tmp/notify"
mkdir "$PLEX_SYNC_DIR"
printf '#!/bin/sh\necho "$@" >> "%s/alerts"\n' "$tmp" > "$UNRAID_NOTIFY"
chmod +x "$UNRAID_NOTIFY"
echo "plex:9 1" > "$PLEX_SYNC_DIR/members"

sqlite3 "$MEDIA_DB" "
CREATE TABLE media_files (id INTEGER PRIMARY KEY, path TEXT, duration_secs INTEGER);
CREATE TABLE movies (id INTEGER PRIMARY KEY, file_id INTEGER);
CREATE TABLE episodes (id INTEGER PRIMARY KEY, file_id INTEGER);
CREATE TABLE media_watch_state (sub TEXT NOT NULL, media_kind TEXT NOT NULL, media_id INTEGER NOT NULL,
  position_secs INTEGER NOT NULL DEFAULT 0, duration_secs INTEGER, watched_at TEXT NOT NULL,
  completed INTEGER NOT NULL DEFAULT 0, PRIMARY KEY (sub, media_kind, media_id));
INSERT INTO media_files VALUES (1,'/media/a.mkv',100),(2,'/media/b.mkv',100),(3,'/media/c.mkv',100),(4,'/media/d.mkv',100),(5,'/media/e.mkv',100);
INSERT INTO movies VALUES (11,1),(12,2),(13,3),(14,4);
INSERT INTO episodes VALUES (21,5);
INSERT INTO media_watch_state VALUES
  ('plex:9','movie',13,70,100,strftime('%Y-%m-%dT%H:%M:%S','now')||'.123+00:00',0),
  ('plex:9','movie',14,0,100,'2026-01-01T00:00:00+00:00',1);"
sqlite3 "$PLEX_DB" "
CREATE TABLE metadata_items (id INTEGER PRIMARY KEY, guid TEXT, metadata_type INTEGER);
CREATE TABLE media_items (id INTEGER PRIMARY KEY, metadata_item_id INTEGER);
CREATE TABLE media_parts (id INTEGER PRIMARY KEY, media_item_id INTEGER, file TEXT);
CREATE TABLE metadata_item_settings (account_id INTEGER, guid TEXT, view_count INTEGER, view_offset INTEGER, last_viewed_at dt_integer(8));"
# plex_play <n> <type> <account> <view_count> <view_offset ms> <days ago>
plex_play() {
  local file; file=$(printf '%s' "abcdef" | cut -c"$1")
  sqlite3 "$PLEX_DB" "
  INSERT OR IGNORE INTO metadata_items VALUES ($1,'g$1',$2);
  INSERT OR IGNORE INTO media_items VALUES ($1,$1);
  INSERT OR IGNORE INTO media_parts VALUES ($1,$1,'/data/media/$file.mkv');
  DELETE FROM metadata_item_settings WHERE account_id=$3 AND guid='g$1';
  INSERT INTO metadata_item_settings VALUES ($3,'g$1',$4,$5,CAST(strftime('%s','now','-$6 days') AS INTEGER));"
}
rows() { sqlite3 "$MEDIA_DB" "SELECT media_kind||media_id||':'||position_secs||':'||completed FROM media_watch_state WHERE sub='plex:9' ORDER BY 1" | tr '\n' ' '; }
expect() { [[ "$(rows)" == "$2" ]] || { echo "FAIL $1: got $(rows), want $2" >&2; exit 1; }; echo "ok $1"; }

plex_play 1 1 1 1 0 300        # finished long ago
plex_play 2 1 1 0 40000 5      # half played lately
plex_play 3 1 1 1 0 5          # finished, but Emerald played it since
plex_play 4 1 1 0 40000 5      # restarted in Plex, finished in Emerald
plex_play 5 4 1 0 40000 200    # half played and left
plex_play 6 1 1 1 0 1          # Emerald has no such file yet
plex_play 5 4 2 1 0 1          # someone else's play
./import-plex-watch.sh --sync > /dev/null
expect "first sync" "movie11:0:1 movie12:40:0 movie13:70:0 movie14:0:1 "

[[ -z "$(./import-plex-watch.sh --sync)" ]] || { echo "FAIL quiet when nothing is new" >&2; exit 1; }
sqlite3 "$MEDIA_DB" "DELETE FROM media_watch_state WHERE media_id IN (11,12)"
./import-plex-watch.sh --sync
expect "removed titles stay removed" "movie13:70:0 movie14:0:1 "

plex_play 2 1 1 1 0 0
sqlite3 "$MEDIA_DB" "INSERT INTO media_files VALUES (6,'/media/f.mkv',100); INSERT INTO movies VALUES (16,6)"
./import-plex-watch.sh --sync > /dev/null
expect "a new play and a late file arrive" "movie12:0:1 movie13:70:0 movie14:0:1 movie16:0:1 "

before=$(rows)
EEX_ON_NAS=1 ./import-plex-watch.sh plex:8 1 > /dev/null
[[ "$(sqlite3 "$MEDIA_DB" "SELECT count(*) FROM media_watch_state WHERE sub='plex:8'")" == 0 ]] || { echo "FAIL preview wrote" >&2; exit 1; }
expect "preview writes nothing" "$before"

mv "$PLEX_DB" "$PLEX_DB.gone"
if ./import-plex-watch.sh --sync > /dev/null 2>&1; then echo "FAIL a missing Plex database passed" >&2; exit 1; fi
[[ ! -e "$tmp/alerts" ]] || { echo "FAIL alerted on the first failure" >&2; exit 1; }
touch -t 202001010000 "$PLEX_SYNC_DIR/ok"
./import-plex-watch.sh --sync > /dev/null 2>&1 || true
./import-plex-watch.sh --sync > /dev/null 2>&1 || true
[[ "$(wc -l < "$tmp/alerts")" -eq 1 ]] || { echo "FAIL want one alert" >&2; exit 1; }
echo "ok one alert after an hour of failures"
