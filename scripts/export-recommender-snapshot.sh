#!/bin/bash
# Export the snapshot `eex-recommender rolling-eval` (and replay-eval) reads.
# Run it on the NAS; it only reads, and writes nothing outside <output dir>.
#
#   scripts/export-recommender-snapshot.sh <output dir>
#   SEAL_AFTER=2026-10-01 scripts/export-recommender-snapshot.sh <output dir>
#
# It writes (formats: the doc comment of crates/recommender/src/rolling_eval.rs):
#   exchange.db         a consistent copy of the recommender's database
#   library.json        {"movie": [...], "tv": [...]}, {tmdbId, title, added}
#                       from Radarr and Sonarr, as the gateway reads its library
#   user-feedback.json  the gateway's file, as is
#   rejections.json     the gateway's file, as is
#   plays.json          [{sub, kind, tmdbId, ts}]: what members played, from
#                       media-core's media_watch_state and Plex's own history
#   seal-after          only with SEAL_AFTER: the first day of the final period
#                       that rolling-eval then refuses to read outside --grader
#   working/            only with SEAL_AFTER: the same files with everything
#                       dated from that day on removed. Give this directory to
#                       whoever tunes the ranker; the one above it is the
#                       grader's.
#
# Every path can be overridden:
#   APPDATA           /mnt/user/appdata
#   EXCHANGE_DB       $APPDATA/exchange-backend/recommender-db/exchange.db
#   MEDIA_DB          $APPDATA/exchange-backend/media-core-db/media.db
#   PLEX_DB           Plex's com.plexapp.plugins.library.db (opened mode=ro);
#                     PLEX_DB=none leaves Plex out
#   PLEX_MEMBERS      $PLEX_SYNC_DIR/members, lines "<member sub> <plex account
#                     id>" (the watch sync's file); other accounts are left out
#   PLEX_MEDIA_PREFIX /data/media/   where Plex sees the library
#   MEDIA_PREFIX      /media/        where media-core sees the same files
#   USER_FEEDBACK_JSON, REJECTIONS_JSON   the gateway's data files
#   LIBRARY_JSON      copy this library.json instead of asking Radarr/Sonarr
#   LIBRARY_SOURCE    arr (default) or media-db (what media-core has on disk,
#                     dated by when it was scanned: not what the gateway sees)
#   RADARR_URL, RADARR_API_KEY, SONARR_URL, SONARR_API_KEY
#                     taken from ENV_FILE ($APPDATA/exchange-backend/.env) when
#                     not in the environment (URLs default to this machine's
#                     :7878/movies and :8989/tv); the keys never reach argv
#   MIN_PLAY_SECS     60: an unfinished title counts as played from here on
#
# Plex only keeps the latest play of a title per account in the table the
# watch sync reads; its metadata_item_views history is added when that table
# is there. media_watch_state likewise holds one row per title, dated by the
# last play.
set -euo pipefail

out="${1:?usage: export-recommender-snapshot.sh <output dir>}"
appdata="${APPDATA:-/mnt/user/appdata}"
backend="$appdata/exchange-backend"
exchange="${EXCHANGE_DB:-$backend/recommender-db/exchange.db}"
media="${MEDIA_DB:-$backend/media-core-db/media.db}"
plex="${PLEX_DB:-$appdata/Plex-Media-Server/Library/Application Support/Plex Media Server/Plug-in Support/Databases/com.plexapp.plugins.library.db}"
members="${PLEX_MEMBERS:-${PLEX_SYNC_DIR:-$backend/plex-sync}/members}"
plex_prefix="${PLEX_MEDIA_PREFIX:-/data/media/}"
media_prefix="${MEDIA_PREFIX:-/media/}"
feedback="${USER_FEEDBACK_JSON:-$backend/data/user-feedback.json}"
rejections="${REJECTIONS_JSON:-$backend/data/rejections.json}"
env_file="${ENV_FILE:-$backend/.env}"
library_source="${LIBRARY_SOURCE:-arr}"
min_play="${MIN_PLAY_SECS:-60}"

