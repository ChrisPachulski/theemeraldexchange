#!/usr/bin/env bash
# Runs reject-foreign-dubs.sh against a throwaway index, library and stand-in
# Sonarr and Radarr.
set -euo pipefail
cd "$(dirname "$0")"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
export MEDIA_DB="$tmp/media.db" DATA_ROOT="$tmp/data" COMMAND_POLL=0
export QUARANTINE="$tmp/data/quarantine/auto"
mkdir -p "$tmp/bin"
# docker exec -i <app> sh -c <script> _ <method> <url> [body]: answers from
# fixtures and logs every call.
cat > "$tmp/bin/docker" <<'SH'
#!/usr/bin/env bash
app=$3 method=$8 url=$9 body=${10:-}
echo "$app $method ${url#*/api/v3} $body" >> "$CALLS"
case "$method ${url#*/api/v3}" in
  "GET /series") echo '[{"id":6,"path":"/data/media/tv_shows/Other"},{"id":7,"path":"/data/media/tv_shows/Taz"}]' ;;
  "GET /episodefile?seriesId=7") echo '[{"id":70,"path":"/data/media/tv_shows/Taz/S1/e07.avi"}]' ;;
  "GET /episode?episodeFileId=70") echo '[{"id":700},{"id":701}]' ;;
  "GET /history/series?seriesId=7") echo '[
    {"id":900,"eventType":"grabbed","downloadId":"OLD","sourceTitle":"Taz.S01E07.English"},
    {"id":901,"eventType":"grabbed","downloadId":"D1","sourceTitle":"Taz.S01E07.Yonidan"},
    {"id":902,"eventType":"downloadFolderImported","downloadId":"D1","sourceTitle":"Taz.S01E07.Yonidan",
     "data":{"importedPath":"/data/media/tv_shows/Taz/S1/e07.avi"}},
    {"id":903,"eventType":"grabbed","downloadId":"D2","sourceTitle":"Taz.S01E08.Fine"}]' ;;
  "GET /movie") echo '[{"id":5,"path":"/data/media/Movies/Dub (1990)"}]' ;;
  "GET /history/movie?movieId=5") echo '[]' ;;
  "POST /command") echo '{"id":1}' ;;
  "GET /command/1") echo '{"status":"completed"}' ;;
  "POST /history/failed/"*) echo '{}' ;;
  *) exit 22 ;;
esac
SH
chmod +x "$tmp/bin/docker"
export PATH="$tmp/bin:$PATH" CALLS="$tmp/calls"

w() { printf '[{"language":"%s"},{"language":"%s"},{"language":"%s"}]' "$@"; }
eng='[{"language":"eng"}]'
sqlite3 "$MEDIA_DB" "
CREATE TABLE media_files (id INTEGER PRIMARY KEY, path TEXT, size_bytes INTEGER, mtime TEXT, audio_tracks_json TEXT);
CREATE TABLE media_language_checks (file_id INTEGER PRIMARY KEY, size_bytes INTEGER, mtime TEXT,
  original_language TEXT, verdict TEXT, windows_json TEXT);
INSERT INTO media_files VALUES
  (1,'/media/tv_shows/Taz/S1/e07.avi',1,'t','[{\"language\":null}]'),
  (2,'/media/tv_shows/Taz/S1/e08.avi',1,'t','[]'),
  (3,'/media/tv_shows/Taz/S1/e09.avi',1,'t','$eng'),
  (4,'/media/tv_shows/Jade/S1/e01.mp4',1,'t','[]'),
  (5,'/media/tv_shows/Taz/S1/e10.avi',2,'t','[]'),
  (6,'/media/tv_shows/Taz/S1/e11.avi',1,'t','[]'),
  (7,'/media/Movies/Dub (1990)/Dub.mkv',1,'t','[]');
INSERT INTO media_language_checks VALUES
  (1,1,'t','en','untagged_foreign','$(w he he he)'),
  (2,1,'t','en','untagged_foreign','$(w he en he)'),
  (3,1,'t','en','untagged_foreign','$(w he he he)'),
  (4,1,'t','zh','untagged_foreign','$(w zh zh zh)'),
  (5,1,'t','en','untagged_foreign','$(w he he he)'),
  (6,1,'t','en','mismatch','$(w ja ja ja)'),
  (7,1,'t','en','untagged_foreign','$(w nl nl nl)');"
for id in 1 2 3 4 5 6 7; do
  path=$(sqlite3 "$MEDIA_DB" "SELECT path FROM media_files WHERE id=$id")
  mkdir -p "$(dirname "$DATA_ROOT$path")" && echo "$id" > "$DATA_ROOT$path"
done
fail() { echo "FAIL $1" >&2; exit 1; }

MAX_PER_RUN=1 ./reject-foreign-dubs.sh > "$tmp/log" 2>&1 && fail "ran over the limit"
[[ ! -e "$tmp/calls" && -e "$DATA_ROOT/media/tv_shows/Taz/S1/e07.avi" ]] || fail "moved something over the limit"
echo "ok more candidates than the limit moves nothing"

./reject-foreign-dubs.sh > "$tmp/log" 2>&1 || fail "run failed: $(cat "$tmp/log")"
grep -q "candidates 2 rejected 2 failed 0" "$tmp/log" || fail "picked the wrong files: $(cat "$tmp/log")"
[[ ! -e "$DATA_ROOT/media/tv_shows/Taz/S1/e07.avi" && "$(cat "$QUARANTINE/tv_shows/Taz/S1/e07.avi")" == 1 ]] ||
  fail "the episode was not moved to the quarantine"
[[ ! -e "$DATA_ROOT/media/Movies/Dub (1990)/Dub.mkv" ]] || fail "the movie was not moved"
for id in 2 3 4 5 6; do
  [[ -n "$(find "$DATA_ROOT/media" -type f -exec grep -lx "$id" {} +)" ]] || fail "moved file $id"
done
echo "ok moves only untagged, three-window, English-original files with no English track"

expected="sonarr POST /command {\"name\":\"RescanSeries\",\"seriesId\":7}
sonarr GET /command/1 
sonarr POST /history/failed/901 
sonarr POST /command {\"name\":\"EpisodeSearch\",\"episodeIds\":[700,701]}"
[[ "$(grep -v ' GET /series\| GET /episode\| GET /history' "$CALLS" | grep '^sonarr')" == "$expected" ]] ||
  fail "Sonarr calls: $(cat "$CALLS")"
grep -q "radarr POST /history/failed\|MoviesSearch" "$CALLS" && fail "searched a movie with no grab to blocklist"
grep -q "radarr POST /command {\"name\":\"RescanMovie\",\"movieId\":5}" "$CALLS" || fail "movie not rescanned"
echo "ok rescans, blocklists only the grab that brought the file, then searches"

(($(wc -l < "$QUARANTINE/manifest.tsv") == 3)) || fail "manifest: $(cat "$QUARANTINE/manifest.tsv")"
grep -q "	sonarr	Taz.S01E07.Yonidan	901$" "$QUARANTINE/manifest.tsv" || fail "manifest line: $(cat "$QUARANTINE/manifest.tsv")"
echo "ok the manifest records where each file went and which release brought it"

rm "$CALLS"
./reject-foreign-dubs.sh | grep -q "candidates 0$" || fail "second run did something"
[[ ! -e "$CALLS" ]] || fail "second run called an arr app"
echo "ok a second run has nothing to do"
