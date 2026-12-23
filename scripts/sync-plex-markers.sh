#!/usr/bin/env bash
# Copy Plex's intro and credits markers into media_markers, for Skip Intro, Skip
# Credits and the Up Next card. Runs on the NAS from cron, hourly: Plex finds
# them for every file it scans, and a file added or replaced since the last run
# has none here. Both servers read the same files, so titles are matched by path.
#
# media-core keeps one intro and one credits span per title: Plex's final
# credits win, else its latest. A marker that came from Plex follows Plex when
# the file, and so the timing, changes, and replaces one media-core's own
# detector found (source 'detected'; the detector never writes over Plex's). A
# marker set by hand is never touched, and none is removed. Undo: DELETE FROM media_markers WHERE source = 'imported'.
set -euo pipefail

appdata=/mnt/user/appdata
db="${MEDIA_DB:-$appdata/exchange-backend/media-core-db/media.db}"
plex="${PLEX_DB:-$appdata/Plex-Media-Server/Library/Application Support/Plex Media Server/Plug-in Support/Databases/com.plexapp.plugins.library.db}"

# The weekly appdata backup stops both while it archives their folders; opening
# a database then fails that backup (see import-plex-watch.sh).
for container in "${PLEX_CONTAINER:-Plex-Media-Server}" "${MEDIA_CORE_CONTAINER:-exchange-media-core}"; do
  [[ "$(docker inspect -f '{{.State.Running}}' "$container" 2>/dev/null)" != false ]] || exit 0
done

# Changed rows are deleted and written again, not updated, so no column this
# script does not know keeps the old timing. Plex is read before the write lock.
out=$(sqlite3 -bail "$db" <<SQL
.timeout 10000
PRAGMA temp_store = MEMORY;
ATTACH 'file:${plex// /%20}?mode=ro' AS px;
CREATE TEMP TABLE span AS
  SELECT path, type, start_secs, end_secs FROM (
    SELECT '/media/' || substr(p.file, length('/data/media/') + 1) AS path, t.text AS type,
      t.time_offset / 1000 AS start_secs, (t.end_time_offset + 999) / 1000 AS end_secs,
      row_number() OVER (PARTITION BY p.file, t.text ORDER BY
        COALESCE(json_extract(t.extra_data, '$."pv:final"'), '') = '1' DESC, t.time_offset DESC) AS pick
    FROM px.taggings t
    JOIN px.media_items i ON i.metadata_item_id = t.metadata_item_id
    JOIN px.media_parts p ON p.media_item_id = i.id AND p.deleted_at IS NULL
    WHERE t.text IN ('intro', 'credits') AND p.file LIKE '/data/media/%'
      AND t.time_offset >= 0 AND t.end_time_offset > t.time_offset
  ) WHERE pick = 1;
CREATE TEMP TABLE want AS
  SELECT 'episode' AS kind, e.id, s.type, s.start_secs, s.end_secs FROM span s
    JOIN main.media_files f ON f.path = s.path JOIN main.episodes e ON e.file_id = f.id
  UNION ALL
  SELECT 'movie', m.id, s.type, s.start_secs, s.end_secs FROM span s
    JOIN main.media_files f ON f.path = s.path JOIN main.movies m ON m.file_id = f.id;
CREATE INDEX temp.want_title ON want (kind, id, type);
BEGIN IMMEDIATE;
DELETE FROM main.media_markers WHERE source IN ('imported', 'detected') AND EXISTS (
  SELECT 1 FROM want w WHERE w.kind = media_kind AND w.id = media_id AND w.type = marker_type
    AND (main.media_markers.source = 'detected'
      OR w.start_secs <> main.media_markers.start_secs OR w.end_secs <> main.media_markers.end_secs));
SELECT changes();
INSERT OR IGNORE INTO main.media_markers
  (media_kind, media_id, marker_type, start_secs, end_secs, source, updated_at)
  SELECT kind, id, type, start_secs, end_secs, 'imported', strftime('%Y-%m-%dT%H:%M:%S+00:00', 'now') FROM want;
SELECT changes();
COMMIT;
SQL
)
read -r changed written <<< "${out//$'\n'/ }"
[[ "$written" == 0 ]] || echo "$(date -u +%FT%TZ) added $((written - changed)) changed $changed"
