#!/usr/bin/env bash
# Runs export-watch-history.sh against throwaway Emerald, Plex and auth databases.
set -euo pipefail
cd "$(dirname "$0")"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
export MEDIA_DB="$tmp/media.db" SERVER_DB="$tmp/server.db" PLEX_DB="$tmp/plex lib.db"
export PLEX_SYNC_DIR="$tmp/state dir" TZ=UTC
mkdir "$PLEX_SYNC_DIR"
printf 'plex:9 1\nnot a member line\nworkos:user_B 2\n' > "$PLEX_SYNC_DIR/members"

fail() { echo "FAIL $1" >&2; exit 1; }
ok() { echo "ok $1"; }

aud='[{"index":1,"codec":"eac3","channels":6,"language":"eng","title":"Secret Commentary"},{"index":2,"codec":"aac","channels":2,"language":null}]'
sqlite3 "$MEDIA_DB" "
CREATE TABLE media_files (id INTEGER PRIMARY KEY, path TEXT, size_bytes INTEGER, mtime TEXT, container TEXT,
  duration_secs INTEGER, video_codec TEXT, video_height INTEGER, video_profile TEXT, video_codec_tag TEXT,
  hdr_format TEXT, audio_tracks_json TEXT, scanned_at TEXT, subtitle_tracks_json TEXT NOT NULL DEFAULT '[]');
CREATE TABLE movies (id INTEGER PRIMARY KEY, title TEXT, added_at TEXT, file_id INTEGER);
CREATE TABLE episodes (id INTEGER PRIMARY KEY, show_id INTEGER, season INTEGER, episode INTEGER, title TEXT, file_id INTEGER);
CREATE TABLE media_watch_state (sub TEXT NOT NULL, media_kind TEXT NOT NULL, media_id INTEGER NOT NULL,
  position_secs INTEGER NOT NULL DEFAULT 0, duration_secs INTEGER, watched_at TEXT NOT NULL,
  completed INTEGER NOT NULL DEFAULT 0, PRIMARY KEY (sub, media_kind, media_id));
INSERT INTO media_files (id, path, size_bytes, mtime, container, duration_secs, video_codec, video_height,
  video_profile, video_codec_tag, hdr_format, audio_tracks_json, scanned_at) VALUES
  (1,'/media/Movies/Secret Film/a.mkv',9000000000,'2026-01-01T00:00:00+00:00','matroska',6000,'hevc',2160,'Main 10',NULL,'HDR10','$aud','2026-01-02T00:00:00+00:00'),
  (2,'/media/Movies/Secret Other/b.mp4',4000000000,'2026-01-01T00:00:00+00:00','mov',5400,'h264',1080,'High','avc1',NULL,'[]','2026-01-02T00:00:00+00:00'),
  (5,'/media/tv_shows/Secret Show/e.mkv',1000000000,'2026-02-01T00:00:00.123456789+00:00','matroska',2400,'hevc',1080,'Main',NULL,NULL,'not json','2026-02-02T00:00:00+00:00'),
  (7,'/media/tv_shows/Secret Show/g.mkv',2000000000,'2026-02-08T00:00:00+00:00','matroska',4800,'h264',1080,'High',NULL,NULL,'[]','2026-02-09T00:00:00+00:00'),
  (8,'/media/music/track.flac',1,'2026-01-01T00:00:00+00:00','flac',200,NULL,NULL,NULL,NULL,NULL,'[]','2026-01-01T00:00:00+00:00');
INSERT INTO movies VALUES (11,'Secret Film','2026-01-03T00:00:00+00:00',1),(12,'Secret Other','2026-01-04T00:00:00+00:00',2);
INSERT INTO episodes VALUES (21,3,1,1,'Secret Pilot',5),(23,3,1,3,'Secret Part Two',7),(22,3,1,2,'Secret Part One',7);
INSERT INTO media_watch_state VALUES
  ('plex:9','movie',11,0,6000,'2026-03-01T20:00:00+00:00',1),
  ('plex:9','episode',21,900,2400,'2026-03-02T21:00:00.5+00:00',0),
  ('workos:user_B','episode',22,0,NULL,'2026-03-03T21:00:00+00:00',1),
  ('workos:user_B','episode',23,0,NULL,'2026-03-03T21:00:00+00:00',1),
  ('workos:user_B','movie',12,10,5400,'garbage',0),
  ('plex:9','track',8,5,200,'2026-03-01T00:00:00+00:00',0),
  ('local:zed','movie',12,5400,5400,'2026-03-04T22:00:00+00:00',1);"
sqlite3 "$SERVER_DB" "
CREATE TABLE device_tokens (jti TEXT PRIMARY KEY, sub TEXT, device_name TEXT, platform TEXT);
INSERT INTO device_tokens VALUES ('j1','plex:9','Secret Living Room','tvOS'),('j2','plex:9','Secret Phone','ios'),
  ('j3','plex:9','Secret Bedroom','tvos'),('j4','auth:only','Secret Tablet','ipados');"