die() { echo "export-recommender-snapshot: $*" >&2; exit 1; }
command -v sqlite3 > /dev/null || die "sqlite3 is not installed"
[[ "$min_play" =~ ^[0-9]+$ ]] || die "MIN_PLAY_SECS must be a number"
# Paths go into SQL string literals and URIs.
for path in "$out" "$exchange" "$media" "$plex" "$feedback" "$rejections" "${LIBRARY_JSON:-}" "$plex_prefix" "$media_prefix"; do
  case "$path" in *"'"* | *'?'* | *'#'* | *'%'*) die "unsupported character in path: $path" ;; esac
done
if [[ -n "${SEAL_AFTER:-}" ]]; then
  [[ "$SEAL_AFTER" =~ ^[0-9]{4}-[0-9]{2}-[0-9]{2}$ ]] || die "SEAL_AFTER must be YYYY-MM-DD"
fi
[[ -r "$exchange" ]] || die "no recommender database at $exchange (set EXCHANGE_DB)"
[[ -r "$media" ]] || die "no media-core database at $media (set MEDIA_DB)"
[[ -r "$feedback" ]] || die "no $feedback (set USER_FEEDBACK_JSON)"
[[ -r "$rejections" ]] || die "no $rejections (set REJECTIONS_JSON)"
if [[ "$plex" != none && ! -r "$plex" ]]; then
  die "no Plex database at $plex (set PLEX_DB, or PLEX_DB=none to leave Plex out)"
fi

# The weekly appdata backup stops Plex, and later media-core, while it archives
# that container's folder. Opening its database then creates -shm/-wal files
# mid-archive and fails that backup, so nothing is read while either is stopped.
if command -v docker > /dev/null; then
  for container in "${PLEX_CONTAINER:-Plex-Media-Server}" "${MEDIA_CORE_CONTAINER:-exchange-media-core}"; do
    if [[ "$(docker inspect -f '{{.State.Running}}' "$container" 2> /dev/null)" == false ]]; then
      die "$container is stopped (a backup may be running); try again later"
    fi
  done
fi

# ro <path>: a read-only SQLite URI.
ro() { printf 'file:%s?mode=ro' "${1// /%20}"; }
# sql <statements...>: one line per row from a scratch in-memory database.
sql() { sqlite3 -bail -batch :memory: ".timeout 10000" "$@"; }

mkdir -p "$out"
[[ -w "$out" ]] || die "cannot write to $out"
work="$(mktemp -d "$out/.export.XXXXXX")"
trap 'rm -rf "$work"' EXIT

# --- exchange.db -----------------------------------------------------------
# The online backup API copies a consistent image while the service writes.
rm -f "$work/exchange.db"
sqlite3 -bail -batch "$(ro "$exchange")" ".timeout 10000" ".backup '$work/exchange.db'" < /dev/null
# The harness opens the copy immutable, which ignores a write-ahead log: leave
# none behind, whatever journal mode the original was in.
sqlite3 -bail -batch "$work/exchange.db" "PRAGMA journal_mode=DELETE;" > /dev/null
rm -f "$work/exchange.db-wal" "$work/exchange.db-shm"

# --- the gateway's lists ---------------------------------------------------
for pair in "user-feedback.json:$feedback" "rejections.json:$rejections"; do
  name="${pair%%:*}"
  src="${pair#*:}"
  cp "$src" "$work/$name"
  [[ "$(sql "SELECT json_valid(CAST(readfile('$work/$name') AS TEXT));")" == 1 ]] ||
    die "$src is not valid JSON"
done

# --- library.json ----------------------------------------------------------
# env_value <NAME>: the environment's value, else the one in ENV_FILE.
env_value() {
  local value="${!1:-}"
  if [[ -z "$value" && -r "$env_file" ]]; then
    value="$(sed -n "s/^$1=//p" "$env_file" | tail -n 1)"
    value="${value%\"}"
    value="${value#\"}"
  fi
  printf '%s' "$value"
}

