#!/usr/bin/env bash
# Write the watch-history export the pre-encode predictor is graded on.
#
#   scripts/export-watch-history.sh > watch-history.jsonl       on the NAS
#   scripts/export-watch-history.sh --grant-rows | ...          for the nightly queue
#
# Read-only: every database is opened read-only and nothing is written but
# stdout. One JSON object a line; the fields are
# documented in scripts/preencode-predictor.md.
#
# The export holds no member name, no title and no path. Members are m1, m2, ...
# in order of their sub; files and shows are their numeric ids in media.db.
#
# --grant-rows adds one "grant_row" line per video file: the media_files row
# as media-core sends it to the transcoder at Play, path and track titles
# included. That output is for scripts/preencode-refresh.sh on the NAS and is
# NOT the shareable export.
#
# Plays come from two places. media_watch_state has one row per member and
# title, the latest state only: a rewatch overwrites the first viewing. Plex's
# metadata_item_views has one row per finished viewing, for the members listed
# in $PLEX_SYNC_DIR/members ("<member sub> <plex account id>" a line). A Plex
# viewing the sync already copied into media_watch_state is written once.
#
# Neither records which device or client capabilities a play used. Each member
# line carries the platforms of their paired devices (server.db device_tokens)
# as the nearest thing; a browser session leaves no such row.
set -euo pipefail

appdata=/mnt/user/appdata
db="${MEDIA_DB:-$appdata/exchange-backend/media-core-db/media.db}"
auth="${SERVER_DB:-$appdata/exchange-backend/data/server.db}"
state="${PLEX_SYNC_DIR:-$appdata/exchange-backend/plex-sync}"
plex="${PLEX_DB:-$appdata/Plex-Media-Server/Library/Application Support/Plex Media Server/Plug-in Support/Databases/com.plexapp.plugins.library.db}"

grant_rows=
while (($#)); do
  case "$1" in
    --grant-rows) grant_rows=1; shift ;;
    *) echo "usage: $0 [--grant-rows] > watch-history.jsonl" >&2; exit 2 ;;
  esac
done

[[ -r "$db" ]] || { echo "cannot read $db (set MEDIA_DB)" >&2; exit 1; }
for f in "$db" "$auth" "$plex"; do
  [[ "$f" != *"'"* ]] || { echo "a database path holds a quote: $f" >&2; exit 2; }
done

# ro_uri <path>: an SQLite URI that opens the file read-only.
ro_uri() { local p="${1//%/%25}"; p="${p//\?/%3f}"; p="${p//#/%23}"; echo "file:${p// /%20}?mode=ro"; }

# "<member sub> <plex account id>" lines, as SQL values. A line that is not
# exactly that is skipped: the subs go into SQL text.
plex_members=
if [[ -r "$plex" && -r "$state/members" ]]; then
  while read -r sub account _; do
    [[ "$sub" =~ ^[A-Za-z0-9:_-]+$ && "$account" =~ ^[0-9]+$ ]] || continue
    plex_members+="${plex_members:+,}('$sub',$account)"
  done < "$state/members"
fi

have_table() { [[ -n "$(sqlite3 -readonly "$(ro_uri "$1")" "SELECT 1 FROM sqlite_master WHERE type='table' AND name='$2'" 2>/dev/null)" ]]; }

sources='"emerald_state"'
attach=
plex_sql=
if [[ -n "$plex_members" ]] && have_table "$plex" metadata_item_views; then
  sources+=',"plex_view"'
  attach+="ATTACH '$(ro_uri "$plex")' AS px;"
  # A viewing is one row; Plex has stored the time as an integer and as text.
  plex_sql="
INSERT INTO temp.plexmap VALUES $plex_members;
INSERT INTO temp.plays
  SELECT pm.sub, f.id, v.at, f.duration_secs, f.duration_secs, 1, 'plex_view'
  FROM (SELECT account_id, guid,
               CASE typeof(viewed_at) WHEN 'integer' THEN viewed_at
                    ELSE CAST(strftime('%s', viewed_at) AS INTEGER) END AS at
        FROM px.metadata_item_views) v
  JOIN temp.plexmap pm ON pm.account = v.account_id
  JOIN px.metadata_items m ON m.guid = v.guid AND m.metadata_type IN (1, 4)
  JOIN px.media_items mi ON mi.metadata_item_id = m.id
  JOIN px.media_parts mp ON mp.media_item_id = mi.id AND mp.file LIKE '/data/media/%'
  JOIN main.media_files f ON f.path = '/media/' || substr(mp.file, length('/data/media/') + 1)
  WHERE v.at IS NOT NULL
  GROUP BY pm.sub, f.id, v.at;"
elif [[ -n "$plex_members" ]]; then
  echo "note: Plex has no metadata_item_views table; exporting Emerald's watch state only" >&2
fi

device_sql=
if [[ -r "$auth" ]] && have_table "$auth" device_tokens; then
  attach+="ATTACH '$(ro_uri "$auth")' AS au;"
  device_sql="INSERT INTO temp.devices SELECT DISTINCT sub, lower(platform) FROM au.device_tokens;"
else
  echo "note: no device_tokens in $auth; members are written without platforms" >&2
fi