sqlite3 "$PLEX_DB" "
CREATE TABLE metadata_items (id INTEGER PRIMARY KEY, guid TEXT, metadata_type INTEGER);
CREATE TABLE media_items (id INTEGER PRIMARY KEY, metadata_item_id INTEGER);
CREATE TABLE media_parts (id INTEGER PRIMARY KEY, media_item_id INTEGER, file TEXT);
CREATE TABLE metadata_item_views (id INTEGER PRIMARY KEY, account_id INTEGER, guid TEXT, viewed_at);
INSERT INTO metadata_items VALUES (1,'g1',1),(5,'g5',4),(9,'g9',10);
INSERT INTO media_items VALUES (1,1),(5,5),(9,9);
INSERT INTO media_parts VALUES (1,1,'/data/media/Movies/Secret Film/a.mkv'),(5,5,'/data/media/tv_shows/Secret Show/e.mkv'),
  (9,9,'/data/media/music/track.flac');
INSERT INTO metadata_item_views (account_id, guid, viewed_at) VALUES
  (1,'g1',CAST(strftime('%s','2025-06-01T20:00:00') AS INTEGER)),
  (1,'g1',CAST(strftime('%s','2026-03-01T19:59:30') AS INTEGER)),
  (1,'g5','2026-02-20 21:00:00'),
  (1,'g9',1),
  (7,'g1',CAST(strftime('%s','2026-01-01T00:00:00') AS INTEGER));"

sums() { cksum "$MEDIA_DB" "$SERVER_DB" "$PLEX_DB"; }
before=$(sums)
./export-watch-history.sh > "$tmp/out.jsonl" 2> "$tmp/err"
[[ ! -s "$tmp/err" ]] || fail "a full export is quiet: $(cat "$tmp/err")"
[[ "$(sums)" == "$before" ]] || fail "the export changed a database"
ok "read-only"

# m1 = auth:only, m2 = local:zed, m3 = plex:9, m4 = workos:user_B (order of sub).
want='{"type":"meta","schema":1,"exported_at":X,"tz_offset_secs":0,"sources":["emerald_state","plex_view"]}
{"type":"member","member":"m1","platforms":["ipados"]}
{"type":"member","member":"m2","platforms":[]}
{"type":"member","member":"m3","platforms":["ios","tvos"]}
{"type":"member","member":"m4","platforms":[]}
{"type":"file","file_id":1,"kind":"movie","show_id":null,"season":null,"episode":null,"added_at":1767398400,"container":"matroska","video_codec":"hevc","video_codec_tag":null,"video_profile":"Main 10","video_height":2160,"hdr_format":"HDR10","duration_secs":6000,"size_bytes":9000000000,"audio":[{"codec":"eac3","channels":6,"language":"eng"},{"codec":"aac","channels":2,"language":null}]}
{"type":"file","file_id":2,"kind":"movie","show_id":null,"season":null,"episode":null,"added_at":1767484800,"container":"mov","video_codec":"h264","video_codec_tag":"avc1","video_profile":"High","video_height":1080,"hdr_format":null,"duration_secs":5400,"size_bytes":4000000000,"audio":[]}
{"type":"file","file_id":5,"kind":"episode","show_id":3,"season":1,"episode":1,"added_at":1769904000,"container":"matroska","video_codec":"hevc","video_codec_tag":null,"video_profile":"Main","video_height":1080,"hdr_format":null,"duration_secs":2400,"size_bytes":1000000000,"audio":[]}
{"type":"file","file_id":7,"kind":"episode","show_id":3,"season":1,"episode":2,"added_at":1770508800,"container":"matroska","video_codec":"h264","video_codec_tag":null,"video_profile":"High","video_height":1080,"hdr_format":null,"duration_secs":4800,"size_bytes":2000000000,"audio":[]}
{"type":"play","member":"m3","file_id":1,"at":1748808000,"position_secs":6000,"duration_secs":6000,"completed":true,"source":"plex_view","profile":null}
{"type":"play","member":"m3","file_id":5,"at":1771621200,"position_secs":2400,"duration_secs":2400,"completed":true,"source":"plex_view","profile":null}
{"type":"play","member":"m3","file_id":1,"at":1772395170,"position_secs":6000,"duration_secs":6000,"completed":true,"source":"plex_view","profile":null}
{"type":"play","member":"m3","file_id":5,"at":1772485200,"position_secs":900,"duration_secs":2400,"completed":false,"source":"emerald_state","profile":null}
{"type":"play","member":"m4","file_id":7,"at":1772571600,"position_secs":0,"duration_secs":4800,"completed":true,"source":"emerald_state","profile":null}
{"type":"play","member":"m2","file_id":2,"at":1772661600,"position_secs":5400,"duration_secs":5400,"completed":true,"source":"emerald_state","profile":null}'
got=$(sed 's/"exported_at":[0-9]*/"exported_at":X/' "$tmp/out.jsonl")
[[ "$got" == "$want" ]] || { diff <(echo "$want") <(echo "$got") >&2 || true; fail "export lines"; }
ok "export lines"

