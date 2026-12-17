#!/usr/bin/env bash
# Runs sync-plex-themes.sh against throwaway databases and a stand-in Plex.
set -euo pipefail
cd "$(dirname "$0")"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
export MEDIA_DB="$tmp/media.db" PLEX_DB="$tmp/plex lib.db" THEMES_DIR="$tmp/the themes" PLEX_PREFS="$tmp/Preferences.xml"
echo '<Preferences PlexOnlineToken="tok"/>' > "$PLEX_PREFS"
mkdir "$tmp/bin" "$THEMES_DIR"
cat > "$tmp/bin/curl" <<'SH'
#!/usr/bin/env bash
[[ "$(cat)" == 'header = "X-Plex-Token: tok"' && "$*" != *tok* ]] || exit 22
url="${*: -1}"; url="${url#http://127.0.0.1:32400}"
out=/dev/stdout
while (($#)); do [[ "$1" != -o ]] || out="$2"; shift; done
case "$url" in
  */theme/*) echo "tune $url" > "$out" ;;
  */103) exit 22 ;;
  *) echo "<Directory title=\"x\" theme=\"$url/theme/9\" type=\"show\">" > "$out" ;;
esac
SH
chmod +x "$tmp/bin/curl"
export PATH="$tmp/bin:$PATH"

sqlite3 "$MEDIA_DB" "
CREATE TABLE media_files (id INTEGER PRIMARY KEY, path TEXT);
CREATE TABLE shows (id INTEGER PRIMARY KEY);
CREATE TABLE episodes (id INTEGER PRIMARY KEY, show_id INTEGER, file_id INTEGER);
INSERT INTO media_files VALUES (1,'/media/a1'),(2,'/media/a2'),(3,'/media/a3'),(4,'/media/b1');
INSERT INTO shows VALUES (1),(2),(3);
INSERT INTO episodes VALUES (1,1,1),(2,1,2),(3,1,3),(4,2,4);"
# Shows: 101 and 102 both hold show 1 (102 more of it), 103 show 2.
sqlite3 "$PLEX_DB" "
CREATE TABLE metadata_items (id INTEGER PRIMARY KEY, parent_id INTEGER, metadata_type INTEGER, user_music_url TEXT, deleted_at INTEGER);
CREATE TABLE media_items (id INTEGER PRIMARY KEY, metadata_item_id INTEGER);
CREATE TABLE media_parts (id INTEGER PRIMARY KEY, media_item_id INTEGER, file TEXT, deleted_at INTEGER);
INSERT INTO metadata_items VALUES (101,NULL,2,'m',NULL),(102,NULL,2,'m',NULL),(103,NULL,2,'m',NULL),
  (201,101,3,'',NULL),(202,102,3,'',NULL),(203,103,3,'',NULL),
  (301,201,4,'',NULL),(302,202,4,'',NULL),(303,202,4,'',NULL),(304,203,4,'',NULL);
INSERT INTO media_items VALUES (1,301),(2,302),(3,303),(4,304);
INSERT INTO media_parts VALUES (1,1,'/data/media/a1',NULL),(2,2,'/data/media/a2',NULL),(3,3,'/data/media/a3',NULL),(4,4,'/data/media/b1',NULL);"
echo old > "$THEMES_DIR/77.mp3"
fail() { echo "FAIL $1" >&2; exit 1; }

if ./sync-plex-themes.sh > "$tmp/log" 2>&1; then fail "a tune Plex would not give passed"; fi
grep -q "added 1 removed 1 failed 1" "$tmp/log" || fail "first run: $(cat "$tmp/log")"
[[ "$(cat "$THEMES_DIR/1.mp3")" == "tune /library/metadata/102/theme/9" ]] || fail "wrong show's tune"
[[ ! -e "$THEMES_DIR/77.mp3" ]] || fail "kept a tune for a show that is gone"
echo "ok copies, picks the fuller show, drops the gone one, reports a failure"
sqlite3 "$PLEX_DB" "UPDATE metadata_items SET user_music_url='' WHERE id=103"
./sync-plex-themes.sh | grep -q "added 0 removed 0 failed 0" || fail "second run copied again"
[[ "$(ls -A "$THEMES_DIR")" == 1.mp3 ]] || fail "left something behind"
echo "ok a second run has nothing to do"
