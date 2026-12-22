#!/usr/bin/env bash
# Runs import-plex-watch.sh --sync against throwaway Plex and Emerald databases.
set -euo pipefail
cd "$(dirname "$0")"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
export PLEX_SYNC_DIR="$tmp/state dir" MEDIA_DB="$tmp/media.db" PLEX_DB="$tmp/plex lib.db" UNRAID_NOTIFY="$tmp/notify"
export PLEX_PREFS="$tmp/Preferences.xml" PLEX_CALLS="$tmp/calls" PLEX_DOWN="$tmp/down"
mkdir "$PLEX_SYNC_DIR" "$tmp/bin"
echo '<Preferences A="1" PlexOnlineToken="tok" B="2"/>' > "$PLEX_PREFS"
: > "$PLEX_CALLS"
# Stands in for Plex: logs the call and stamps the title as played now.
cat > "$tmp/bin/curl" <<'SH'
#!/usr/bin/env bash
[[ "$(cat)" == 'header = "X-Plex-Token: tok"' && "$*" != *tok* ]] || exit 22
[[ ! -e "$PLEX_DOWN" ]] || exit 7
url="${*: -1}"; url="${url#http://127.0.0.1:32400}"
id="${url##*ey=}"; id="${id%%&*}"
at="CAST(strftime('%s','now') AS INTEGER)"
if [[ "$url" == /:/scrobble* ]]; then count=1 offset=0
elif [[ "$url" == /:/unscrobble* ]]; then count=0 offset=0 at=NULL
else offset="${url##*time=}"; offset="${offset%%&*}" count=0; fi
echo "${url%%\?*} $id $offset" >> "$PLEX_CALLS"
sqlite3 "$PLEX_DB" "DELETE FROM metadata_item_settings WHERE account_id=1 AND guid='g$id';
  INSERT INTO metadata_item_settings VALUES (1,'g$id',$count,$offset,$at);"
SH
chmod +x "$tmp/bin/curl"
export PATH="$tmp/bin:$PATH"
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
INSERT INTO media_files VALUES (1,'/media/a.mkv',100),(2,'/media/b.mkv',100),(3,'/media/c.mkv',100),(4,'/media/d.mkv',100),(5,'/media/e.mkv',100),(7,'/media/g.mkv',100);
INSERT INTO movies VALUES (11,1),(12,2),(13,3),(14,4);
INSERT INTO episodes VALUES (21,5),(22,7),(23,7);
INSERT INTO media_watch_state VALUES
  ('plex:9','movie',13,70,100,strftime('%Y-%m-%dT%H:%M:%S','now')||'.123+00:00',0),
  ('plex:9','movie',14,0,100,'2026-01-01T00:00:00+00:00',1);"
