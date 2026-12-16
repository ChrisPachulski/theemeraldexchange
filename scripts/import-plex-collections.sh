#!/usr/bin/env bash
# Copy Plex's movie and TV collections into media-core's household collections.
# Run once by the operator on the NAS host, after media-core is on schema 26
# (household collections). Plex's database is only ever opened read-only.
#
#   scripts/import-plex-collections.sh [--dry-run|--apply] <plex-library.db> <media.db> <owner-sub>
#
#   --dry-run  (default) print each collection with its matched and unmatched
#              counts and the unmatched titles; writes nothing.
#   --apply    write in one transaction: a collection whose name is new is made
#              and owned by <owner-sub> (unless none of its titles matched);
#              one that exists (same name, any case, any owner) only gains the
#              titles it lacks. Nothing is deleted, and a second run adds nothing.
#
# On the NAS:
#   plex="/mnt/user/appdata/Plex-Media-Server/Library/Application Support/Plex Media Server/Plug-in Support/Databases/com.plexapp.plugins.library.db"
#   media=/mnt/user/appdata/exchange-backend/media-core-db/media.db
#
# How Plex holds a collection: a metadata_items row with metadata_type 18 in a
# library section; its members are the taggings of its tag (tag_type 2), found
# by the collection's "index" (the tag id), by tags.metadata_item_id, or by the
# tag's title. Members are movies (type 1) or shows (type 2); anything else is
# reported unmatched. Same-named collections in different sections (Movies and
# TV) become one.
#
# Matching: Plex and media-core mount the library at different prefixes
# (/data/media/Movies vs /media/Movies), so files are compared from the
# library folder name down (Movies/Up (2009)/Up.mkv). A movie matches by any
# of its files; a show by any of its episodes' files.
set -euo pipefail

usage() {
  echo "usage: $0 [--dry-run|--apply] <plex-library.db> <media.db> <owner-sub>" >&2
  exit 2
}

mode=dry-run
args=()
for a in "$@"; do
  case "$a" in
    --dry-run) mode=dry-run ;;
    --apply) mode=apply ;;
    -*) usage ;;
    *) args+=("$a") ;;
  esac