# arr_list <service name> <base url> <api key> <path> <output file>
arr_list() {
  [[ -n "$3" ]] || die "$1 has no API key (set it, or LIBRARY_JSON, or LIBRARY_SOURCE=media-db)"
  printf 'header = "X-Api-Key: %s"\n' "$3" |
    curl -fsS -K - --max-time 120 -o "$5" "${2%/}$4" ||
    die "$1 did not answer at ${2%/}$4"
}

# trim <array file>: the three fields the harness reads, for titles with an id.
trim() {
  sql "SELECT json_group_array(json_object('tmdbId', json_extract(value, '\$.tmdbId'),
         'title', json_extract(value, '\$.title'), 'added', json_extract(value, '\$.added')))
       FROM json_each(CAST(readfile('$1') AS TEXT))
       WHERE COALESCE(json_extract(value, '\$.tmdbId'), 0) != 0
         AND json_extract(value, '\$.added') IS NOT NULL;"
}

if [[ -n "${LIBRARY_JSON:-}" ]]; then
  [[ -r "$LIBRARY_JSON" ]] || die "no $LIBRARY_JSON"
  cp "$LIBRARY_JSON" "$work/library.json"
  library_from="$LIBRARY_JSON"
elif [[ "$library_source" == arr ]]; then
  radarr_url="$(env_value RADARR_URL)"
  sonarr_url="$(env_value SONARR_URL)"
  arr_list Radarr "${radarr_url:-http://127.0.0.1:7878/movies}" "$(env_value RADARR_API_KEY)" \
    /api/v3/movie "$work/radarr.json"
  arr_list Sonarr "${sonarr_url:-http://127.0.0.1:8989/tv}" "$(env_value SONARR_API_KEY)" \
    /api/v3/series "$work/sonarr.json"
  printf '{"movie": %s, "tv": %s}\n' "$(trim "$work/radarr.json")" "$(trim "$work/sonarr.json")" > "$work/library.json"
  rm -f "$work/radarr.json" "$work/sonarr.json"
  library_from="Radarr and Sonarr"
elif [[ "$library_source" == media-db ]]; then
  sqlite3 -bail -batch "$(ro "$media")" ".timeout 10000" "
    SELECT json_object(
      'movie', (SELECT json_group_array(json_object('tmdbId', tmdb_id, 'title', title,
                  'added', strftime('%Y-%m-%dT%H:%M:%SZ', added_at)))
                FROM movies WHERE tmdb_id IS NOT NULL AND strftime('%s', added_at) IS NOT NULL),
      'tv', (SELECT json_group_array(json_object('tmdbId', tmdb_id, 'title', title,
               'added', strftime('%Y-%m-%dT%H:%M:%SZ', added_at)))
             FROM shows WHERE tmdb_id IS NOT NULL AND strftime('%s', added_at) IS NOT NULL));" \
    > "$work/library.json"
  library_from="media-core (scan dates)"
else
  die "LIBRARY_SOURCE is arr or media-db"
fi
[[ "$(sql "SELECT json_type(CAST(readfile('$work/library.json') AS TEXT), '\$.movie')
             || json_type(CAST(readfile('$work/library.json') AS TEXT), '\$.tv');")" == arrayarray ]] ||
  die "library.json is not {\"movie\": [...], \"tv\": [...]}"