sqlite3 "$PLEX_DB" "
CREATE TABLE metadata_items (id INTEGER PRIMARY KEY, guid TEXT, metadata_type INTEGER, deleted_at INTEGER);
CREATE TABLE media_items (id INTEGER PRIMARY KEY, metadata_item_id INTEGER);
CREATE TABLE media_parts (id INTEGER PRIMARY KEY, media_item_id INTEGER, file TEXT, deleted_at INTEGER);
CREATE TABLE metadata_item_settings (account_id INTEGER, guid TEXT, view_count INTEGER, view_offset INTEGER, last_viewed_at dt_integer(8));"
# plex_play <n> <type> <account> <view_count> <view_offset ms> <days ago>
plex_play() {
  local file; file=$(printf '%s' "abcdefg" | cut -c"$1")
  sqlite3 "$PLEX_DB" "
  INSERT OR IGNORE INTO metadata_items VALUES ($1,'g$1',$2,NULL);
  INSERT OR IGNORE INTO media_items VALUES ($1,$1);
  INSERT OR IGNORE INTO media_parts VALUES ($1,$1,'/data/media/$file.mkv',NULL);
  DELETE FROM metadata_item_settings WHERE account_id=$3 AND guid='g$1';
  INSERT INTO metadata_item_settings VALUES ($3,'g$1',$4,$5,CAST(strftime('%s','now','-$6 days') AS INTEGER));"
}
# emerald_play <kind> <id> <position> <finished> <SQLite time modifier>
emerald_play() {
  sqlite3 "$MEDIA_DB" "INSERT OR REPLACE INTO media_watch_state
    VALUES ('plex:9','$1',$2,$3,100,strftime('%Y-%m-%dT%H:%M:%S','now','$5')||'.5+00:00',$4);"
}
sent() {
  [[ "$(tr '\n' ';' < "$PLEX_CALLS")" == "$2" ]] || { echo "FAIL $1: sent $(cat "$PLEX_CALLS"), want $2" >&2; exit 1; }
  : > "$PLEX_CALLS"; echo "ok $1"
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
sent "only the newer Emerald play goes to Plex" "/:/timeline 3 70000;"

[[ -z "$(./import-plex-watch.sh --sync)" ]] || { echo "FAIL quiet when nothing is new" >&2; exit 1; }
sqlite3 "$MEDIA_DB" "DELETE FROM media_watch_state WHERE media_id IN (11,12)"
./import-plex-watch.sh --sync > /dev/null
expect "removed titles stay removed" "movie13:70:0 movie14:0:1 "
sent "and are unwatched in Plex too" "/:/unscrobble 1 0;/:/unscrobble 2 0;"

plex_play 2 1 1 1 0 0
sqlite3 "$MEDIA_DB" "INSERT INTO media_files VALUES (6,'/media/f.mkv',100); INSERT INTO movies VALUES (16,6)"
./import-plex-watch.sh --sync > /dev/null
expect "a new play and a late file arrive" "movie12:0:1 movie13:70:0 movie14:0:1 movie16:0:1 "

before=$(rows)
EEX_ON_NAS=1 ./import-plex-watch.sh plex:8 1 > /dev/null
[[ "$(sqlite3 "$MEDIA_DB" "SELECT count(*) FROM media_watch_state WHERE sub='plex:8'")" == 0 ]] || { echo "FAIL preview wrote" >&2; exit 1; }
expect "preview writes nothing" "$before"

sent "copied plays do not bounce back" ""
plex_play 7 4 2 0 0 1          # one file, two episodes
emerald_play episode 22 0 1 "-2 minutes"
emerald_play episode 23 0 1 "-2 minutes"
emerald_play episode 21 30 0 "-2 minutes"   # under a minute
emerald_play movie 14 80 0 "-2 days"        # too old to send
touch "$PLEX_DOWN"
if ./import-plex-watch.sh --sync > /dev/null 2>&1; then echo "FAIL Plex being down passed" >&2; exit 1; fi
sent "nothing sent while Plex is down" ""
rm "$PLEX_DOWN"
before=$(rows)
./import-plex-watch.sh --sync > /dev/null
sent "a finished file is sent once, when Plex is back" "/:/scrobble 7 0;"
[[ -z "$(./import-plex-watch.sh --sync)" ]] || { echo "FAIL quiet after sending" >&2; exit 1; }
sent "nothing is sent twice" ""
expect "a sent play does not change Emerald" "$before"
emerald_play episode 22 99 1 "+10 seconds"  # still reporting through the credits
./import-plex-watch.sh --sync > /dev/null
sent "the credits are not a second play" ""
emerald_play movie 16 92 0 "-1 minute"
./import-plex-watch.sh --sync > /dev/null
sent "stopped in the credits counts as finished" "/:/scrobble 6 0;"
sqlite3 "$PLEX_DB" "DELETE FROM metadata_item_settings WHERE guid='g7'"
./import-plex-watch.sh --sync > /dev/null
emerald_play episode 22 80 0 "+20 seconds"
echo "plex:9 2" > "$PLEX_SYNC_DIR/members"
./import-plex-watch.sh --sync > /dev/null
sent "only the owner's Plex account is sent to" "/:/scrobble 7 0;"
echo "plex:9 1" > "$PLEX_SYNC_DIR/members"
./import-plex-watch.sh --sync > /dev/null
sent "and is, once it is the owner's again" "/:/timeline 7 80000;"

emerald_play episode 22 80 0 "-1 minute"
./import-plex-watch.sh --sync > /dev/null   # the file's other episode follows
sqlite3 "$MEDIA_DB" "DELETE FROM media_watch_state WHERE media_id=23"
./import-plex-watch.sh --sync > /dev/null
sent "half of a two-episode file is not enough" ""
sqlite3 "$PLEX_DB" "UPDATE metadata_item_settings SET view_count=0, view_offset=0, last_viewed_at=NULL WHERE guid='g6';
  UPDATE metadata_item_settings SET view_count=5, view_offset=40000 WHERE guid='g3';
  DELETE FROM metadata_item_settings WHERE guid='g2'"
sqlite3 "$MEDIA_DB" "DELETE FROM media_watch_state WHERE media_id=13"
./import-plex-watch.sh --sync > /dev/null
expect "unwatched in Plex reaches Emerald, unknown to Plex does not" \
  "episode21:30:0 episode22:80:0 movie12:0:1 movie14:80:0 "
sent "a finished title being seen again keeps its mark" ""

sqlite3 "$PLEX_SYNC_DIR/seen.db" "WITH RECURSIVE n(i) AS (SELECT 100 UNION ALL SELECT i+1 FROM n WHERE i<129)
  INSERT INTO seen SELECT 'plex:9','movie',i,strftime('%s','now') FROM n"
for i in $(seq 100 129); do echo "INSERT INTO media_files VALUES ($i,'/media/$i.mkv',100); INSERT INTO movies VALUES ($i,$i);"; done | sqlite3 "$MEDIA_DB"
for i in $(seq 100 129); do echo "INSERT INTO metadata_items VALUES ($i,'g$i',1,NULL); INSERT INTO media_items VALUES ($i,$i);
  INSERT INTO media_parts VALUES ($i,$i,'/data/media/$i.mkv',NULL); INSERT INTO metadata_item_settings VALUES (1,'g$i',1,0,1700000000);"; done | sqlite3 "$PLEX_DB"
if ./import-plex-watch.sh --sync > /dev/null 2>&1; then echo "FAIL a lost history passed" >&2; exit 1; fi
sent "a lost Emerald history does not empty Plex" ""
sqlite3 "$MEDIA_DB" "INSERT INTO media_watch_state SELECT 'plex:9','movie',id,0,100,'2023-11-14T22:13:20+00:00',1 FROM movies WHERE id>=100"
sqlite3 "$PLEX_DB" "UPDATE metadata_item_settings SET view_count=0, last_viewed_at=NULL WHERE guid LIKE 'g1__'"
if ./import-plex-watch.sh --sync > /dev/null 2>&1; then echo "FAIL a lost Plex history passed" >&2; exit 1; fi
[[ "$(sqlite3 "$MEDIA_DB" "SELECT count(*) FROM media_watch_state WHERE media_id>=100")" == 30 ]] || { echo "FAIL Emerald was emptied" >&2; exit 1; }
echo "ok a lost Plex history does not empty Emerald"
sqlite3 "$PLEX_SYNC_DIR/seen.db" "DELETE FROM seen WHERE id>=100"

mv "$PLEX_DB" "$PLEX_DB.gone"
# Stands in for a container the appdata backup has stopped.
for stopped in Plex-Media-Server exchange-media-core; do
  printf '#!/bin/sh\n[ "$*" = "inspect -f {{.State.Running}} %s" ] && echo false\n' "$stopped" > "$tmp/bin/docker"
  chmod +x "$tmp/bin/docker"
  ./import-plex-watch.sh --sync > /dev/null 2>&1 || { echo "FAIL a stopped $stopped was not left alone" >&2; exit 1; }
  echo "ok a stopped $stopped is left alone"
done
rm "$tmp/bin/docker"
if ./import-plex-watch.sh --sync > /dev/null 2>&1; then echo "FAIL a missing Plex database passed" >&2; exit 1; fi
[[ ! -e "$tmp/alerts" ]] || { echo "FAIL alerted on the first failure" >&2; exit 1; }
touch -t 202001010000 "$PLEX_SYNC_DIR/ok"
./import-plex-watch.sh --sync > /dev/null 2>&1 || true
./import-plex-watch.sh --sync > /dev/null 2>&1 || true
[[ "$(wc -l < "$tmp/alerts")" -eq 1 ]] || { echo "FAIL want one alert" >&2; exit 1; }
echo "ok one alert after an hour of failures"