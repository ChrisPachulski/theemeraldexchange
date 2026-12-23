#!/bin/bash
# Runs export-recommender-snapshot.sh against throwaway databases: a
# recommender database mid-write, a media-core database, a Plex library and
# stand-ins for Radarr and Sonarr. Every id and member is made up.
set -euo pipefail
here="$(cd -- "$(dirname -- "$0")" && pwd)"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
export="$here/export-recommender-snapshot.sh"
src="$tmp/app data"
out="$tmp/snap shot"
mkdir -p "$src/exchange-backend/recommender-db" "$src/exchange-backend/media-core-db" \
  "$src/exchange-backend/data" "$src/exchange-backend/plex-sync" "$src/plex" "$tmp/bin"

fail() { echo "FAIL: $1" >&2; exit 1; }
ok() { echo "ok $1"; }
# json <file> <sqlite expression over j>: evaluates it on the file's JSON.
json() { sqlite3 :memory: "SELECT $2 FROM (SELECT CAST(readfile('$1') AS TEXT) AS j);"; }
expect() { [[ "$2" == "$3" ]] || fail "$1: got '$2', want '$3'"; ok "$1"; }

exchange="$src/exchange-backend/recommender-db/exchange.db"
sqlite3 "$exchange" "
PRAGMA journal_mode=WAL;
CREATE TABLE titles (tmdb_id INTEGER, kind TEXT, title TEXT);
CREATE TABLE user_feedback (sub TEXT, kind TEXT, tmdb_id INTEGER, signal TEXT, ts TEXT);
CREATE TABLE rec_log (id INTEGER PRIMARY KEY, sub TEXT, kind TEXT, tmdb_id INTEGER, ts TEXT);
CREATE TABLE rec_outcomes (rec_id INTEGER, outcome TEXT, ts TEXT);
CREATE TABLE tuner_report (id INTEGER PRIMARY KEY, created_at TEXT, message TEXT);
INSERT INTO tuner_report VALUES (1, '2030-02-01T03:30:00Z', 'early'), (2, '2030-03-05T03:30:00Z', 'saw the sealed days');
INSERT INTO titles VALUES (901, 'movie', 'One'), (902, 'tv', 'Two');
INSERT INTO user_feedback VALUES
  ('local:a', 'movie', 901, 'clicked', '2030-01-05T12:00:00.000000+00:00'),
  ('local:a', 'tv', 902, 'dislike', '2030-03-09T12:00:00.000000+00:00'),
  ('local:a', 'tv', 903, 'shown', '2031-01-01T00:00:00.000000+00:00');
INSERT INTO rec_log VALUES (1, 'local:a', 'movie', 901, '2030-01-04T09:00:00+00:00');
INSERT INTO rec_outcomes VALUES (1, 'clicked', '2030-01-05T12:00:00+00:00');" > /dev/null
# A writer holds the database open with pages still in its write-ahead log.
mkfifo "$tmp/hold"
sqlite3 "$exchange" < "$tmp/hold" > /dev/null &
writer=$!
exec 9> "$tmp/hold"
echo "PRAGMA wal_autocheckpoint=0; INSERT INTO titles VALUES (904, 'movie', 'Late');" >&9
for _ in 1 2 3 4 5 6 7 8 9 10; do [[ -s "$exchange-wal" ]] && break; sleep 0.2; done
[[ -s "$exchange-wal" ]] || fail "the fixture has no write-ahead log"

media="$src/exchange-backend/media-core-db/media.db"
sqlite3 "$media" "
CREATE TABLE media_files (id INTEGER PRIMARY KEY, path TEXT);
CREATE TABLE movies (id INTEGER PRIMARY KEY, tmdb_id INTEGER, title TEXT, added_at TEXT, file_id INTEGER);
CREATE TABLE shows (id INTEGER PRIMARY KEY, tmdb_id INTEGER, title TEXT, added_at TEXT);
CREATE TABLE episodes (id INTEGER PRIMARY KEY, show_id INTEGER, file_id INTEGER);
CREATE TABLE media_watch_state (sub TEXT, media_kind TEXT, media_id INTEGER, position_secs INTEGER,
  duration_secs INTEGER, watched_at TEXT, completed INTEGER);
INSERT INTO media_files VALUES (1, '/media/Movies/One.mkv'), (2, '/media/Movies/No Id.mkv'),
  (3, '/media/tv/Two/S01E01E02.mkv'), (4, '/media/tv/Two/S01E03.mkv'), (5, '/media/Movies/Five.mkv');
