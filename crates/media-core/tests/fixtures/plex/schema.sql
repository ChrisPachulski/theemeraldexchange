-- The parts of a recent Plex library database the import reads, written from
-- the publicly documented schema (no real database was available), including
-- what stock SQLite cannot run: an index on the icu_root collation. The
-- full-text table with Plex's own tokenizer is added by the fixture, because
-- stock SQLite refuses even to create it.
CREATE TABLE accounts (id INTEGER PRIMARY KEY, name varchar(255), hashed_password varchar(255),
  salt varchar(255), created_at dt_integer(8), updated_at dt_integer(8));
CREATE TABLE library_sections (id INTEGER PRIMARY KEY AUTOINCREMENT NOT NULL, name varchar(255),
  section_type integer, agent varchar(255), scanner varchar(255));
CREATE TABLE section_locations (id INTEGER PRIMARY KEY AUTOINCREMENT NOT NULL,
  library_section_id integer, root_path varchar(255), available boolean DEFAULT 't');
CREATE TABLE metadata_items (id INTEGER PRIMARY KEY AUTOINCREMENT NOT NULL,
  library_section_id integer, parent_id integer, metadata_type integer, guid varchar(255),
  media_item_count integer, title varchar(255), title_sort varchar(255) COLLATE NOCASE,
  original_title varchar(255), studio varchar(255), rating float, summary text,
  "index" integer, absolute_index integer, duration integer, content_rating varchar(255),
  added_at dt_integer(8), created_at dt_integer(8), updated_at dt_integer(8),
  deleted_at dt_integer(8), originally_available_at dt_integer(8), year integer,
  extra_data varchar(255), hash varchar(255), slug varchar(255));
CREATE INDEX index_metadata_items_on_guid ON metadata_items (guid);
CREATE INDEX index_metadata_items_on_metadata_type ON metadata_items (metadata_type);
CREATE INDEX index_title_sort_icu ON metadata_items (title_sort COLLATE icu_root);
CREATE TABLE metadata_item_settings (id INTEGER PRIMARY KEY AUTOINCREMENT NOT NULL,
  account_id integer, guid varchar(255), rating float, view_offset integer, view_count integer,
  last_viewed_at dt_integer(8), created_at dt_integer(8), updated_at dt_integer(8),
  skip_count integer DEFAULT 0, last_skipped_at dt_integer(8) DEFAULT NULL,
  changed_at integer(8) DEFAULT '0', extra_data varchar(255), last_rated_at integer(8));
CREATE INDEX index_metadata_item_settings_on_guid ON metadata_item_settings (guid);
CREATE TABLE metadata_item_views (id INTEGER PRIMARY KEY AUTOINCREMENT NOT NULL,
  account_id integer, guid varchar(255), metadata_type integer, library_section_id integer,
  grandparent_title varchar(255), parent_index integer, parent_title varchar(255),
  "index" integer, title varchar(255), thumb_url varchar(255), viewed_at dt_integer(8),
  grandparent_guid varchar(255), originally_available_at dt_integer(8), device_id integer);
CREATE TABLE media_items (id INTEGER PRIMARY KEY AUTOINCREMENT NOT NULL,
  library_section_id integer, section_location_id integer, metadata_item_id integer,
  type_id integer, width integer, height integer, size integer(8), duration integer,
  container varchar(255), video_codec varchar(255), deleted_at dt_integer(8));
CREATE TABLE media_parts (id INTEGER PRIMARY KEY AUTOINCREMENT NOT NULL, media_item_id integer,
  directory_id integer, hash varchar(255), open_subtitle_hash varchar(255), file varchar(255),
  "index" integer, size integer(8), duration integer, deleted_at dt_integer(8));
CREATE TABLE tags (id INTEGER PRIMARY KEY AUTOINCREMENT NOT NULL, metadata_item_id integer,
  tag varchar(255) COLLATE NOCASE, tag_type integer, user_thumb_url varchar(255),
  extra_data varchar(255), key varchar(255), parent_id integer);
CREATE TABLE taggings (id INTEGER PRIMARY KEY AUTOINCREMENT NOT NULL, metadata_item_id integer,
  tag_id integer, "index" integer, text varchar(255), time_offset integer,
  end_time_offset integer, extra_data varchar(255));
CREATE INDEX index_taggings_on_metadata_item_id ON taggings (metadata_item_id);
