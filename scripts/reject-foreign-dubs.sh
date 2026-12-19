#!/usr/bin/env bash
# Move out a library file whose untagged audio is not English, blocklist the
# release that brought it in, and search for another. Runs on the NAS from
# cron, hourly, after media-core's spoken-language gate (lang_gate.rs) has
# listened to new imports.
#
# A file goes only when all of these hold: its sampled audio track is
# untagged, all three windows were heard as a language other than English,
# the title's TMDB original language is English, and no audio track in the
# file is tagged English. On the gate's 294 flags of 2026-12-18 that took the
# 11 real dubs and nothing else. Tagged files stay with a person: every tagged
# flag with three foreign windows was foreign dialogue in an English title
# (Shogun, Fantasia), and Sonarr's import guard already reads tags.
#
# Order per file: manifest line, move to the quarantine, rescan (so the slot is
# empty), mark the grab failed (blocklists the release), search. More than
# MAX_PER_RUN candidates stops the run before anything moves.
set -euo pipefail

appdata=/mnt/user/appdata
db="${MEDIA_DB:-$appdata/exchange-backend/media-core-db/media.db}"
data="${DATA_ROOT:-/mnt/user/data}"
box="${QUARANTINE:-$data/quarantine/foreign-dub-auto}"
max="${MAX_PER_RUN:-10}"
pause="${COMMAND_POLL:-3}"
manifest="$box/manifest.tsv"

# arr <app> <method> <api path> [json body]: the API key is read inside the
# container and never leaves it.
arr() {
  local base
  case "$1" in
    sonarr) base=http://localhost:8989/tv/api/v3 ;;
    radarr) base=http://localhost:7878/movies/api/v3 ;;
  esac
  docker exec -i "$1" sh -c 'k=$(sed -n "s:.*<ApiKey>\(.*\)</ApiKey>.*:\1:p" /config/config.xml)
    if [ -n "$3" ]; then
      printf %s "$3" | curl -fsS --max-time 60 -X "$1" -H "X-Api-Key: $k" \
        -H "Content-Type: application/json" --data-binary @- "$2"
    else
      curl -fsS --max-time 60 -X "$1" -H "X-Api-Key: $k" "$2"
    fi' _ "$2" "$base$3" "${4:-}"
}

# run_command <app> <json>: start an arr command and wait until it has finished.
run_command() {
  local id status
  id=$(arr "$1" POST /command "$2" | jq -r .id) || return 1
  for _ in $(seq 1 60); do
    status=$(arr "$1" GET "/command/$id" | jq -r .status) || return 1
    case "$status" in
      completed) return 0 ;;
      failed | aborted | cancelled) return 1 ;;
    esac
    sleep "$pause"
  done
  return 1
}