if grep -Eq 'plex:9|workos|local:zed|auth:only|Secret|/media/|\.mkv' "$tmp/out.jsonl"; then
  fail "the export leaks a sub, a title, a device name or a path"
fi
ok "no names, titles or paths"

# --grant-rows: the same lines, then each file's row as a grant sends it,
# strings untouched (the stored track JSON stays a string, "not json" included).
sqlite3 "$MEDIA_DB" "UPDATE media_files SET subtitle_tracks_json = '[{\"index\":3,\"codec\":\"subrip\"}]' WHERE id = 1"
./export-watch-history.sh --grant-rows > "$tmp/rows.jsonl" 2> "$tmp/err"
[[ "$(grep -v '"type":"grant_row"' "$tmp/rows.jsonl" | sed 's/"exported_at":[0-9]*/"exported_at":X/')" == "$want" ]] \
  || fail "--grant-rows changed the other lines"
want_rows='{"type":"grant_row","file":{"id":1,"path":"/media/Movies/Secret Film/a.mkv","container":"matroska","size_bytes":9000000000,"duration_secs":6000,"video_codec":"hevc","video_height":2160,"video_profile":"Main 10","video_codec_tag":null,"hdr_format":"HDR10","audio_tracks_json":"[{\"index\":1,\"codec\":\"eac3\",\"channels\":6,\"language\":\"eng\",\"title\":\"Secret Commentary\"},{\"index\":2,\"codec\":\"aac\",\"channels\":2,\"language\":null}]","subtitle_tracks_json":"[{\"index\":3,\"codec\":\"subrip\"}]"}}
{"type":"grant_row","file":{"id":2,"path":"/media/Movies/Secret Other/b.mp4","container":"mov","size_bytes":4000000000,"duration_secs":5400,"video_codec":"h264","video_height":1080,"video_profile":"High","video_codec_tag":"avc1","hdr_format":null,"audio_tracks_json":"[]","subtitle_tracks_json":"[]"}}
{"type":"grant_row","file":{"id":5,"path":"/media/tv_shows/Secret Show/e.mkv","container":"matroska","size_bytes":1000000000,"duration_secs":2400,"video_codec":"hevc","video_height":1080,"video_profile":"Main","video_codec_tag":null,"hdr_format":null,"audio_tracks_json":"not json","subtitle_tracks_json":"[]"}}
{"type":"grant_row","file":{"id":7,"path":"/media/tv_shows/Secret Show/g.mkv","container":"matroska","size_bytes":2000000000,"duration_secs":4800,"video_codec":"h264","video_height":1080,"video_profile":"High","video_codec_tag":null,"hdr_format":null,"audio_tracks_json":"[]","subtitle_tracks_json":"[]"}}'
got_rows=$(grep '"type":"grant_row"' "$tmp/rows.jsonl")
[[ "$got_rows" == "$want_rows" ]] || { diff <(echo "$want_rows") <(echo "$got_rows") >&2 || true; fail "grant rows"; }
ok "--grant-rows adds the rows a grant sends"

# No Plex and no auth database: Emerald's own state, and a note saying so.
PLEX_DB="$tmp/none.db" SERVER_DB="$tmp/none.db" TZ=Etc/GMT+5 ./export-watch-history.sh > "$tmp/bare.jsonl" 2> "$tmp/err"
head -1 "$tmp/bare.jsonl" | grep -q '"tz_offset_secs":-18000,"sources":\["emerald_state"\]' || fail "bare meta: $(head -1 "$tmp/bare.jsonl")"
grep -q 'without platforms' "$tmp/err" || fail "no note about the missing device table"
[[ "$(grep -c '"type":"play"' "$tmp/bare.jsonl")" == 4 ]] || fail "bare plays: $(grep -c '"type":"play"' "$tmp/bare.jsonl")"
[[ "$(grep -c '"type":"member"' "$tmp/bare.jsonl")" == 3 ]] || fail "bare members"
grep -q '"member":"m2","file_id":1,"at":1772395200,"position_secs":0,"duration_secs":6000,"completed":true,"source":"emerald_state"' "$tmp/bare.jsonl" \
  || fail "the state row Plex would have explained is exported when Plex is absent"
ok "Emerald alone"

sqlite3 "$PLEX_DB" "DROP TABLE metadata_item_views"
./export-watch-history.sh > "$tmp/old.jsonl" 2> "$tmp/err"
grep -q 'no metadata_item_views' "$tmp/err" || fail "no note about the missing Plex table"
head -1 "$tmp/old.jsonl" | grep -q '"sources":\["emerald_state"\]' || fail "sources without the Plex table"
ok "a Plex without a view log"

if MEDIA_DB="$tmp/none.db" ./export-watch-history.sh > /dev/null 2>&1; then fail "a missing media.db passed"; fi
if ./export-watch-history.sh --bogus > /dev/null 2>&1; then fail "an unknown flag passed"; fi
ok "bad input is refused"
echo "all passed"
