#!/usr/bin/env bash
# Runs preencode-refresh.sh against a throwaway media.db and a stand-in docker.
set -euo pipefail
cd "$(dirname "$0")"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
export MEDIA_DB="$tmp/media.db" SERVER_DB="$tmp/none.db" PLEX_DB="$tmp/none.db" PLEX_SYNC_DIR="$tmp" TZ=UTC
export CALLS="$tmp/calls" STDIN_COPY="$tmp/stdin" FEATURE="$tmp/feature"
mkdir "$tmp/bin"
# docker exec [-i] <container> <command...>: logs the call; `sh -c` answers
# whether the feature is on, `preencode-plan` keeps what it was fed.
cat > "$tmp/bin/docker" <<'SH'
#!/usr/bin/env bash
echo "$*" >> "$CALLS"
[[ "$1" == exec ]] || exit 64
shift; [[ "$1" != -i ]] || shift
shift
case "$1" in
  sh) [[ -e "$FEATURE" ]] ;;
  preencode-plan) cat > "$STDIN_COPY"; echo "preencode-plan: 1 titles queued" ;;
  *) exit 64 ;;
esac
SH
chmod +x "$tmp/bin/docker"
export PATH="$tmp/bin:$PATH"

fail() { echo "FAIL $1" >&2; exit 1; }
ok() { echo "ok $1"; }

sqlite3 "$MEDIA_DB" "
CREATE TABLE media_files (id INTEGER PRIMARY KEY, path TEXT, size_bytes INTEGER, mtime TEXT, container TEXT,
  duration_secs INTEGER, video_codec TEXT, video_height INTEGER, video_profile TEXT, video_codec_tag TEXT,
  hdr_format TEXT, audio_tracks_json TEXT, subtitle_tracks_json TEXT, scanned_at TEXT);
CREATE TABLE movies (id INTEGER PRIMARY KEY, title TEXT, added_at TEXT, file_id INTEGER);
CREATE TABLE episodes (id INTEGER PRIMARY KEY, show_id INTEGER, season INTEGER, episode INTEGER, title TEXT, file_id INTEGER);
CREATE TABLE media_watch_state (sub TEXT NOT NULL, media_kind TEXT NOT NULL, media_id INTEGER NOT NULL,
  position_secs INTEGER NOT NULL DEFAULT 0, duration_secs INTEGER, watched_at TEXT NOT NULL,
  completed INTEGER NOT NULL DEFAULT 0, PRIMARY KEY (sub, media_kind, media_id));
INSERT INTO media_files VALUES (1,'/media/a.mkv',5,'2026-01-01T00:00:00+00:00','matroska',60,'hevc',1080,'Main',NULL,NULL,'[]','[]','2026-01-01T00:00:00+00:00');
INSERT INTO movies VALUES (11,'A','2026-01-03T00:00:00+00:00',1);"

./preencode-refresh.sh > "$tmp/out" 2>&1 || fail "feature off is not an error"
[[ ! -s "$tmp/out" && ! -e "$STDIN_COPY" ]] || fail "feature off is quiet and plans nothing"
# shellcheck disable=SC2016  # the literal text the script passes to the container
[[ "$(cat "$CALLS")" == 'exec exchange-transcoder sh -c [ -n "${TRANSCODER_PREENCODE_DIR:-}" ]' ]] || fail "asked: $(cat "$CALLS")"
ok "does nothing while pre-encoding is off"

touch "$FEATURE"
TRANSCODER_CONTAINER=tx ./preencode-refresh.sh --dry-run > "$tmp/out" 2>&1 || fail "refresh: $(cat "$tmp/out")"
[[ "$(tail -1 "$CALLS")" == "exec -i tx preencode-plan --dry-run" ]] || fail "ran: $(tail -1 "$CALLS")"
grep -q '"type":"meta"' "$STDIN_COPY" || fail "the planner was not fed the export"
grep -q '"type":"grant_row","file":{"id":1,"path":"/media/a.mkv"' "$STDIN_COPY" || fail "no grant rows"
grep -q '1 titles queued' "$tmp/out" || fail "the planner's report is not passed on"
ok "feeds the export with grant rows to preencode-plan in the container"

rm "$STDIN_COPY"
if MEDIA_DB="$tmp/missing.db" ./preencode-refresh.sh > "$tmp/out" 2>&1; then fail "a failed export passed"; fi
[[ ! -e "$STDIN_COPY" ]] || fail "a failed export still reached the planner"
ok "a failed export leaves the queue alone"
echo "all passed"
