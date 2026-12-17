#!/usr/bin/env bash
# Copy what a Plex account has played into a member's Emerald watch state.
#
#   scripts/import-plex-watch.sh <member sub> <plex account id>           preview
#   scripts/import-plex-watch.sh <member sub> <plex account id> --apply   write
#   import-plex-watch.sh --sync     on the NAS, from cron: every line
#                                   "<member sub> <plex account id>" of
#                                   $PLEX_SYNC_DIR/members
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
# --apply backs the database up first. --sync does not (it runs every few
# minutes and the nightly backup covers it); it prints only when it copied
# something, and alerts through Unraid's notifier after an hour of failures.
set -euo pipefail

appdata=/mnt/user/appdata
state="${PLEX_SYNC_DIR:-$appdata/exchange-backend/plex-sync}"
db="${MEDIA_DB:-$appdata/exchange-backend/media-core-db/media.db}"
plex="${PLEX_DB:-$appdata/Plex-Media-Server/Library/Application Support/Plex Media Server/Plug-in Support/Databases/com.plexapp.plugins.library.db}"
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

sync_members() {
  local sub account out
  while read -r sub account; do
    [[ -z "$sub" || "$sub" == \#* ]] && continue
    check_ids "$sub" "$account" || return 1
    out=$(copy_plays "$sub" "$account" COMMIT) || return 1
    [[ "$out" == $'updated|0\nnew|0' ]] ||
      echo "$(date -u +%FT%TZ) $sub ${out//$'\n'/ }"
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
      -d "Plays in Plex have not reached Emerald for an hour. See /var/log/exchange-plex-watch.log" &&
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