INSERT INTO movies VALUES (11, 901, 'One', '2029-12-01T08:00:00+00:00', 1),
  (12, NULL, 'No Id', '2029-12-01T08:00:00+00:00', 2), (15, 905, 'Five', '2030-02-01T08:00:00.5+00:00', 5);
INSERT INTO shows VALUES (20, 902, 'Two', '2029-11-01T08:00:00+00:00');
INSERT INTO episodes VALUES (21, 20, 3), (22, 20, 3), (23, 20, 4);
INSERT INTO media_watch_state VALUES
  ('local:a', 'movie', 11, 0, 100, '2030-01-06T20:00:00.123+00:00', 1),
  ('local:a', 'movie', 12, 0, 100, '2030-01-07T20:00:00+00:00', 1),
  ('local:a', 'episode', 21, 70, 100, '2030-01-08T21:00:00+01:00', 0),
  ('local:a', 'episode', 23, 30, 100, '2030-01-09T20:00:00+00:00', 0),
  ('local:b', 'movie', 15, 0, 100, '2030-02-02T20:00:00+00:00', 1);"

plex="$src/plex/com.plexapp.plugins.library.db"
sqlite3 "$plex" "
CREATE TABLE metadata_items (id INTEGER PRIMARY KEY, guid TEXT, metadata_type INTEGER, deleted_at INTEGER);
CREATE TABLE media_items (id INTEGER PRIMARY KEY, metadata_item_id INTEGER);
CREATE TABLE media_parts (id INTEGER PRIMARY KEY, media_item_id INTEGER, file TEXT, deleted_at INTEGER);
CREATE TABLE metadata_item_settings (account_id INTEGER, guid TEXT, view_count INTEGER, view_offset INTEGER,
  last_viewed_at dt_integer(8));
CREATE TABLE metadata_item_views (id INTEGER PRIMARY KEY, account_id INTEGER, guid TEXT, viewed_at dt_integer(8));
INSERT INTO metadata_items VALUES (1, 'g1', 1, NULL), (3, 'g3', 4, NULL), (5, 'g5', 1, NULL), (9, 'g9', 1, NULL);
INSERT INTO media_items VALUES (1, 1), (3, 3), (5, 5), (9, 9);
INSERT INTO media_parts VALUES (1, 1, '/data/media/Movies/One.mkv', NULL),
  (3, 3, '/data/media/tv/Two/S01E01E02.mkv', NULL), (5, 5, '/data/media/Movies/Five.mkv', NULL),
  (9, 9, '/elsewhere/Nine.mkv', NULL);
-- Account 1 is member a, 7 is nobody the app knows. 1893456000 = 2030-01-01T00:00:00Z.
INSERT INTO metadata_item_settings VALUES
  (1, 'g5', 1, 0, 1893456000 + 86400 * 40),
  (1, 'g3', 0, 30000, 1893456000 + 86400 * 41),
  (1, 'g1', 0, 90000, 1893456000 + 86400 * 42),
  (1, 'g9', 1, 0, 1893456000 + 86400 * 43),
  (7, 'g1', 1, 0, 1893456000 + 86400 * 44),
  (1, 'g5', 1, 0, NULL);
INSERT INTO metadata_item_views VALUES (1, 1, 'g5', 1893456000 + 86400 * 10),
  (2, 1, 'g5', 1893456000 + 86400 * 40), (3, 7, 'g5', 1893456000 + 86400 * 11);"
printf '# member  plex account\nlocal:a 1\n' > "$src/exchange-backend/plex-sync/members"

echo '{"local:a": {"movie": {"liked": [{"id": 901, "title": "One"}], "disliked": []}, "tv": {"liked": [], "disliked": [{"id": 902}]}}}' \
  > "$src/exchange-backend/data/user-feedback.json"
echo '{"movie": [], "tv": [{"id": 902, "title": "Two"}]}' > "$src/exchange-backend/data/rejections.json"
printf 'OTHER=1\nRADARR_API_KEY="radarr-key"\nSONARR_API_KEY=sonarr-key\nSONARR_URL=http://sonarr.test/tv/\n' \
  > "$src/exchange-backend/.env"

