#!/usr/bin/env bash
# Offline test of import-plex-collections.sh against two small fixture
# databases: a Plex library (only the tables and columns the importer reads)
# and a media.db built from media-core's own migrations. No NAS access.
set -euo pipefail
here="$(cd -- "$(dirname -- "$0")" && pwd)"
tmp="$(mktemp -d)"
trap 'chmod -R u+w "$tmp"; rm -rf "$tmp"' EXIT
plex="$tmp/plex/com.plexapp.plugins.library.db"
media="$tmp/media.db"
import="$here/import-plex-collections.sh"

fail() { echo "FAIL: $1" >&2; exit 1; }
msql() { sqlite3 "$media" "$1"; }
sum() { cksum < "$1"; }

mkdir -p "$tmp/plex"
sqlite3 "$plex" <<'SQL'
CREATE TABLE section_locations (id INTEGER PRIMARY KEY, library_section_id INTEGER, root_path TEXT);
CREATE TABLE metadata_items (id INTEGER PRIMARY KEY, library_section_id INTEGER, parent_id INTEGER,
  metadata_type INTEGER, title TEXT, "index" INTEGER);
CREATE TABLE tags (id INTEGER PRIMARY KEY, metadata_item_id INTEGER, tag TEXT COLLATE NOCASE, tag_type INTEGER);
CREATE TABLE taggings (id INTEGER PRIMARY KEY, metadata_item_id INTEGER, tag_id INTEGER);
CREATE TABLE media_items (id INTEGER PRIMARY KEY, metadata_item_id INTEGER);
CREATE TABLE media_parts (id INTEGER PRIMARY KEY, media_item_id INTEGER, file TEXT);
INSERT INTO section_locations VALUES (1, 1, '/data/media/Movies'), (2, 2, '/data/media/tv_shows/');
-- Collections. The two Marvels share one tag, as in the real library; Ghibli's
-- tag is linked by metadata_item_id under another title.
INSERT INTO metadata_items VALUES
  (100, 1, NULL, 18, 'Christmas', 900), (101, 1, NULL, 18, 'Marvel', 901),
  (102, 2, NULL, 18, 'Marvel', 901), (103, 1, NULL, 18, 'Ghibli', NULL),
  (104, 2, NULL, 18, 'Empty', 904),
  (1, 1, NULL, 1, 'Elf', NULL), (2, 1, NULL, 1, 'Home Alone', NULL),
  (3, 1, NULL, 1, 'Missing Movie', NULL), (4, 1, NULL, 1, 'Iron Man', NULL),
  (5, 1, NULL, 1, 'My Neighbor Totoro', NULL),
  (10, 2, NULL, 2, 'Loki', NULL), (11, 2, 10, 3, 'Season 1', 1),
  (12, 2, 11, 4, 'Glorious Purpose', 1), (13, 2, 11, 4, 'The Variant', 2);
INSERT INTO tags VALUES (900, NULL, 'Christmas', 2), (901, NULL, 'Marvel', 2),
  (902, 103, 'Studio Ghibli', 2), (903, NULL, 'Christmas', 1), (904, NULL, 'Empty', 2);
INSERT INTO taggings VALUES (1, 1, 900), (2, 2, 900), (3, 3, 900), (4, 4, 903),
  (5, 4, 901), (6, 10, 901), (7, 11, 901), (8, 5, 902);
INSERT INTO media_items VALUES (1, 1), (2, 2), (3, 2), (4, 3), (5, 4), (6, 5), (12, 12), (13, 13);
INSERT INTO media_parts VALUES
  (1, 1, '/data/media/Movies/Elf (2003)/Elf.mkv'),
  (2, 2, '/old/Movies/Home Alone (1990)/gone.avi'),
  (3, 3, '/data/media/Movies/Home Alone (1990)/HA.mkv'),
  (4, 4, '/data/media/Movies/Missing (2001)/m.mkv'),
  (5, 5, '/data/media/Movies/Iron Man (2008)/im.mkv'),
  (6, 6, '/data/media/Movies/My Neighbor Totoro (1988)/t.mkv'),
  (7, 12, '/Users/someone/tv_shows/Loki/Season 1/Loki.S01E01.mkv'),
  (8, 13, ''),
  (9, 12, '/data/media/tv_shows/Loki/Season 1/Loki.S01E01.proper.mkv');
SQL
chmod a-w "$plex" "$tmp/plex"