# --- plays.json ------------------------------------------------------------
# A play is (member, title, when). Files are the key Plex and media-core
# share: Plex's path under PLEX_MEDIA_PREFIX is media-core's under
# MEDIA_PREFIX. An episode is a play of its show.
member_rows=""
if [[ "$plex" != none && -r "$members" ]]; then
  while read -r sub account _; do
    [[ -z "$sub" || "$sub" == \#* ]] && continue
    [[ "$sub" =~ ^[A-Za-z0-9:_-]+$ && "$account" =~ ^[0-9]+$ ]] || die "bad line in $members"
    member_rows+="INSERT INTO member VALUES ('$sub', $account);"
  done < "$members"
fi

plex_sql=""
if [[ "$plex" != none ]]; then
  plex_sql="
ATTACH '$(ro "$plex")' AS px;
CREATE TEMP TABLE plex_file AS
  SELECT m.guid, '$media_prefix' || substr(mp.file, length('$plex_prefix') + 1) AS path
  FROM px.metadata_items m
  JOIN px.media_items mi ON mi.metadata_item_id = m.id
  JOIN px.media_parts mp ON mp.media_item_id = mi.id
  WHERE m.metadata_type IN (1, 4) AND mp.file LIKE '$plex_prefix%';
INSERT INTO play
  SELECT mb.sub, t.kind, t.tmdb_id, s.last_viewed_at, 'plex'
  FROM px.metadata_item_settings s
  JOIN member mb ON mb.account = s.account_id
  JOIN plex_file pf ON pf.guid = s.guid
  JOIN title t ON t.path = pf.path
  WHERE s.last_viewed_at IS NOT NULL
    AND (COALESCE(s.view_count, 0) > 0 OR COALESCE(s.view_offset, 0) >= $min_play * 1000);
SELECT 'unmapped', count(DISTINCT s.account_id) FROM px.metadata_item_settings s
  WHERE s.last_viewed_at IS NOT NULL AND s.account_id NOT IN (SELECT account FROM member);"
  # Plex's play-by-play history, when this server keeps it.
  has_views="$(sqlite3 -bail -batch "$(ro "$plex")" ".timeout 10000" \
    "SELECT count(*) FROM pragma_table_info('metadata_item_views')
     WHERE name IN ('account_id', 'guid', 'viewed_at');")"
  if [[ "$has_views" == 3 ]]; then
    plex_sql+="
INSERT INTO play
  SELECT mb.sub, t.kind, t.tmdb_id, v.viewed_at, 'plex-history'
  FROM px.metadata_item_views v
  JOIN member mb ON mb.account = v.account_id
  JOIN plex_file pf ON pf.guid = v.guid
  JOIN title t ON t.path = pf.path
  WHERE v.viewed_at IS NOT NULL;"
  fi
fi

play_counts="$(sql "
ATTACH '$(ro "$media")' AS md;
CREATE TEMP TABLE member (sub TEXT NOT NULL, account INTEGER NOT NULL);
$member_rows
CREATE TEMP TABLE title AS
  SELECT f.path, 'movie' AS kind, m.tmdb_id, m.id AS media_id, 'movie' AS media_kind
  FROM md.movies m JOIN md.media_files f ON f.id = m.file_id WHERE m.tmdb_id IS NOT NULL
  UNION ALL
  SELECT f.path, 'tv', s.tmdb_id, e.id, 'episode'
  FROM md.episodes e JOIN md.shows s ON s.id = e.show_id
  JOIN md.media_files f ON f.id = e.file_id WHERE s.tmdb_id IS NOT NULL;
-- at: seconds since the epoch.
CREATE TEMP TABLE play (sub TEXT, kind TEXT, tmdb_id INTEGER, at INTEGER, source TEXT);
INSERT INTO play
  SELECT w.sub, t.kind, t.tmdb_id, CAST(strftime('%s', w.watched_at) AS INTEGER), 'emerald'
  FROM md.media_watch_state w
  JOIN title t ON t.media_kind = w.media_kind AND t.media_id = w.media_id
  WHERE w.completed = 1 OR w.position_secs >= $min_play;
$plex_sql
DELETE FROM play WHERE at IS NULL OR at <= 0;
-- One row per (member, title, moment); a play both sides know keeps one.
CREATE TEMP TABLE kept AS
  SELECT sub, kind, tmdb_id, at, min(source) AS source FROM play GROUP BY 1, 2, 3, 4;
SELECT 'wrote', writefile('$work/plays.json', (
  SELECT COALESCE(json_group_array(json_object('sub', sub, 'kind', kind, 'tmdbId', tmdb_id,
    'ts', strftime('%Y-%m-%dT%H:%M:%S+00:00', at, 'unixepoch'))), '[]')
  FROM (SELECT * FROM kept ORDER BY at, sub, kind, tmdb_id)));
SELECT 'plays', count(*) FROM kept;
SELECT 'plays from ' || source, count(*) FROM kept GROUP BY source ORDER BY source;
SELECT 'members', count(DISTINCT sub) FROM kept;
SELECT 'span', COALESCE(strftime('%Y-%m-%d', min(at), 'unixepoch'), '-') || ' .. '
  || COALESCE(strftime('%Y-%m-%d', max(at), 'unixepoch'), '-') FROM kept;
")"
[[ -s "$work/plays.json" ]] || die "plays.json was not written"

# --- working/ --------------------------------------------------------------
# The copy without the final period. The gateway's two lists carry no dates, so
# a title judged in that period leaves them altogether.
if [[ -n "${SEAL_AFTER:-}" ]]; then
  mkdir "$work/working"
  cp "$work/exchange.db" "$work/working/exchange.db"
  sealed_db="$(ro "$work/exchange.db")"
  # sealed_ids <kind>: titles with a judgment on or after the seal.
  sealed_ids() {
    printf "SELECT tmdb_id FROM ex.user_feedback WHERE kind = '%s' AND ts >= '%s'" "$1" "$SEAL_AFTER"
    printf " UNION SELECT l.tmdb_id FROM ex.rec_outcomes o JOIN ex.rec_log l ON l.id = o.rec_id"
    printf " WHERE l.kind = '%s' AND o.ts >= '%s'" "$1" "$SEAL_AFTER"
    if [[ "$has_rejections" == 1 ]]; then
      printf " UNION SELECT tmdb_id FROM ex.household_rejections WHERE kind = '%s' AND ts >= '%s'" "$1" "$SEAL_AFTER"
    fi
  }
  has_rejections="$(sqlite3 -bail -batch "$sealed_db" \
    "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name = 'household_rejections';")"
  movies="$(sealed_ids movie)"
  shows="$(sealed_ids tv)"
  # open_items <json array expression> <id query>
  open_items() {
    printf "(SELECT json_group_array(json(value)) FROM json_each(%s) WHERE json_extract(value, '\$.id') NOT IN (%s))" "$1" "$2"
  }
  sql "
ATTACH '$sealed_db' AS ex;
CREATE TEMP TABLE done AS
SELECT writefile('$work/working/rejections.json', json_object(
    'movie', json($(open_items "COALESCE(json_extract(j, '\$.movie'), '[]')" "$movies")),
    'tv', json($(open_items "COALESCE(json_extract(j, '\$.tv'), '[]')" "$shows"))))
  FROM (SELECT CAST(readfile('$work/rejections.json') AS TEXT) AS j);
INSERT INTO done
SELECT writefile('$work/working/user-feedback.json', COALESCE(json_group_object(m.key, json_object(
    'movie', json_object(
      'liked', json($(open_items "COALESCE(json_extract(m.value, '\$.movie.liked'), '[]')" "$movies")),
      'disliked', json($(open_items "COALESCE(json_extract(m.value, '\$.movie.disliked'), '[]')" "$movies"))),
    'tv', json_object(
      'liked', json($(open_items "COALESCE(json_extract(m.value, '\$.tv.liked'), '[]')" "$shows")),
      'disliked', json($(open_items "COALESCE(json_extract(m.value, '\$.tv.disliked'), '[]')" "$shows"))))), '{}'))
  FROM json_each(CAST(readfile('$work/user-feedback.json') AS TEXT)) AS m;
INSERT INTO done
SELECT writefile('$work/working/library.json', json_object(
    'movie', json((SELECT json_group_array(json(value)) FROM json_each(j, '\$.movie')
                   WHERE json_extract(value, '\$.added') < '$SEAL_AFTER')),
    'tv', json((SELECT json_group_array(json(value)) FROM json_each(j, '\$.tv')
                WHERE json_extract(value, '\$.added') < '$SEAL_AFTER'))))
  FROM (SELECT CAST(readfile('$work/library.json') AS TEXT) AS j);
INSERT INTO done
SELECT writefile('$work/working/plays.json', (SELECT json_group_array(json(value))
    FROM json_each(CAST(readfile('$work/plays.json') AS TEXT))
    WHERE json_extract(value, '\$.ts') < '$SEAL_AFTER'));"
  # Every table that dates its rows, whatever later migrations add. Deleted
  # content is overwritten with zeros, not only unlinked.
  dated="$(sqlite3 -bail -batch "$work/working/exchange.db" "
    SELECT 'DELETE FROM \"' || m.name || '\" WHERE \"' || c.name || '\" >= ''$SEAL_AFTER'';'
    FROM sqlite_master m JOIN pragma_table_info(m.name) c
    WHERE m.type = 'table' AND m.sql NOT LIKE 'CREATE VIRTUAL%'
      AND c.name IN ('ts', 'added_at', 'seen_at', 'created_at');")"
  sqlite3 -bail -batch "$work/working/exchange.db" "PRAGMA secure_delete=ON; BEGIN; $dated COMMIT;" > /dev/null
  echo "$SEAL_AFTER" > "$work/working/seal-after"
fi

# --- hand over -------------------------------------------------------------
for name in exchange.db library.json user-feedback.json rejections.json plays.json; do
  mv -f "$work/$name" "$out/$name"
done
rm -f "$out/exchange.db-wal" "$out/exchange.db-shm"
if [[ -n "${SEAL_AFTER:-}" ]]; then
  echo "$SEAL_AFTER" > "$out/seal-after"
fi
# An older export's working copy would not match these files.
rm -rf "$out/working"
if [[ -d "$work/working" ]]; then mv "$work/working" "$out/working"; fi

echo "snapshot written to $out"
echo "library from: $library_from"
sqlite3 -bail -batch "file:${out// /%20}/exchange.db?immutable=1" "
SELECT 'user_feedback rows|' || count(*) FROM user_feedback;
SELECT 'rec_log rows|' || count(*) FROM rec_log;
SELECT 'rec_outcomes rows|' || count(*) FROM rec_outcomes;
SELECT 'titles|' || count(*) FROM titles;
SELECT 'feedback span|' || COALESCE(substr(min(ts), 1, 10), '-') || ' .. '
  || COALESCE(substr(max(ts), 1, 10), '-') FROM user_feedback WHERE signal != 'shown';"
sql "
SELECT 'library movies|' || json_array_length(l, '\$.movie') || char(10)
    || 'library shows|' || json_array_length(l, '\$.tv') || char(10)
    || 'library added span|' || (SELECT COALESCE(substr(min(json_extract(value, '\$.added')), 1, 10), '-')
         || ' .. ' || COALESCE(substr(max(json_extract(value, '\$.added')), 1, 10), '-')
       FROM (SELECT value FROM json_each(l, '\$.movie') UNION ALL SELECT value FROM json_each(l, '\$.tv')))
  FROM (SELECT CAST(readfile('$out/library.json') AS TEXT) AS l);
SELECT 'members with feedback|' || count(*) FROM json_each(CAST(readfile('$out/user-feedback.json') AS TEXT));
SELECT 'household rejections|' || (json_array_length(r, '\$.movie') + json_array_length(r, '\$.tv'))
  FROM (SELECT CAST(readfile('$out/rejections.json') AS TEXT) AS r);"
while IFS='|' read -r what count; do
  case "$what" in
    unmapped) [[ "$count" == 0 ]] || echo "plex accounts left out (not in $members)|$count" ;;
    span) echo "plays span|$count" ;;
    wrote) ;;
    ?*) echo "$what|$count" ;;
  esac
done <<< "$play_counts"
if [[ -n "${SEAL_AFTER:-}" ]]; then
  echo "sealed after|$SEAL_AFTER"
  echo "copy without the sealed period|$out/working"
fi