# Stands in for Radarr and Sonarr: the key must arrive on stdin, never in argv.
cat > "$tmp/bin/curl" <<'SH'
#!/bin/bash
config="$(cat)"
[[ "$*" != *key* ]] || exit 22
dest=""; prev=""
for arg in "$@"; do [[ "$prev" == -o ]] && dest="$arg"; prev="$arg"; done
url="${*: -1}"
echo "$url" >> "$CURL_CALLS"
case "$url|$config" in
  'http://127.0.0.1:7878/movies/api/v3/movie|header = "X-Api-Key: radarr-key"')
    echo '[{"tmdbId": 901, "title": "One", "added": "2029-12-01T08:00:00Z", "hasFile": true, "genres": ["Drama"]},
           {"tmdbId": 905, "title": "Five \"quoted\"", "added": "2030-02-01T08:00:00Z"},
           {"tmdbId": 0, "title": "No id", "added": "2030-02-01T08:00:00Z"},
           {"tmdbId": 906, "title": "No date"}]' > "$dest" ;;
  'http://sonarr.test/tv/api/v3/series|header = "X-Api-Key: sonarr-key"')
    echo '[{"tmdbId": 902, "tvdbId": 5, "title": "Two", "added": "2029-11-01T08:00:00Z"}]' > "$dest" ;;
  *) exit 22 ;;
esac
SH
chmod +x "$tmp/bin/curl"
export PATH="$tmp/bin:$PATH" CURL_CALLS="$tmp/calls" APPDATA="$src" PLEX_DB="$plex"
# docker is not asked about containers in this test.
printf '#!/bin/bash\nexit 1\n' > "$tmp/bin/docker"
chmod +x "$tmp/bin/docker"

sums() { find "$src" -type f ! -name '*-shm' -exec cksum {} + | sort -k 3; }
before="$(sums)"
touch "$tmp/mark"
report="$(SEAL_AFTER=2030-03-01 "$export" "$out")"
expect "the sources are untouched" "$(sums)" "$before"
exec 9>&-
wait "$writer"
expect "only the snapshot's files are written" "$(cd "$tmp" && find . -newer "$tmp/mark" -type f ! -path './app data/*' | sort | tr '\n' ' ')" \
  "./calls ./snap shot/exchange.db ./snap shot/library.json ./snap shot/plays.json ./snap shot/rejections.json ./snap shot/seal-after ./snap shot/user-feedback.json ./snap shot/working/exchange.db ./snap shot/working/library.json ./snap shot/working/plays.json ./snap shot/working/rejections.json ./snap shot/working/seal-after ./snap shot/working/user-feedback.json "

