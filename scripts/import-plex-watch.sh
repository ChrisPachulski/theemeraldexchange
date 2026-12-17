#!/usr/bin/env bash
# Keep a Plex account and a member's Emerald watch state in step.
#
#   scripts/import-plex-watch.sh <member sub> <plex account id>           preview
#   scripts/import-plex-watch.sh <member sub> <plex account id> --apply   write
#   import-plex-watch.sh --sync     on the NAS, from cron: every line
#                                   "<member sub> <plex account id>" of
#                                   $PLEX_SYNC_DIR/members, both ways
#
# Both servers read the same files, so titles are matched by file path. A title
# finished in Plex arrives watched; one half played in the last 16 weeks (how
# far back Plex's own Continue Watching looks) arrives with its position. For a
# title in both, the later play wins, and a watched title never turns back into
# a half-played one.
#
# $PLEX_SYNC_DIR/seen.db remembers the plays already copied, so a title marked
# unwatched or taken off Continue Watching in Emerald stays that way until Plex
# plays it again. A play whose file Emerald has not scanned yet is not
# remembered, and is copied on a later run.
#
# --sync then sends the other way: what the member finished, or watched at least
# a minute of, in Emerald in the last day. Plex stamps every report with the
# time it arrives, so an older play would jump to the top of its Continue
# Watching and is left alone. Marking a title unwatched is not sent. Only
# account 1, the Plex server's owner, can be sent to: the server's own token is
# the only one here. seen.db remembers what was sent, so it does not come back.
#
# --apply backs the database up first. --sync does not (it runs every few
# minutes and the nightly backup covers it); it prints only when it copied
# something, and alerts through Unraid's notifier after an hour of failures.
set -euo pipefail

appdata=/mnt/user/appdata
state="${PLEX_SYNC_DIR:-$appdata/exchange-backend/plex-sync}"
db="${MEDIA_DB:-$appdata/exchange-backend/media-core-db/media.db}"
plex="${PLEX_DB:-$appdata/Plex-Media-Server/Library/Application Support/Plex Media Server/Plug-in Support/Databases/com.plexapp.plugins.library.db}"
prefs="${PLEX_PREFS:-$appdata/Plex-Media-Server/Library/Application Support/Plex Media Server/Preferences.xml}"
plex_url="${PLEX_URL:-http://127.0.0.1:32400}"
notify="${UNRAID_NOTIFY:-/usr/local/emhttp/webGui/scripts/notify}"

check_ids() {
  [[ "$1" =~ ^[A-Za-z0-9:_-]+$ ]] || { echo "bad member sub" >&2; return 2; }
  [[ "$2" =~ ^[0-9]+$ ]] || { echo "bad plex account id" >&2; return 2; }
}

