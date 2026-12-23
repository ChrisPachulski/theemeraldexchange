//! Made-up Plex library databases for tests, shared by media-core's and the
//! gateway's (`#[path]`). They find bugs; they say nothing about how much of
//! a real library matches.

use std::path::{Path, PathBuf};

use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode};
use sqlx::{ConnectOptions, Connection, SqliteConnection};

pub struct PlexDb {
    pub conn: SqliteConnection,
    pub path: PathBuf,
}

/// What a movie, show or episode is made of; the ids go into tags of type 314.
#[derive(Default, Clone, Copy)]
pub struct New<'a> {
    pub guid: &'a str,
    pub ids: &'a [&'a str],
    pub title: &'a str,
    pub year: Option<i64>,
    pub file: Option<(&'a str, i64)>,
}

// Each crate's tests use only a part of it.
#[allow(dead_code)]
impl PlexDb {
    /// `<dir>/com.plexapp.plugins.library.db`, in WAL mode as Plex keeps it,
    /// with a movie library (section 1) and a TV library (section 2).
    pub async fn create(dir: &Path, movies: &str, shows: &str) -> Self {
        Self::with_schema(dir, include_str!("schema.sql"), movies, shows).await
    }

    pub async fn with_schema(dir: &Path, schema: &str, movies: &str, shows: &str) -> Self {
        std::fs::create_dir_all(dir).unwrap();
        let path = dir.join("com.plexapp.plugins.library.db");
        let mut conn = SqliteConnectOptions::new()
            .filename(&path)
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            // Plex's own; the import must cope without it.
            .collation("icu_root", |a, b| a.to_lowercase().cmp(&b.to_lowercase()))
            .connect()
            .await
            .unwrap();
        sqlx::raw_sql(sqlx::AssertSqlSafe(schema))
            .execute(&mut conn)
            .await
            .unwrap();
        let mut db = PlexDb { conn, path };
        db.sql(&format!(
            "INSERT INTO accounts (id, name) VALUES (0, ''), (1, 'robin'), (7001, 'kim'); \
             INSERT INTO section_locations (library_section_id, root_path) \
             VALUES (1, '{movies}'), (2, '{shows}');"
        ))
        .await;
        db
    }

    pub async fn sql(&mut self, sql: &str) {
        sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
            .execute(&mut self.conn)
            .await
            .unwrap_or_else(|e| panic!("{e}: {sql}"));
    }

    async fn item(
        &mut self,
        section: i64,
        kind: i64,
        parent: Option<i64>,
        index: Option<i64>,
        n: New<'_>,
    ) -> i64 {
        let id = sqlx::query(
            "INSERT INTO metadata_items \
             (library_section_id, metadata_type, parent_id, \"index\", guid, title, title_sort, year, added_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6, ?7, 1500000000)",
        )
        .bind(section)
        .bind(kind)
        .bind(parent)
        .bind(index)
        .bind(n.guid)
        .bind(n.title)
        .bind(n.year)
        .execute(&mut self.conn)
        .await
        .unwrap()
        .last_insert_rowid();
        for tag in n.ids {
            self.tag(id, tag, 314, None).await;
        }
        if let Some((file, size)) = n.file {
            self.file(id, section, file, size).await;
        }
        id
    }

    /// Attach one tag, reusing its row.
    pub async fn tag(&mut self, item: i64, tag: &str, kind: i64, order: Option<i64>) {
        let found: Option<i64> =
            sqlx::query_scalar("SELECT id FROM tags WHERE tag = ? AND tag_type = ?")
                .bind(tag)
                .bind(kind)
                .fetch_optional(&mut self.conn)
                .await
                .unwrap();
        let tag_id = match found {
            Some(id) => id,
            None => sqlx::query("INSERT INTO tags (tag, tag_type) VALUES (?, ?)")
                .bind(tag)
                .bind(kind)
                .execute(&mut self.conn)
                .await
                .unwrap()
                .last_insert_rowid(),
        };
        sqlx::query("INSERT INTO taggings (metadata_item_id, tag_id, \"index\") VALUES (?, ?, ?)")
            .bind(item)
            .bind(tag_id)
            .bind(order)
            .execute(&mut self.conn)
            .await
            .unwrap();
    }