expect "the copy holds the pages that were still in the log" \
  "$(sqlite3 "file:${out// /%20}/exchange.db?immutable=1" "SELECT group_concat(tmdb_id) FROM (SELECT tmdb_id FROM titles ORDER BY 1)")" "901,902,904"
expect "and needs no log of its own" "$(sqlite3 "$out/exchange.db" "PRAGMA journal_mode")" "delete"
expect "library.json keeps the three fields, for titles with an id and a date" \
  "$(json "$out/library.json" "j")" \
  '{"movie": [{"tmdbId":901,"title":"One","added":"2029-12-01T08:00:00Z"},{"tmdbId":905,"title":"Five \"quoted\"","added":"2030-02-01T08:00:00Z"}], "tv": [{"tmdbId":902,"title":"Two","added":"2029-11-01T08:00:00Z"}]}'
cmp -s "$out/user-feedback.json" "$src/exchange-backend/data/user-feedback.json" || fail "user-feedback.json differs"
cmp -s "$out/rejections.json" "$src/exchange-backend/data/rejections.json" || fail "rejections.json differs"
ok "the gateway's lists are copied as they are"
# Emerald: the finished movie, the episode past a minute (as its show, in UTC),
# b's movie; not the title without an id, not the 30-second start. Plex, for
# account 1 only: Five finished (once, though both tables have it) and its
# earlier viewing from the history, One past a minute; not the 30-second
# start, not the file outside the library, not account 7.
expect "plays.json" "$(sqlite3 :memory: "SELECT group_concat(json_extract(value, '\$.sub') || ' ' || json_extract(value, '\$.kind') || ' '
     || json_extract(value, '\$.tmdbId') || ' ' || json_extract(value, '\$.ts'), ';')
   FROM json_each(CAST(readfile('$out/plays.json') AS TEXT));")" \
  "local:a movie 901 2030-01-06T20:00:00+00:00;local:a tv 902 2030-01-08T20:00:00+00:00;local:a movie 905 2030-01-11T00:00:00+00:00;local:b movie 905 2030-02-02T20:00:00+00:00;local:a movie 905 2030-02-10T00:00:00+00:00;local:a movie 901 2030-02-12T00:00:00+00:00"
expect "the seal is written" "$(cat "$out/seal-after")" "2030-03-01"
w="$out/working"
expect "working/: nothing in the database from the seal on" \
  "$(sqlite3 "file:${w// /%20}/exchange.db?immutable=1" "SELECT group_concat(tmdb_id) FROM user_feedback; SELECT count(*) FROM rec_log; SELECT count(*) FROM titles;" | tr '\n' ' ')" "901 1 3 "
[[ "$(grep -c '2030-03-09T12\|2031-01-01T00' "$out/exchange.db" -a)" != 0 ]] || fail "the full copy lost its sealed rows"
! grep -qa 'saw the sealed days' "$w/exchange.db" || fail "a tuner report from the sealed period is in working/"
! grep -qa '2030-03-09T12\|2031-01-01T00' "$w/exchange.db" || fail "deleted rows are still readable in working/exchange.db"
ok "working/: the deleted rows are not left in the file"
expect "working/: a title judged in the sealed period leaves the undated lists" \
  "$(json "$w/user-feedback.json" "json(j)")$(json "$w/rejections.json" "json(j)")" \
  '{"local:a":{"movie":{"liked":[{"id":901,"title":"One"}],"disliked":[]},"tv":{"liked":[],"disliked":[]}}}{"movie":[],"tv":[]}'
expect "working/: library and plays before the seal are kept" \
  "$(json "$w/library.json" "json_array_length(j, '\$.movie') || json_array_length(j, '\$.tv')")$(json "$w/plays.json" "json_array_length(j)")" "216"
for line in "user_feedback rows|3" "rec_log rows|1" "titles|3" "feedback span|2030-01-05 .. 2030-03-09" \
  "library movies|2" "library shows|1" "library added span|2029-11-01 .. 2030-02-01" "household rejections|1" \
  "plays|6" "plays from emerald|3" "plays from plex|2" "plays from plex-history|1" "members|2" \
  "plays span|2030-01-06 .. 2030-02-12" "plex accounts left out (not in $src/exchange-backend/plex-sync/members)|1" \
  "sealed after|2030-03-01"; do
  grep -qxF -- "$line" <<< "$report" || fail "the report lacks '$line': $report"
done
ok "the report counts rows and gives the date spans"
[[ "$report" != *key* ]] || fail "the report shows a key"

rm -rf "$out"
PLEX_DB=none LIBRARY_SOURCE=media-db "$export" "$out" > "$tmp/report"
[[ ! -e "$out/working" ]] || fail "a working copy without a seal"
SEAL_AFTER=2030-02-01 PLEX_DB=none "$export" "$tmp/early" > /dev/null
expect "working/: later adds and plays are cut" \
  "$(json "$tmp/early/working/library.json" "json_array_length(j, '\$.movie')")$(json "$tmp/early/working/plays.json" "json_array_length(j)")" "12"
expect "without Plex, only Emerald's plays" "$(json "$out/plays.json" "json_array_length(j)")" "3"
expect "the library from media-core's scan" "$(json "$out/library.json" "j")" \
  '{"movie":[{"tmdbId":901,"title":"One","added":"2029-12-01T08:00:00Z"},{"tmdbId":905,"title":"Five","added":"2030-02-01T08:00:00Z"}],"tv":[{"tmdbId":902,"title":"Two","added":"2029-11-01T08:00:00Z"}]}'
[[ ! -e "$out/seal-after" ]] || fail "a seal nobody asked for"
ok "no seal unless asked"

echo '{"movie": [], "tv": []}' > "$tmp/lib.json"
: > "$CURL_CALLS"
LIBRARY_JSON="$tmp/lib.json" "$export" "$out" > /dev/null
expect "a given library.json is copied, and nobody is asked" "$(cat "$out/library.json")$(cat "$CURL_CALLS")" '{"movie": [], "tv": []}'

refused() { # <name> <env assignments...>: the export must fail and leave the snapshot alone
  local name="$1"; shift
  local was; was="$(cd "$out" && find . -type f -exec cksum {} + | sort -k 3)"
  if env "$@" "$export" "$out" > /dev/null 2>&1; then fail "$name: passed"; fi
  expect "$name" "$(cd "$out" && find . -type f -exec cksum {} + | sort -k 3)" "$was"
}
refused "no API key" ENV_FILE=/nonexistent
refused "a bad seal date" SEAL_AFTER=tomorrow
refused "no Plex database" PLEX_DB="$tmp/missing.db"
refused "broken feedback JSON" USER_FEEDBACK_JSON="$tmp/calls.missing"
echo 'not json' > "$tmp/bad.json"
refused "invalid feedback JSON" USER_FEEDBACK_JSON="$tmp/bad.json"
printf '#!/bin/bash\necho false\n' > "$tmp/bin/docker"
refused "a stopped container (a backup is running)" LIBRARY_JSON="$tmp/lib.json"
echo "all export-recommender-snapshot tests passed"