done
[[ ${#args[@]} -eq 3 ]] || usage
plex="${args[0]}"
media="${args[1]}"
owner="${args[2]}"
[[ -f "$plex" ]] || { echo "no Plex database at $plex" >&2; exit 1; }
[[ -f "$media" ]] || { echo "no media-core database at $media" >&2; exit 1; }
[[ "$owner" =~ ^[a-z]+:[A-Za-z0-9._-]+$ ]] || { echo "owner-sub looks wrong: $owner" >&2; exit 2; }

if [[ "$mode" == "apply" ]]; then
  schema="$(sqlite3 -readonly "$media" 'SELECT COALESCE(MAX(version), 0) FROM schema_migrations')"
  if (( schema < 26 )); then
    echo "media.db is on schema $schema; deploy media-core with household collections (26) first" >&2
    exit 1
  fi
fi

tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT

# 1. Read Plex, read-only, into INSERT statements for the temp tables below.
# Every statement is a SELECT. Only plain columns are read: Plex's own FTS
# tokenizers are never needed, so stock sqlite3 opens the file.
# A section's library folder: the last part of its root path (Movies, tv_shows).
FOLDER="SELECT library_section_id AS section,
  replace(rtrim(root_path, '/'), rtrim(rtrim(root_path, '/'), replace(rtrim(root_path, '/'), '/', '')), '') AS name
  FROM section_locations"
# One row per (collection, member title), in the order the titles were added.
MEMBER="SELECT c.title AS collection, mi.metadata_type AS type, mi.id AS plex_id, mi.title AS title,
  mi.library_section_id AS section, MIN(tg.id) AS ord
  FROM metadata_items c
  JOIN tags t ON t.tag_type = 2 AND (t.id = c.\"index\" OR t.metadata_item_id = c.id OR t.tag = c.title)
  JOIN taggings tg ON tg.tag_id = t.id
  JOIN metadata_items mi ON mi.id = tg.metadata_item_id AND mi.library_section_id = c.library_section_id
  WHERE c.metadata_type = 18
  GROUP BY c.id, mi.id"
sqlite3 -readonly -bail "$plex" > "$tmp/plex.sql" <<SQL
.mode insert plex_collection
SELECT DISTINCT title FROM metadata_items WHERE metadata_type = 18;
.mode insert plex_folder
WITH folder AS ($FOLDER)
SELECT DISTINCT name FROM folder WHERE name <> '';
.mode insert plex_member
WITH member AS ($MEMBER)
SELECT collection, type, plex_id, title, ord FROM member;
.mode insert plex_key
WITH folder AS ($FOLDER), member AS ($MEMBER),
file AS (
  SELECT m.plex_id, m.section, i.id AS item FROM member m
  JOIN media_items i ON i.metadata_item_id = m.plex_id WHERE m.type = 1
  UNION ALL
  SELECT m.plex_id, m.section, i.id FROM member m
  JOIN metadata_items s ON s.parent_id = m.plex_id
  JOIN metadata_items e ON e.parent_id = s.id
  JOIN media_items i ON i.metadata_item_id = e.id WHERE m.type = 2
)
SELECT DISTINCT x.plex_id, substr(p.file, instr(p.file, '/' || f.name || '/') + 1)
FROM file x JOIN media_parts p ON p.media_item_id = x.item
JOIN folder f ON f.section = x.section AND f.name <> ''
WHERE instr(p.file, '/' || f.name || '/') > 0;
SQL

# 2. Match against media-core and report; with --apply, write.
now="$(date -u +%Y-%m-%dT%H:%M:%S+00:00)"
owner_sql="${owner//\'/\'\'}"
{
  cat <<'SQL'
.bail on
.timeout 5000
CREATE TEMP TABLE plex_collection (name TEXT);
CREATE TEMP TABLE plex_folder (name TEXT);
CREATE TEMP TABLE plex_member (collection TEXT, type INTEGER, plex_id INTEGER, title TEXT, ord INTEGER);
CREATE TEMP TABLE plex_key (plex_id INTEGER, key TEXT);
SQL
  cat "$tmp/plex.sql"
  cat <<'SQL'
CREATE TEMP TABLE mc_file AS
  SELECT f.id AS file_id, substr(f.path, instr(f.path, '/' || d.name || '/') + 1) AS key
  FROM main.media_files f JOIN plex_folder d ON instr(f.path, '/' || d.name || '/') > 0;
CREATE INDEX temp.mc_file_key ON mc_file (key);
CREATE INDEX temp.plex_key_id ON plex_key (plex_id);
CREATE TEMP TABLE matched AS
  SELECT p.collection, p.type, p.title, p.ord,
    CASE p.type WHEN 1 THEN 'movie' WHEN 2 THEN 'show' END AS kind,
    CASE p.type
      WHEN 1 THEN (SELECT mv.id FROM plex_key k JOIN mc_file m ON m.key = k.key
                   JOIN main.movies mv ON mv.file_id = m.file_id
                   WHERE k.plex_id = p.plex_id ORDER BY mv.id LIMIT 1)
      WHEN 2 THEN (SELECT e.show_id FROM plex_key k JOIN mc_file m ON m.key = k.key
                   JOIN main.episodes e ON e.file_id = m.file_id
                   WHERE k.plex_id = p.plex_id
                   GROUP BY e.show_id ORDER BY COUNT(*) DESC, e.show_id LIMIT 1)
    END AS media_id
  FROM plex_member p;
CREATE TEMP TABLE have AS
  SELECT c.name, i.media_kind, i.media_id FROM main.collections c
  JOIN main.collection_items i ON i.collection_id = c.id;
.mode list
.separator ''
SELECT printf('%s: %d in Plex, %d matched, %d unmatched; %s, %d to add',
    n.name, COUNT(m.title), COUNT(m.media_id), COUNT(m.title) - COUNT(m.media_id),
    CASE WHEN n.made THEN 'exists' ELSE 'new' END,
    (SELECT COUNT(DISTINCT a.kind || ':' || a.media_id) FROM matched a
     WHERE a.collection = n.name AND a.media_id IS NOT NULL
       AND NOT EXISTS (SELECT 1 FROM have h WHERE h.name = a.collection COLLATE NOCASE
                       AND h.media_kind = a.kind AND h.media_id = a.media_id)))
  || CASE WHEN NOT n.made AND COUNT(m.media_id) = 0 THEN ' (not made: nothing matched)' ELSE '' END
  || COALESCE((SELECT group_concat(char(10) || '  unmatched: ' || u.title
         || CASE WHEN u.kind IS NULL THEN ' (Plex type ' || u.type || ', not a movie or show)' ELSE '' END, '')
      FROM (SELECT * FROM matched WHERE collection = n.name AND media_id IS NULL ORDER BY ord) u), '')
FROM (SELECT DISTINCT p.name, EXISTS (SELECT 1 FROM main.collections c WHERE c.name = p.name COLLATE NOCASE) AS made
      FROM plex_collection p) n
LEFT JOIN matched m ON m.collection = n.name
GROUP BY n.name ORDER BY n.name;
SQL
  if [[ "$mode" == "apply" ]]; then
    cat <<SQL
CREATE TEMP TABLE before AS SELECT
  (SELECT COUNT(*) FROM main.collections) AS collections,
  (SELECT COUNT(*) FROM main.collection_items) AS items;
BEGIN IMMEDIATE;
INSERT INTO main.collections (sub, name, created_at, updated_at)
  SELECT '$owner_sql', n.collection, '$now', '$now'
  FROM (SELECT DISTINCT collection FROM matched WHERE media_id IS NOT NULL) n
  WHERE NOT EXISTS (SELECT 1 FROM main.collections c WHERE c.name = n.collection COLLATE NOCASE)
  ORDER BY n.collection;
INSERT OR IGNORE INTO main.collection_items (collection_id, media_kind, media_id, added_at)
  SELECT c.id, m.kind, m.media_id, '$now'
  FROM matched m JOIN main.collections c ON c.name = m.collection COLLATE NOCASE
  WHERE m.media_id IS NOT NULL
  ORDER BY c.id, m.ord;
UPDATE main.collections SET updated_at = '$now'
  WHERE id IN (SELECT collection_id FROM main.collection_items WHERE added_at = '$now');
COMMIT;
SELECT printf('applied: %d collections made, %d titles added',
  (SELECT COUNT(*) FROM main.collections) - collections,
  (SELECT COUNT(*) FROM main.collection_items) - items) FROM before;
SQL
  else
    echo "SELECT 'dry run: nothing written (--apply writes)';"
  fi
} > "$tmp/run.sql"

if [[ "$mode" == "apply" ]]; then
  sqlite3 "$media" < "$tmp/run.sql"
else
  sqlite3 -readonly "$media" < "$tmp/run.sql"
fi