# copy_plays <sub> <account> <COMMIT|ROLLBACK>: prints "new|<n>", "updated|<n>".
copy_plays() {
  sqlite3 -bail "$db" <<SQL
.timeout 10000
ATTACH 'file:${plex// /%20}?mode=ro' AS px;
ATTACH '$state/seen.db' AS led;
CREATE TEMP TABLE plays AS
  SELECT '/media/' || substr(mp.file, length('/data/media/') + 1) AS path,
         max(s.last_viewed_at) AS at, max(COALESCE(s.view_count, 0) > 0) AS done,
         max(COALESCE(s.view_offset, 0)) / 1000 AS pos
  FROM px.metadata_item_settings s
  JOIN px.metadata_items m ON m.guid = s.guid
  JOIN px.media_items mi ON mi.metadata_item_id = m.id
  JOIN px.media_parts mp ON mp.media_item_id = mi.id
  WHERE s.account_id = $2 AND m.metadata_type IN (1, 4)
    AND mp.file LIKE '/data/media/%'
    AND (s.view_count > 0 OR (s.view_offset > 0
         AND s.last_viewed_at > CAST(strftime('%s', 'now', '-112 days') AS INTEGER)))
    AND s.last_viewed_at IS NOT NULL
  GROUP BY 1;
CREATE TEMP TABLE matched AS
  SELECT kind, id, max(at) AS at, max(done) AS done, max(pos) AS pos, max(secs) AS secs FROM (
    SELECT 'episode' AS kind, e.id, p.at, p.done, p.pos, f.duration_secs AS secs FROM plays p
      JOIN main.media_files f ON f.path = p.path JOIN main.episodes e ON e.file_id = f.id
    UNION ALL
    SELECT 'movie', m.id, p.at, p.done, p.pos, f.duration_secs FROM plays p
      JOIN main.media_files f ON f.path = p.path JOIN main.movies m ON m.file_id = f.id
  ) GROUP BY 1, 2;
BEGIN IMMEDIATE;
CREATE TABLE IF NOT EXISTS led.seen (
  sub TEXT NOT NULL, kind TEXT NOT NULL, id INTEGER NOT NULL, at INTEGER NOT NULL,
  PRIMARY KEY (sub, kind, id));
CREATE TEMP TABLE todo AS
  SELECT q.*, strftime('%Y-%m-%dT%H:%M:%S+00:00', q.at, 'unixepoch') AS iso FROM matched q
  LEFT JOIN led.seen l ON l.sub = '$1' AND l.kind = q.kind AND l.id = q.id
  WHERE l.at IS NULL OR q.at > l.at;
UPDATE main.media_watch_state AS w SET
    position_secs = CASE t.done WHEN 1 THEN 0 ELSE t.pos END,
    completed = t.done, watched_at = t.iso,
    duration_secs = COALESCE(w.duration_secs, t.secs)
  FROM todo t
  WHERE w.sub = '$1' AND w.media_kind = t.kind AND w.media_id = t.id
    AND t.iso > w.watched_at AND (t.done = 1 OR w.completed = 0);
SELECT 'updated', changes();
INSERT OR IGNORE INTO main.media_watch_state
  (sub, media_kind, media_id, position_secs, duration_secs, watched_at, completed)
  SELECT '$1', kind, id, CASE done WHEN 1 THEN 0 ELSE pos END, secs, iso, done FROM todo;
SELECT 'new', changes();
INSERT INTO led.seen SELECT '$1', kind, id, at FROM todo WHERE true
  ON CONFLICT (sub, kind, id) DO UPDATE SET at = excluded.at;
$3;
SQL
}

# unsent_plays <sub>: prints "<plex id>|<kind>|<id>|<finished>|<position ms>|<length ms>".
# The app keeps reporting a finished title through its credits, so one Plex has
# as finished is sent again only after time for another viewing.
unsent_plays() {
  sqlite3 -bail "$db" <<SQL
.timeout 10000
ATTACH 'file:${plex// /%20}?mode=ro' AS px;
ATTACH '$state/seen.db' AS led;
SELECT m.id, w.media_kind, w.media_id, w.completed, w.position_secs * 1000, w.secs * 1000
FROM (
  SELECT s.*, f.path, f.duration_secs AS secs, CAST(strftime('%s', s.watched_at) AS INTEGER) AS at
  FROM main.media_watch_state s
  LEFT JOIN main.episodes e ON s.media_kind = 'episode' AND e.id = s.media_id
  LEFT JOIN main.movies v ON s.media_kind = 'movie' AND v.id = s.media_id
  JOIN main.media_files f ON f.id = COALESCE(e.file_id, v.file_id)
  WHERE s.sub = '$1'
) w
JOIN px.media_parts mp ON mp.file = '/data' || w.path AND mp.deleted_at IS NULL
JOIN px.media_items mi ON mi.id = mp.media_item_id
JOIN px.metadata_items m ON m.id = mi.metadata_item_id
  AND m.metadata_type IN (1, 4) AND m.deleted_at IS NULL
LEFT JOIN px.metadata_item_settings p ON p.guid = m.guid AND p.account_id = 1
LEFT JOIN led.seen l ON l.sub = w.sub AND l.kind = w.media_kind AND l.id = w.media_id
WHERE w.at > CAST(strftime('%s', 'now', '-1 day') AS INTEGER)
  AND w.at > COALESCE(l.at, 0)
  AND w.at > COALESCE(p.last_viewed_at, 0)
  AND CASE w.completed
    WHEN 1 THEN COALESCE(p.view_count, 0) = 0 OR COALESCE(p.view_offset, 0) > 0
      OR w.at > p.last_viewed_at + w.secs / 2
    ELSE w.position_secs >= 60 AND w.position_secs < w.secs END
GROUP BY 1, 2, 3 ORDER BY w.at;
SQL
}