# reject <media-core path>: one file, in the order above.
reject() {
  local path=$1 src="$data$1" arr_path="/data$1" app owner hist file_id
  local episodes='[]' rescan search grabs release dst
  case "$path" in
    /media/tv_shows/*) app=sonarr ;;
    /media/[Mm]ovies/*) app=radarr ;;
    *) echo "skip $path: not in a library an arr app manages"; return 1 ;;
  esac
  if [[ "$app" == sonarr ]]; then
    owner=$(arr sonarr GET /series | jq -r --arg p "$arr_path" \
      'map(select(.path as $root | $p | startswith($root + "/"))) | .[0].id // empty') || owner=
    [[ -n "$owner" ]] || { echo "skip $path: Sonarr has no series for it"; return 1; }
    file_id=$(arr sonarr GET "/episodefile?seriesId=$owner" | jq -r --arg p "$arr_path" \
      'map(select(.path == $p)) | .[0].id // empty') || file_id=
    if [[ -n "$file_id" ]]; then
      episodes=$(arr sonarr GET "/episode?episodeFileId=$file_id" | jq -c 'map(.id)') || episodes='[]'
    fi
    hist=$(arr sonarr GET "/history/series?seriesId=$owner") || { echo "skip $path: no Sonarr history"; return 1; }
    rescan="{\"name\":\"RescanSeries\",\"seriesId\":$owner}"
    search="{\"name\":\"EpisodeSearch\",\"episodeIds\":$episodes}"
  else
    owner=$(arr radarr GET /movie | jq -r --arg p "$arr_path" \
      'map(select(.path as $root | $p | startswith($root + "/"))) | .[0].id // empty') || owner=
    [[ -n "$owner" ]] || { echo "skip $path: Radarr has no movie for it"; return 1; }
    episodes="[$owner]"
    hist=$(arr radarr GET "/history/movie?movieId=$owner") || { echo "skip $path: no Radarr history"; return 1; }
    rescan="{\"name\":\"RescanMovie\",\"movieId\":$owner}"
    search="{\"name\":\"MoviesSearch\",\"movieIds\":[$owner]}"
  fi
  # The grab(s) whose download was imported as this very file.
  grabs=$(jq -r --arg p "$arr_path" '
    (map(select(.eventType == "downloadFolderImported" and .data.importedPath == $p)
      | .downloadId | select(. != null)) | unique) as $ids
    | .[] | select(.eventType == "grabbed" and (.downloadId | IN($ids[]))) | .id' <<< "$hist")
  release=$(jq -r --arg p "$arr_path" '
    map(select(.eventType == "downloadFolderImported" and .data.importedPath == $p))
    | .[0].sourceTitle // ""' <<< "$hist")

  dst="$box${path#/media}"
  [[ ! -e "$dst" ]] || dst="$dst.$(date -u +%Y%m%dT%H%M%S)"
  mkdir -p "$(dirname "$dst")"
  printf '%s\t%s\t%s\t%s\t%s\t%s\n' "$(date -u +%FT%TZ)" "$src" "$dst" "$app" "$release" \
    "${grabs//$'\n'/ }" >> "$manifest"
  mv -n "$src" "$dst"
  [[ ! -e "$src" && -e "$dst" ]] || { echo "skip $path: the move did not happen"; return 1; }

  run_command "$app" "$rescan" || echo "warn $path: the rescan did not finish"
  for grab in $grabs; do
    arr "$app" POST "/history/failed/$grab" > /dev/null || echo "warn $path: grab $grab not marked failed"
  done
  if [[ -n "$grabs" && "$episodes" != '[]' ]]; then
    arr "$app" POST /command "$search" > /dev/null || { echo "warn $path: search not started"; return 1; }
    echo "rejected $path ($release): release blocklisted, searching"
  else
    echo "rejected $path: no grab on record, nothing blocklisted or searched"
  fi
}

found=$(sqlite3 -bail "file:${db// /%20}?mode=ro" <<'SQL'
.timeout 10000
SELECT f.path FROM media_language_checks c JOIN media_files f ON f.id = c.file_id
WHERE c.verdict = 'untagged_foreign' AND c.original_language = 'en'
  AND c.size_bytes = f.size_bytes AND c.mtime = f.mtime
  AND (SELECT count(*) FROM json_each(c.windows_json)
       WHERE coalesce(json_extract(value, '$.language'), 'en') <> 'en') >= 3
  AND NOT EXISTS (SELECT 1 FROM json_each(coalesce(f.audio_tracks_json, '[]'))
       WHERE lower(json_extract(value, '$.language')) IN ('eng', 'en'))
ORDER BY f.id;
SQL
)
# A file already moved stays in the index until the next scan.
paths=()
while IFS= read -r path; do
  if [[ -n "$path" && -e "$data$path" ]]; then paths+=("$path"); fi
done <<< "$found"

stamp() { date -u +%FT%TZ; }
if ((${#paths[@]} == 0)); then
  echo "$(stamp) candidates 0"
  exit 0
fi
if ((${#paths[@]} > max)); then
  echo "$(stamp) candidates ${#paths[@]} over the limit of $max: nothing moved, a person should look" >&2
  printf '  %s\n' "${paths[@]}" >&2
  exit 1
fi

mkdir -p "$box"
[[ -s "$manifest" ]] || printf 'moved_at\tsource\tdestination\tapp\trelease\tfailed_grabs\n' > "$manifest"
rejected=0 failed=0
for path in "${paths[@]}"; do
  if reject "$path"; then rejected=$((rejected + 1)); else failed=$((failed + 1)); fi
done
echo "$(stamp) candidates ${#paths[@]} rejected $rejected failed $failed"
((failed == 0))
