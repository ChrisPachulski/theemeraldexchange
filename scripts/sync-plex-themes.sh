#!/usr/bin/env bash
# Copy show theme tunes from Plex for Emerald to play (GET /api/media/theme/show).
# Runs on the NAS from cron, nightly. Both servers read the same files, so a
# show is matched by its episodes' paths. A tune already copied is kept, and one
# whose show has left Emerald is removed.
set -euo pipefail

appdata=/mnt/user/appdata
db="${MEDIA_DB:-$appdata/exchange-backend/media-core-db/media.db}"
themes="${THEMES_DIR:-$appdata/exchange-backend/media-core-db/themes}"
plex="${PLEX_DB:-$appdata/Plex-Media-Server/Library/Application Support/Plex Media Server/Plug-in Support/Databases/com.plexapp.plugins.library.db}"
prefs="${PLEX_PREFS:-$appdata/Plex-Media-Server/Library/Application Support/Plex Media Server/Preferences.xml}"
plex_url="${PLEX_URL:-http://127.0.0.1:32400}"

# plex_get <path> [curl options]: the token goes in on stdin, out of `ps`.
plex_get() {
  sed -n 's/.*PlexOnlineToken="\([^"]*\)".*/header = "X-Plex-Token: \1"/p' "$prefs" |
    curl -fsS -K - --max-time 30 "${@:2}" "$plex_url$1"
}

# "<emerald show id>|<plex show id>": a show Plex holds twice gives the one with
# more of the episodes.
shows=$(sqlite3 -bail "$db" <<SQL
.timeout 10000
ATTACH 'file:${plex// /%20}?mode=ro' AS px;
SELECT show, item FROM (
  SELECT e.show_id AS show, sh.id AS item,
    row_number() OVER (PARTITION BY e.show_id ORDER BY count(*) DESC, sh.id) AS pick
  FROM main.episodes e
  JOIN main.media_files f ON f.id = e.file_id
  JOIN px.media_parts mp ON mp.file = '/data' || f.path AND mp.deleted_at IS NULL
  JOIN px.media_items mi ON mi.id = mp.media_item_id
  JOIN px.metadata_items ep ON ep.id = mi.metadata_item_id
    AND ep.metadata_type = 4 AND ep.deleted_at IS NULL
  JOIN px.metadata_items se ON se.id = ep.parent_id
  JOIN px.metadata_items sh ON sh.id = se.parent_id AND sh.user_music_url <> ''
  GROUP BY 1, 2
) WHERE pick = 1;
SQL
)
[[ -n "$shows" ]] || { echo "no show in both servers has a tune" >&2; exit 1; }

mkdir -p "$themes"
added=0 removed=0 failed=0
while IFS='|' read -r show item; do
  [[ -e "$themes/$show.mp3" ]] && continue
  path=$(plex_get "/library/metadata/$item" | sed -n 's/.* theme="\([^"]*\)".*/\1/p' | head -1) || path=
  if [[ "$path" == /library/metadata/* ]] &&
    plex_get "$path" -o "$themes/.new" --max-filesize 20000000 && [[ -s "$themes/.new" ]]; then
    mv "$themes/.new" "$themes/$show.mp3"
    added=$((added + 1))
  else
    failed=$((failed + 1))
  fi
done <<< "$shows"
rm -f "$themes/.new"

known=$(sqlite3 -bail "file:${db// /%20}?mode=ro" "SELECT '/' || id || '.mp3' FROM shows")
for file in "$themes"/*.mp3; do
  if [[ -e "$file" && $'\n'"$known"$'\n' != *$'\n'"/${file##*/}"$'\n'* ]]; then
    rm "$file"
    removed=$((removed + 1))
  fi
done
echo "$(date -u +%FT%TZ) added $added removed $removed failed $failed"
[[ "$failed" == 0 ]]