# plex_call <method> <path and query>: the token goes in on stdin, out of `ps`.
plex_call() {
  sed -n 's/.*PlexOnlineToken="\([^"]*\)".*/header = "X-Plex-Token: \1"/p' "$prefs" |
    curl -fsS -K - --max-time 10 -o /dev/null -X "$1" \
      -H 'X-Plex-Client-Identifier: emerald-exchange-sync' \
      -H 'X-Plex-Product: Emerald Exchange' "$plex_url$2"
}

# send_plays <sub>: prints how many Plex items were told.
send_plays() {
  local plays item kind id finished pos length call sent=' ' count=0
  plays=$(unsent_plays "$1") || return 1
  while IFS='|' read -r item kind id finished pos length; do
    [[ -n "$item" ]] || continue
    if [[ "$finished" == 1 ]]; then
      call="PUT /:/scrobble?identifier=com.plexapp.plugins.library&key=$item"
    else
      call="POST /:/timeline?key=%2Flibrary%2Fmetadata%2F$item&ratingKey=$item&state=stopped&time=$pos&duration=$length"
    fi
    # One file can hold two episodes; Plex hears of each item once.
    if [[ "$sent" != *" $item "* ]]; then
      plex_call "${call%% *}" "${call#* }" || return 1
      sent+="$item "
      count=$((count + 1))
    fi
    sqlite3 -bail "$state/seen.db" ".timeout 10000" \
      "INSERT INTO seen VALUES ('$1', '$kind', $id, CAST(strftime('%s', 'now') AS INTEGER))
       ON CONFLICT (sub, kind, id) DO UPDATE SET at = excluded.at;" || return 1
  done <<< "$plays"
  echo "$count"
}

sync_members() {
  local sub account out sent
  while read -r sub account; do
    [[ -z "$sub" || "$sub" == \#* ]] && continue
    check_ids "$sub" "$account" || return 1
    out=$(copy_plays "$sub" "$account" COMMIT) || return 1
    sent=0
    [[ "$account" != 1 ]] || sent=$(send_plays "$sub") || return 1
    [[ "$out $sent" == $'updated|0\nnew|0 0' ]] ||
      echo "$(date -u +%FT%TZ) $sub ${out//$'\n'/ } sent|$sent"
  done < "$state/members"
}

if [[ "${1:-}" == "--sync" ]]; then
  [[ -s "$state/members" ]] || exit 0
  [[ -e "$state/ok" ]] || touch "$state/ok"
  if sync_members; then
    touch "$state/ok"
    rm -f "$state/alerted"
    exit 0
  fi
  echo "$(date -u +%FT%TZ) FAILED" >&2
  if [[ -n "$(find "$state/ok" -mmin +60)" && ! -e "$state/alerted" && -x "$notify" ]]; then
    "$notify" -e "Emerald Exchange" -s "Plex watch sync is failing" -i warning \
      -d "Plex and Emerald have not shared plays for an hour. See /var/log/exchange-plex-watch.log" &&
      touch "$state/alerted"
  fi
  exit 1
fi

sub="${1:?member sub}"
account="${2:?plex account id}"
mode="${3:-preview}"
check_ids "$sub" "$account"
case "$mode" in
  preview) finish=ROLLBACK ;;
  --apply) finish=COMMIT ;;
  *) echo "third argument is --apply or nothing" >&2; exit 2 ;;
esac

if [[ "${EEX_ON_NAS:-0}" != "1" ]]; then
  exec ssh -o ConnectTimeout=10 "${NAS_USER:-root}@${NAS_HOST:-theemeraldexchange}" \
    "EEX_ON_NAS=1 bash -s -- $sub $account $mode" < "$0"
fi

mkdir -p "$state"
if [[ "$mode" == "--apply" ]]; then
  backup="$appdata/exchange-backend/data/backups/media-$(date -u +%Y%m%dT%H%M%SZ)-pre-plex-watch.db"
  sqlite3 "$db" ".timeout 10000" ".backup '$backup'" < /dev/null
  echo "backup|$backup"
fi
copy_plays "$sub" "$account" "$finish"
echo "$finish"