offset=$(date +%z)   # +hhmm
tz=$(( (10#${offset:1:2} * 3600 + 10#${offset:3:2} * 60) * ${offset:0:1}1 ))

# The columns media-core's grant sends (routes/stream.rs grant_body), as they
# are stored: the transcoder fingerprints an encode from exactly these.
rows_sql=
if [[ -n "$grant_rows" ]]; then
  rows_sql="
SELECT json_object('type', 'grant_row', 'file', json_object('id', f.id, 'path', f.path,
  'container', f.container, 'size_bytes', f.size_bytes, 'duration_secs', f.duration_secs,
  'video_codec', f.video_codec, 'video_height', f.video_height,
  'video_profile', f.video_profile, 'video_codec_tag', f.video_codec_tag,
  'hdr_format', f.hdr_format, 'audio_tracks_json', f.audio_tracks_json,
  'subtitle_tracks_json', f.subtitle_tracks_json))
  FROM temp.titles t JOIN main.media_files f ON f.id = t.file_id ORDER BY f.id;"
fi

sqlite3 -readonly -bail "$(ro_uri "$db")" <<SQL
.timeout 10000
$attach
CREATE TEMP TABLE plexmap (sub TEXT, account INTEGER);
CREATE TEMP TABLE devices (sub TEXT, platform TEXT);
CREATE TEMP TABLE plays (sub TEXT, file_id INTEGER, at INTEGER, position_secs INTEGER,
  duration_secs INTEGER, completed INTEGER, source TEXT);
-- One row per video file: a movie, or the first episode slot the file fills.
CREATE TEMP TABLE titles AS
  SELECT file_id, 'movie' AS kind, NULL AS show_id, NULL AS season, NULL AS episode,
         CAST(strftime('%s', min(added_at)) AS INTEGER) AS added_at
  FROM main.movies GROUP BY file_id;
INSERT INTO temp.titles
  SELECT e.file_id, 'episode', e.show_id, e.season, e.episode,
         CAST(strftime('%s', f.mtime) AS INTEGER)
  FROM main.episodes e JOIN main.media_files f ON f.id = e.file_id
  WHERE e.file_id NOT IN (SELECT file_id FROM temp.titles)
    AND NOT EXISTS (SELECT 1 FROM main.episodes o WHERE o.file_id = e.file_id
                    AND (o.season, o.episode, o.id) < (e.season, e.episode, e.id));
$plex_sql
-- The sync copies a finished Plex viewing into media_watch_state with Plex's
-- own time, so a state row within the hour of a viewing is that viewing.
INSERT INTO temp.plays
  SELECT * FROM (
    SELECT w.sub AS sub, t.file_id AS file_id,
           CAST(strftime('%s', w.watched_at) AS INTEGER) AS at,
           max(w.position_secs), max(COALESCE(w.duration_secs, f.duration_secs)),
           max(w.completed), 'emerald_state'
    FROM main.media_watch_state w
    JOIN (SELECT 'movie' AS kind, id, file_id FROM main.movies
          UNION ALL SELECT 'episode', id, file_id FROM main.episodes) t
      ON t.kind = w.media_kind AND t.id = w.media_id
    JOIN main.media_files f ON f.id = t.file_id
    WHERE strftime('%s', w.watched_at) IS NOT NULL
    GROUP BY 1, 2, 3) s
  WHERE NOT EXISTS (SELECT 1 FROM temp.plays p WHERE p.sub = s.sub AND p.file_id = s.file_id
                    AND abs(p.at - s.at) <= 3600);
$device_sql
CREATE TEMP TABLE members AS
  SELECT sub, 'm' || row_number() OVER (ORDER BY sub) AS member
  FROM (SELECT sub FROM temp.plays UNION SELECT sub FROM temp.devices);

SELECT json_object('type', 'meta', 'schema', 1,
  'exported_at', CAST(strftime('%s', 'now') AS INTEGER),
  'tz_offset_secs', $tz, 'sources', json('[$sources]'));
SELECT json_object('type', 'member', 'member', m.member, 'platforms',
  (SELECT json_group_array(platform) FROM
    (SELECT platform FROM temp.devices d WHERE d.sub = m.sub ORDER BY platform)))
  FROM temp.members m ORDER BY length(m.member), m.member;
SELECT json_object('type', 'file', 'file_id', f.id, 'kind', t.kind,
  'show_id', t.show_id, 'season', t.season, 'episode', t.episode,
  'added_at', COALESCE(t.added_at, CAST(strftime('%s', f.scanned_at) AS INTEGER), 0),
  'container', f.container, 'video_codec', f.video_codec,
  'video_codec_tag', f.video_codec_tag, 'video_profile', f.video_profile,
  'video_height', f.video_height, 'hdr_format', f.hdr_format,
  'duration_secs', f.duration_secs, 'size_bytes', f.size_bytes,
  'audio', CASE WHEN json_valid(f.audio_tracks_json) THEN
    (SELECT json_group_array(json_object('codec', json_extract(a.value, '\$.codec'),
       'channels', json_extract(a.value, '\$.channels'),
       'language', json_extract(a.value, '\$.language')))
     FROM json_each(f.audio_tracks_json) a)
    ELSE json('[]') END)
  FROM temp.titles t JOIN main.media_files f ON f.id = t.file_id ORDER BY f.id;
SELECT json_object('type', 'play', 'member', m.member, 'file_id', p.file_id, 'at', p.at,
  'position_secs', COALESCE(p.position_secs, 0), 'duration_secs', p.duration_secs,
  'completed', json(CASE WHEN p.completed THEN 'true' ELSE 'false' END),
  'source', p.source, 'profile', NULL)
  FROM temp.plays p JOIN temp.members m ON m.sub = p.sub
  ORDER BY p.at, length(m.member), m.member, p.file_id;
$rows_sql
SQL
