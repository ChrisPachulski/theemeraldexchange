#!/usr/bin/env bash
# Runs grade-preencode.sh against a throwaway media.db and a stand-in docker.
set -euo pipefail
cd "$(dirname "$0")"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
export MEDIA_DB="$tmp/media.db" SERVER_DB="$tmp/none.db" PLEX_DB="$tmp/none.db" PLEX_SYNC_DIR="$tmp" TZ=UTC
export PREENCODE_DIR_HOST="$tmp/store" CALLS="$tmp/calls" SEEN="$tmp/seen" MODE="$tmp/mode" TMPDIR="$tmp/work"
mkdir "$tmp/bin" "$tmp/store" "$tmp/work"
# docker inspect: names the running container's image. docker run: finds the
# -v mount, records what was in it, and prints what $MODE says.
cat > "$tmp/bin/docker" <<'SH'
#!/usr/bin/env bash
echo "$*" >> "$CALLS"
case "$1" in
  inspect) [[ ! -e "$MODE.nocontainer" ]] || exit 1; echo "sha256:feedbeef" ;;
  rm) ;;
  run)
    while (($#)); do [[ "$1" == -v ]] && { mount="${2%%:*}"; break; }; shift; done
    { echo "$mount"; ls "$mount"; stat -c %a "$(dirname "$mount")"; head -c 15 "$mount/history.jsonl"; } > "$SEEN"
    case "$(cat "$MODE" 2>/dev/null)" in
      fail) exit 3 ;;
      leak) echo '{"status":"ok","held_out":[{"at":1772395200}]}' ;;
      *) printf '{\n  "status": "ok",\n  "held_out": [{"budget_gb": 25, "hit_rate": 0.5}]\n}\n' ;;
    esac ;;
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
INSERT INTO media_files VALUES (1,'/media/Secret Film/a.mkv',5,'2026-01-01T00:00:00+00:00','matroska',60,'hevc',1080,'Main',NULL,NULL,'[]','[]','2026-01-01T00:00:00+00:00');
INSERT INTO movies VALUES (11,'Secret Film','2026-01-03T00:00:00+00:00',1);
INSERT INTO media_watch_state VALUES ('plex:9','movie',11,0,60,'2026-03-01T20:00:00+00:00',1);"

out="$tmp/results.json"
printed=$(./grade-preencode.sh --out "$out" 2> "$tmp/err") || fail "grade: $(cat "$tmp/err")"
[[ "$printed" == "$(cat "$out")" && "$printed" == *'"hit_rate": 0.5'* ]] || fail "results not written and printed: $printed"
run=$(grep '^run ' "$CALLS")
for want in '--rm' '--network none' '--read-only' '--cap-drop ALL' 'no-new-privileges' '--cpus 2' '--cpu-shares 2' \
  ':/in:ro' '--entrypoint sh sha256:feedbeef' 'nice -n 19' 'ionice -c 3' \
  'preencode-replay summary --history /in/history.jsonl --holdout-weeks 4 --budget-gb 100'; do
  [[ "$run" == *"$want"* ]] || fail "docker run lacks '$want': $run"
done
if grep -q '^exec ' "$CALLS" || [[ "$run" == *exchange-transcoder* ]]; then fail "ran in the live container: $run"; fi
[[ "$run" != *plays.jsonl* ]] || fail "fed a play log that does not exist"
[[ "$(head -1 "$CALLS")" == "inspect --format {{.Image}} exchange-transcoder" ]] || fail "image lookup: $(head -1 "$CALLS")"
ok "replays in a throwaway container: no network, read-only, capped, lowest priority"

mount=$(sed -n 1p "$SEEN")
[[ "$(sed -n 2p "$SEEN")" == history.jsonl && "$(sed -n 3p "$SEEN")" == 700 ]] || fail "mount: $(cat "$SEEN")"
[[ "$(sed -n 4p "$SEEN")" == '{"type":"meta",' ]] || fail "the container was not given the export"
[[ ! -e "$mount" && -z "$(ls -A "$tmp/work")" ]] || fail "the exported history was left behind"
if grep -rq 'Secret\|plex:9' "$out" "$tmp/err"; then fail "a title or a sub got out"; fi
ok "the history is private while it exists and gone afterwards"

echo '{"ts":1}' > "$tmp/store/plays.jsonl"
PREENCODE_GRADE_IMAGE=img:test PREENCODE_GRADE_CPUS=1.5 ./grade-preencode.sh --out "$out" --holdout-weeks 6 --budget-gb 50 > /dev/null 2>&1 \
  || fail "second run"
run=$(grep '^run ' "$CALLS" | tail -1)
[[ "$run" == *'--entrypoint sh img:test'* && "$run" == *'--cpus 1.5'* ]] || fail "overrides: $run"
[[ "$run" == *'--holdout-weeks 6 --budget-gb 50 --transcode-log /in/plays.jsonl' ]] || fail "flags: $run"
[[ "$(sed -n 2,3p "$SEEN" | tr '\n' ' ')" == "history.jsonl plays.jsonl " ]] || fail "play log not mounted: $(cat "$SEEN")"
[[ "$(grep -c '^inspect' "$CALLS")" == 1 ]] || fail "looked the image up despite the override"
ok "image, CPUs, weeks and budget are overridable; the play log is fed in when there is one"

rm "$out"
echo fail > "$MODE"
if ./grade-preencode.sh --out "$out" > /dev/null 2>&1; then fail "a failed replay passed"; fi
echo leak > "$MODE"
if ./grade-preencode.sh --out "$out" > "$tmp/stdout" 2> "$tmp/err"; then fail "results with a timestamp passed"; fi
[[ ! -e "$out" && ! -s "$tmp/stdout" ]] || fail "leaky results were written or printed"
grep -q 'looks like an id' "$tmp/err" || fail "no explanation: $(cat "$tmp/err")"
[[ -z "$(ls -A "$tmp/work")" ]] || fail "temp files left after a failure"
ok "a failed replay, or results holding an id or a time, write nothing"

rm "$MODE"; : > "$CALLS"
if MEDIA_DB="$tmp/missing.db" ./grade-preencode.sh --out "$out" > /dev/null 2>&1; then fail "a failed export passed"; fi
! grep -q '^run ' "$CALLS" || fail "replayed without an export"
touch "$MODE.nocontainer"
if ./grade-preencode.sh --out "$out" > /dev/null 2> "$tmp/err"; then fail "no image passed"; fi
grep -q 'PREENCODE_GRADE_IMAGE' "$tmp/err" || fail "no hint about the image"
if ./grade-preencode.sh --bogus > /dev/null 2>&1; then fail "an unknown flag passed"; fi
[[ ! -e "$out" ]] || fail "results written on a failure"
ok "bad input is refused"
echo "all passed"