for f in "$here"/../crates/media-core/migrations/0*.sql; do sqlite3 "$media" < "$f"; done
sqlite3 "$media" <<'SQL'
CREATE TABLE schema_migrations (version INTEGER PRIMARY KEY, applied_at TEXT NOT NULL, checksum TEXT NOT NULL);
WITH RECURSIVE v(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM v WHERE n < 26)
INSERT INTO schema_migrations SELECT n, 't', '' FROM v;
INSERT INTO media_files (id, path, size_bytes, mtime, audio_tracks_json, subtitle_tracks_json, scanned_at) VALUES
  (1, '/media/Movies/Elf (2003)/Elf.mkv', 1, 't', '[]', '[]', 't'),
  (2, '/media/Movies/Home Alone (1990)/HA.mkv', 1, 't', '[]', '[]', 't'),
  (3, '/media/Movies/Iron Man (2008)/im.mkv', 1, 't', '[]', '[]', 't'),
  (4, '/media/Movies/My Neighbor Totoro (1988)/t.mkv', 1, 't', '[]', '[]', 't'),
  (5, '/media/tv_shows/Loki/Season 1/Loki.S01E01.mkv', 1, 't', '[]', '[]', 't'),
  (6, '/media/Movies/Extra (2010)/x.mkv', 1, 't', '[]', '[]', 't');
INSERT INTO movies (id, title, added_at, file_id) VALUES
  (1, 'Elf', 't', 1), (2, 'Home Alone', 't', 2), (3, 'Iron Man', 't', 3), (4, 'Totoro', 't', 4), (6, 'Extra', 't', 6);
INSERT INTO shows (id, title, added_at) VALUES (7, 'Loki', 't');
INSERT INTO episodes (show_id, season, episode, file_id) VALUES (7, 1, 1, 5);
-- A member already made "christmas" with Home Alone and a title Plex lacks.
INSERT INTO collections (id, sub, name, created_at, updated_at) VALUES (1, 'plex:other', 'christmas', 't', 't');
INSERT INTO collection_items VALUES (1, 'movie', 2, 't'), (1, 'movie', 6, 't');
SQL
plex_sum="$(sum "$plex")"
media_sum="$(sum "$media")"

# Arguments.
if "$import" "$plex" "$media" > /dev/null 2>&1; then fail "two arguments were accepted"; fi
if "$import" "$plex" "$media" "x'; DROP" > /dev/null 2>&1; then fail "a malformed sub was accepted"; fi

# Dry run (the default): the report, and nothing written anywhere. The two
# Marvels are one line; Empty has no titles in Plex.
out="$("$import" "$plex" "$media" plex:owner)"
want="Christmas: 3 in Plex, 2 matched, 1 unmatched; exists, 1 to add
  unmatched: Missing Movie
Empty: 0 in Plex, 0 matched, 0 unmatched; new, 0 to add (not made: nothing matched)
Ghibli: 1 in Plex, 1 matched, 0 unmatched; new, 1 to add
Marvel: 3 in Plex, 2 matched, 1 unmatched; new, 2 to add
  unmatched: Season 1 (Plex type 3, not a movie or show)
dry run: nothing written (--apply writes)"
[[ "$out" == "$want" ]] || fail "dry run said:
$out"
[[ "$(sum "$media")" == "$media_sum" ]] || fail "the dry run changed media.db"

# Apply.
"$import" --apply "$plex" "$media" plex:owner > "$tmp/out" || fail "apply failed: $(cat "$tmp/out")"
got="$(msql "SELECT c.name || '|' || c.sub || '|' || group_concat(i.media_kind || i.media_id, ',' ORDER BY i.rowid)
  FROM collections c JOIN collection_items i ON i.collection_id = c.id
  GROUP BY c.id ORDER BY c.name COLLATE NOCASE")"
want="christmas|plex:other|movie2,movie6,movie1
Ghibli|plex:owner|movie4
Marvel|plex:owner|movie3,show7"
[[ "$got" == "$want" ]] || fail "after apply:
$got"
grep -q '^applied: 2 collections made, 4 titles added$' "$tmp/out" || fail "apply said: $(cat "$tmp/out")"

# Idempotent: a second run adds nothing and the report says so.
"$import" --apply "$plex" "$media" plex:owner > "$tmp/out"
grep -q '^applied: 0 collections made, 0 titles added$' "$tmp/out" || fail "second apply said: $(cat "$tmp/out")"
[[ "$(msql 'SELECT COUNT(*) FROM collections')|$(msql 'SELECT COUNT(*) FROM collection_items')" == "3|6" ]] \
  || fail "the second apply changed the rows"
"$import" "$plex" "$media" plex:owner | grep -q 'Marvel: 3 in Plex, 2 matched, 1 unmatched; exists, 0 to add' \
  || fail "the dry run after apply still has titles to add"
[[ "$(sum "$plex")" == "$plex_sum" ]] || fail "the Plex database changed"

# A media.db that media-core has not migrated to household collections.
msql "DELETE FROM schema_migrations WHERE version = 26"
before="$(sum "$media")"
if "$import" --apply "$plex" "$media" plex:owner > /dev/null 2>&1; then fail "apply ran on schema 25"; fi
[[ "$(sum "$media")" == "$before" ]] || fail "the refused apply wrote"

echo "import-plex-collections: all checks passed"
