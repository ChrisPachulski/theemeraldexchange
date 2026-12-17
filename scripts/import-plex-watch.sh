#!/usr/bin/env bash
# Copy what one Plex account has finished into one member's Emerald watch state.
#
#   scripts/import-plex-watch.sh <member sub> <plex account id>           preview
#   scripts/import-plex-watch.sh <member sub> <plex account id> --apply   write
#
# Both servers read the same files, so titles are matched by file path. For a
# title in both, the later play wins: a newer Emerald resume point is kept.
# Titles Plex only half played are not copied (Plex hides old ones; Emerald's
# Continue Watching would show them all). Safe to run again: it only adds plays
# newer than what Emerald has. --apply backs the database up first.
set -euo pipefail

sub="${1:?member sub}"
account="${2:?plex account id}"
mode="${3:-preview}"
[[ "$sub" =~ ^[A-Za-z0-9:_-]+$ ]] || { echo "bad member sub" >&2; exit 2; }
[[ "$account" =~ ^[0-9]+$ ]] || { echo "bad plex account id" >&2; exit 2; }
case "$mode" in
  preview) finish=ROLLBACK ;;
  --apply) finish=COMMIT ;;
  *) echo "third argument is --apply or nothing" >&2; exit 2 ;;
esac

if [[ "${EEX_ON_NAS:-0}" != "1" ]]; then
  exec ssh -o ConnectTimeout=10 "${NAS_USER:-root}@${NAS_HOST:-theemeraldexchange}" \
    "EEX_ON_NAS=1 MEDIA_DB='${MEDIA_DB:-}' bash -s -- $sub $account $mode" < "$0"
fi

appdata=/mnt/user/appdata
db="${MEDIA_DB:-$appdata/exchange-backend/media-core-db/media.db}"
plex="$appdata/Plex-Media-Server/Library/Application Support/Plex Media Server/Plug-in Support/Databases/com.plexapp.plugins.library.db"

if [[ "$mode" == "--apply" ]]; then
  backup="$appdata/exchange-backend/data/backups/media-$(date -u +%Y%m%dT%H%M%SZ)-pre-plex-watch.db"
  sqlite3 "$db" ".timeout 10000" ".backup '$backup'" < /dev/null
  echo "backup|$backup"
fi

sqlite3 -bail "$db" <<SQL
.timeout 10000
ATTACH 'file:${plex// /%20}?mode=ro' AS px;
CREATE TEMP TABLE plays AS
  SELECT '/media/' || substr(mp.file, length('/data/media/') + 1) AS path,
         m.metadata_type AS type, max(s.last_viewed_at) AS at
  FROM px.metadata_item_settings s
  JOIN px.metadata_items m ON m.guid = s.guid
  JOIN px.media_items mi ON mi.metadata_item_id = m.id
  JOIN px.media_parts mp ON mp.media_item_id = mi.id
  WHERE s.account_id = $account AND s.view_count > 0 AND s.last_viewed_at IS NOT NULL
    AND m.metadata_type IN (1, 4) AND mp.file LIKE '/data/media/%'
  GROUP BY 1, 2;
CREATE TEMP TABLE finished AS
  SELECT kind, id, max(at) AS at FROM (
    SELECT 'episode' AS kind, e.id, p.at FROM plays p
      JOIN main.media_files f ON f.path = p.path JOIN main.episodes e ON e.file_id = f.id
    UNION ALL
    SELECT 'movie', m.id, p.at FROM plays p
      JOIN main.media_files f ON f.path = p.path JOIN main.movies m ON m.file_id = f.id
  ) GROUP BY 1, 2;
SELECT 'finished in plex', type, count(*) FROM plays GROUP BY type;
SELECT 'matched', kind, count(*) FROM finished GROUP BY kind;
SELECT 'before', media_kind, completed, count(*) FROM main.media_watch_state WHERE sub = '$sub' GROUP BY 2, 3;
BEGIN IMMEDIATE;
INSERT INTO main.media_watch_state
  (sub, media_kind, media_id, position_secs, duration_secs, watched_at, completed)
  SELECT '$sub', q.kind, q.id, 0,
         (SELECT f.duration_secs FROM main.media_files f WHERE f.id = CASE q.kind
            WHEN 'movie' THEN (SELECT file_id FROM main.movies WHERE id = q.id)
            ELSE (SELECT file_id FROM main.episodes WHERE id = q.id) END),
         strftime('%Y-%m-%dT%H:%M:%S+00:00', q.at, 'unixepoch'), 1
  FROM finished q WHERE true
  ON CONFLICT (sub, media_kind, media_id) DO UPDATE SET
    position_secs = 0, watched_at = excluded.watched_at, completed = 1,
    duration_secs = COALESCE(media_watch_state.duration_secs, excluded.duration_secs)
  WHERE excluded.watched_at > media_watch_state.watched_at;
SELECT 'rows written', changes();
SELECT 'after', media_kind, completed, count(*) FROM main.media_watch_state WHERE sub = '$sub' GROUP BY 2, 3;
$finish;
SELECT '$finish';
SQL