    pub async fn file(&mut self, item: i64, section: i64, file: &str, size: i64) {
        let media = sqlx::query(
            "INSERT INTO media_items (metadata_item_id, library_section_id) VALUES (?, ?)",
        )
        .bind(item)
        .bind(section)
        .execute(&mut self.conn)
        .await
        .unwrap()
        .last_insert_rowid();
        sqlx::query("INSERT INTO media_parts (media_item_id, file, size) VALUES (?, ?, ?)")
            .bind(media)
            .bind(file)
            .bind(size)
            .execute(&mut self.conn)
            .await
            .unwrap();
    }

    pub async fn movie(&mut self, n: New<'_>) -> i64 {
        self.item(1, 1, None, None, n).await
    }

    pub async fn show(&mut self, n: New<'_>) -> i64 {
        self.item(2, 2, None, None, n).await
    }

    pub async fn season(&mut self, show: i64, number: i64) -> i64 {
        let guid = format!("season-{show}-{number}");
        let n = New {
            guid: &guid,
            ..New::default()
        };
        self.item(2, 3, Some(show), Some(number), n).await
    }

    pub async fn episode(&mut self, season: i64, number: i64, n: New<'_>) -> i64 {
        self.item(2, 4, Some(season), Some(number), n).await
    }

    /// An account's state of a guid: plays, position, last viewed.
    pub async fn seen(&mut self, account: i64, guid: &str, views: i64, secs: i64, at: Option<i64>) {
        sqlx::query(
            "INSERT INTO metadata_item_settings \
             (account_id, guid, view_count, view_offset, last_viewed_at) VALUES (?, ?, ?, ?, ?)",
        )
        .bind(account)
        .bind(guid)
        .bind(views)
        .bind((secs > 0).then_some(secs * 1000))
        .bind(at)
        .execute(&mut self.conn)
        .await
        .unwrap();
    }

    /// A collection in a section, its members in tagging order.
    pub async fn collection(
        &mut self,
        section: i64,
        name: &str,
        extra: &str,
        items: &[(i64, i64)],
    ) {
        for (item, order) in items {
            self.tag(*item, name, 2, Some(*order)).await;
        }
        let tag: Option<i64> =
            sqlx::query_scalar("SELECT id FROM tags WHERE tag = ? AND tag_type = 2")
                .bind(name)
                .fetch_optional(&mut self.conn)
                .await
                .unwrap();
        sqlx::query(
            "INSERT INTO metadata_items (library_section_id, metadata_type, title, \"index\", extra_data, guid) \
             VALUES (?, 18, ?, ?, ?, 'collection://' || ?)",
        )
        .bind(section)
        .bind(name)
        .bind(tag)
        .bind(extra)
        .bind(name)
        .execute(&mut self.conn)
        .await
        .unwrap();
    }

    /// Add the full-text table on Plex's own tokenizer, which stock SQLite
    /// can neither create nor open, then close. The file is left as Plex
    /// leaves it after a clean stop.
    pub async fn close(mut self) -> PathBuf {
        self.sql(
            "PRAGMA writable_schema = ON; \
             INSERT INTO sqlite_master (type, name, tbl_name, rootpage, sql) VALUES \
             ('table', 'fts4_metadata_titles_icu', 'fts4_metadata_titles_icu', 0, \
              'CREATE VIRTUAL TABLE fts4_metadata_titles_icu USING fts4(content=\"metadata_items\", \
               title, title_sort, original_title, tokenize=collating)'); \
             PRAGMA writable_schema = OFF;",
        )
        .await;
        self.conn.close().await.unwrap();
        self.path
    }
}
