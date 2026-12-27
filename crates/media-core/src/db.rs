//! `media.db` connection + a minimal migrator that honors the cross-service
//! convention from `server/services/migrator.ts`: a `schema_migrations`
//! ledger of `(version, applied_at, checksum)`, integer versions applied in
//! order. Checksum = sha256 hex of the CRLF-normalized migration SQL.

use sha2::{Digest, Sha256};
use sqlx::sqlite::{SqliteConnectOptions, SqlitePool, SqlitePoolOptions};

/// Rows a connection's thread may read ahead of the task that asked for them.
/// With sqlx's 50, a page of a few hundred rows stopped that thread and woke
/// it again for every 50 of them.
pub const ROW_BUFFER: usize = 4096;

/// Stops SQLite counting its allocations. A service calls it first in `main`:
/// SQLite takes the setting only before its first use.
///
/// SQLite keeps a running total of the memory it holds and takes one
/// process-wide lock on every allocation and free to do it. A service reads
/// through five pooled connections, each on a thread of its own, and they all
/// queued on that lock: the TV guide answered no faster on eight connections
/// than on one. Nothing here reads the totals (`sqlite3_memory_used`,
/// `sqlite3_status`, the heap-limit pragmas).
///
/// False, with a warning, when SQLite was in use already.
pub fn stop_counting_allocations() -> bool {
    let off: std::ffi::c_int = 0;
    // SAFETY: sqlite3_config with this option reads one int after it. It may
    // not run beside another SQLite call, and a service makes none before this.
    let rc =
        unsafe { libsqlite3_sys::sqlite3_config(libsqlite3_sys::SQLITE_CONFIG_MEMSTATUS, off) };
    if rc != libsqlite3_sys::SQLITE_OK {
        tracing::warn!(
            "SQLite keeps its allocation counters (sqlite3_config: {rc}): connections will queue on their lock"
        );
    }
    rc == libsqlite3_sys::SQLITE_OK
}

/// Embedded migrations, applied in ascending version order. Add a new file
/// under `migrations/` and a row here — that is the SINGLE source of truth for
/// the schema version: [`crate::SCHEMA_VERSION`] is derived from the last entry
/// here (see lib.rs), so there is no second constant to keep in lockstep.
pub const MIGRATIONS: &[(i64, &str, &str)] = &[
    (1, "0001_init", include_str!("../migrations/0001_init.sql")),
    (
        2,
        "0002_media_metadata",
        include_str!("../migrations/0002_media_metadata.sql"),
    ),
    (
        3,
        "0003_search_fts",
        include_str!("../migrations/0003_search_fts.sql"),
    ),
    (
        4,
        "0004_media_markers",
        include_str!("../migrations/0004_media_markers.sql"),
    ),
    (
        5,
        "0005_music",
        include_str!("../migrations/0005_music.sql"),
    ),
    (
        6,
        "0006_playlists_collections",
        include_str!("../migrations/0006_playlists_collections.sql"),
    ),
    (
        7,
        "0007_extra_content",
        include_str!("../migrations/0007_extra_content.sql"),
    ),
    (
        8,
        "0008_album_art",
        include_str!("../migrations/0008_album_art.sql"),
    ),
    (
        9,
        "0009_episode_negcache",
        include_str!("../migrations/0009_episode_negcache.sql"),
    ),
    (
        10,
        "0010_content_rating",
        include_str!("../migrations/0010_content_rating.sql"),
    ),
    (
        11,
        "0011_movie_rating_negcache",
        include_str!("../migrations/0011_movie_rating_negcache.sql"),
    ),
    (
        12,
        "0012_movie_match_negcache",
        include_str!("../migrations/0012_movie_match_negcache.sql"),
    ),
    (
        13,
        "0013_probe_negcache",
        include_str!("../migrations/0013_probe_negcache.sql"),
    ),
    (
        14,
        "0014_podcast_owner",
        include_str!("../migrations/0014_podcast_owner.sql"),
    ),
    (
        15,
        "0015_youtube",
        include_str!("../migrations/0015_youtube.sql"),
    ),
    (
        16,
        "0016_images",
        include_str!("../migrations/0016_images.sql"),
    ),
    (
        17,
        "0017_video_codec_tag",
        include_str!("../migrations/0017_video_codec_tag.sql"),
    ),
    (
        18,
        "0018_show_split_chain",
        include_str!("../migrations/0018_show_split_chain.sql"),
    ),
    (
        19,
        "0019_show_match_rule",
        include_str!("../migrations/0019_show_match_rule.sql"),
    ),
    (
        20,
        "0020_duplicate_episode_gate",
        include_str!("../migrations/0020_duplicate_episode_gate.sql"),
    ),
    (
        21,
        "0021_episodes_file_index",
        include_str!("../migrations/0021_episodes_file_index.sql"),
    ),
    (
        22,
        "0022_absolute_episode_checks",
        include_str!("../migrations/0022_absolute_episode_checks.sql"),
    ),
    (
        23,
        "0023_show_episode_group",
        include_str!("../migrations/0023_show_episode_group.sql"),
    ),
    (
        24,
        "0024_episode_tmdb_episode",
        include_str!("../migrations/0024_episode_tmdb_episode.sql"),
    ),
    (
        25,
        "0025_spoken_language_checks",
        include_str!("../migrations/0025_spoken_language_checks.sql"),
    ),
    (
        26,
        "0026_household_collections",
        include_str!("../migrations/0026_household_collections.sql"),
    ),
    (
        27,
        "0027_match_lock",
        include_str!("../migrations/0027_match_lock.sql"),
    ),
    (
        28,
        "0028_match_overrides",
        include_str!("../migrations/0028_match_overrides.sql"),
    ),
    (
        29,
        "0029_episode_text_gate",
        include_str!("../migrations/0029_episode_text_gate.sql"),
    ),
    (
        30,
        "0030_second_reading_proposals",
        include_str!("../migrations/0030_second_reading_proposals.sql"),
    ),
    (
        31,
        "0031_second_reading_standing_id",
        include_str!("../migrations/0031_second_reading_standing_id.sql"),
    ),
    (
        32,
        "0032_subtitle_prep",
        include_str!("../migrations/0032_subtitle_prep.sql"),
    ),
    (
        33,
        "0033_marker_detection",
        include_str!("../migrations/0033_marker_detection.sql"),
    ),
    (
        34,
        "0034_content_marks",
        include_str!("../migrations/0034_content_marks.sql"),
    ),
    (
        35,
        "0035_plex_import_seen",
        include_str!("../migrations/0035_plex_import_seen.sql"),
    ),
    (
        36,
        "0036_room_correction",
        include_str!("../migrations/0036_room_correction.sql"),
    ),
    (
        37,
        "0037_watch_order",
        include_str!("../migrations/0037_watch_order.sql"),
    ),
    (
        38,
        "0038_subtitle_schedule",
        include_str!("../migrations/0038_subtitle_schedule.sql"),
    ),
];

#[derive(Clone)]
pub struct Db {
    pub pool: SqlitePool,
}

impl Db {
    pub async fn connect(path: &str) -> Result<Self, sqlx::Error> {
        if let Some(parent) = std::path::Path::new(path).parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent).map_err(|e| {
                sqlx::Error::Configuration(
                    format!(
                        "failed to create parent directory {} for media database: {e}",
                        parent.display()
                    )
                    .into(),
                )
            })?;
        }
        // WAL + busy_timeout: the Node backend reads this same DB file
        // concurrently (read-only catalog queries). The default rollback
        // journal blocks readers for the duration of every scan write; WAL
        // lets them proceed, and the busy_timeout retries briefly instead of
        // failing fast with SQLITE_BUSY when the writer holds the lock.
        let opts = SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(true)
            .journal_mode(sqlx::sqlite::SqliteJournalMode::Wal)
            .busy_timeout(std::time::Duration::from_secs(5))
            .foreign_keys(true)
            .row_buffer_size(ROW_BUFFER);
        let pool = SqlitePoolOptions::new()
            .max_connections(5)
            // No ping per acquire: a local file has no peer that can hang up, and the
            // pool still pings each connection when it is handed back.
            .test_before_acquire(false)
            .connect_with(opts)
            .await?;
        let db = Db { pool };
        db.migrate().await?;
        Ok(db)
    }

    /// In-memory DB for tests.
    pub async fn connect_memory() -> Result<Self, sqlx::Error> {
        let opts = SqliteConnectOptions::new()
            .filename(":memory:")
            .foreign_keys(true);
        // A single connection so the in-memory DB persists across queries.
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(opts)
            .await?;
        let db = Db { pool };
        db.migrate().await?;
        Ok(db)
    }

    pub async fn migrate(&self) -> Result<(), sqlx::Error> {
        migrate(&self.pool, MIGRATIONS, allow_checksum_mismatch_from_env()).await
    }

    pub async fn schema_version(&self) -> Result<i64, sqlx::Error> {
        sqlx::query_scalar("SELECT COALESCE(MAX(version), 0) FROM schema_migrations")
            .fetch_one(&self.pool)
            .await
    }
}

/// Operator escape hatch for deliberate repairs, mirroring the recommender
/// migrator's ALLOW_MIGRATION_CHECKSUM_MISMATCH contract.
pub fn allow_checksum_mismatch_from_env() -> bool {
    std::env::var("ALLOW_MIGRATION_CHECKSUM_MISMATCH")
        .map(|v| v == "1")
        .unwrap_or(false)
}

/// Apply `migrations` (ascending `(version, name, sql)`) to `pool` under the
/// `schema_migrations` ledger convention. Shared by every Rust service that
/// owns a SQLite file (media.db here, iptv.db in the iptv crate).
pub async fn migrate(
    pool: &SqlitePool,
    migrations: &[(i64, &str, &str)],
    allow_checksum_mismatch: bool,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS schema_migrations (\
         version INTEGER PRIMARY KEY, \
         applied_at TEXT NOT NULL, \
         checksum TEXT NOT NULL)",
    )
    .execute(pool)
    .await?;

    let current: i64 =
        sqlx::query_scalar("SELECT COALESCE(MAX(version), 0) FROM schema_migrations")
            .fetch_one(pool)
            .await?;

    // Verify already-applied versions against the embedded SQL before
    // touching anything (the recommender migrates through this too): a recorded
    // checksum that no longer matches means the DB schema was produced by
    // a DIFFERENT migration text than this binary carries — running new
    // migrations on top of an unknown schema corrupts silently. Fail the
    // boot loudly instead; ALLOW_MIGRATION_CHECKSUM_MISMATCH=1 is the
    // operator escape hatch for a deliberate repair (after which the
    // stored checksum should be fixed up to match).
    let applied: Vec<(i64, String)> =
        sqlx::query_as("SELECT version, checksum FROM schema_migrations")
            .fetch_all(pool)
            .await?;
    for (version, name, sql) in migrations {
        let Some((_, stored)) = applied.iter().find(|(v, _)| v == version) else {
            continue;
        };
        let expected = checksum(sql);
        // A row written before the ledger kept checksums (prod server.db
        // v1-4) carries '' and so nothing to compare: record the embedded
        // checksum, as the Node migrator went on past it.
        if stored.is_empty() {
            sqlx::query("UPDATE schema_migrations SET checksum = ? WHERE version = ?")
                .bind(&expected)
                .bind(version)
                .execute(pool)
                .await?;
            tracing::info!(
                version,
                name,
                "recorded the checksum of a pre-ledger migration row"
            );
            continue;
        }
        if *stored != expected {
            if allow_checksum_mismatch {
                tracing::warn!(
                    version,
                    name,
                    "migration checksum mismatch allowed by \
                     ALLOW_MIGRATION_CHECKSUM_MISMATCH=1; embedded SQL no \
                     longer matches what was applied to this database"
                );
                continue;
            }
            return Err(sqlx::Error::Configuration(
                format!(
                    "migration checksum mismatch on applied migration {version} ({name}): \
                     the embedded SQL no longer matches what was applied to this database \
                     (stored {stored}, embedded {expected}). Restore the original \
                     migration, or set ALLOW_MIGRATION_CHECKSUM_MISMATCH=1 for a \
                     deliberate repair."
                )
                .into(),
            ));
        }
    }

    for (version, name, sql) in migrations {
        if *version > current {
            let mut tx = pool.begin().await?;
            if *version == 26 && *name == "0026_household_collections" {
                reserve_household_names(&mut tx).await?;
            }
            // `sql` is a compile-time-constant migration string from an
            // embedded migrations table (never user input). sqlx 0.9 requires
            // an explicit safety assertion for non-'static SQL; audited safe.
            sqlx::raw_sql(sqlx::AssertSqlSafe(*sql))
                .execute(&mut *tx)
                .await?;
            sqlx::query(
                "INSERT INTO schema_migrations (version, applied_at, checksum) VALUES (?, ?, ?)",
            )
            .bind(version)
            .bind(now_rfc3339())
            .bind(checksum(sql))
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            tracing::info!("applied migration {name} (v{version})");
        }
    }
    Ok(())
}

/// Migration 26 appends an id to duplicate names. A member may already own
/// that exact name, even under the old per-member uniqueness rule. Allocate
/// names in the same transaction before running the immutable migration SQL.
/// SQLite NOCASE folds ASCII only. Reserve *all* original names first.
async fn reserve_household_names(db: &mut sqlx::SqliteConnection) -> Result<(), sqlx::Error> {
    use std::collections::HashSet;
    let rows: Vec<(i64, String)> = sqlx::query_as("SELECT id, name FROM collections ORDER BY id")
        .fetch_all(&mut *db)
        .await?;
    let mut reserved: HashSet<_> = rows
        .iter()
        .map(|(_, name)| name.to_ascii_lowercase())
        .collect();
    let mut seen = HashSet::new();
    for (id, name) in rows {
        if seen.insert(name.to_ascii_lowercase()) {
            continue;
        }
        let mut candidate = format!("{name} ({id})");
        let mut n = 1usize;
        while !reserved.insert(candidate.to_ascii_lowercase()) {
            n += 1;
            candidate = format!("{name} ({id}-{n})");
        }
        sqlx::query("UPDATE collections SET name = ? WHERE id = ?")
            .bind(candidate)
            .bind(id)
            .execute(&mut *db)
            .await?;
    }
    Ok(())
}

fn now_rfc3339() -> String {
    chrono::Utc::now().to_rfc3339()
}

fn checksum(sql: &str) -> String {
    let normalized = sql.replace("\r\n", "\n");
    let mut hasher = Sha256::new();
    hasher.update(normalized.as_bytes());
    let digest = hasher.finalize();
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schema_version_matches_last_migration() {
        // SCHEMA_VERSION is derived from MIGRATIONS, so this can only fail if
        // someone reintroduces a hand-maintained literal. Guarding it keeps the
        // /health schema gate trustworthy.
        let last = MIGRATIONS.last().expect("at least one migration").0;
        assert_eq!(
            crate::SCHEMA_VERSION,
            last,
            "SCHEMA_VERSION must equal the last migration version"
        );
    }

    #[test]
    fn migration_versions_are_dense_and_ascending() {
        // 1-based, strictly increasing by 1. A gap or duplicate would let the
        // migrator skip or mis-apply a migration while the derived
        // SCHEMA_VERSION still looked plausible.
        for (i, (version, _, _)) in MIGRATIONS.iter().enumerate() {
            assert_eq!(
                *version,
                (i as i64) + 1,
                "migration {i} has version {version}; expected {}",
                i + 1
            );
        }
    }

    /// A ledger row written before checksums existed (prod server.db v1-4
    /// carry '') has nothing to compare: it is filled in, not a boot failure.
    /// A recorded checksum that differs still stops the boot.
    #[tokio::test]
    async fn an_empty_legacy_checksum_is_backfilled_and_a_real_mismatch_still_fails() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        let migs: &[(i64, &str, &str)] = &[
            (1, "0001_a.sql", "CREATE TABLE a (x INTEGER);"),
            (2, "0002_b.sql", "CREATE TABLE b (x INTEGER);"),
        ];
        migrate(&pool, migs, false).await.unwrap();
        sqlx::query("UPDATE schema_migrations SET checksum = '' WHERE version = 1")
            .execute(&pool)
            .await
            .unwrap();

        migrate(&pool, migs, false).await.unwrap();
        let stored: String =
            sqlx::query_scalar("SELECT checksum FROM schema_migrations WHERE version = 1")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(stored, checksum(migs[0].2));

        sqlx::query("UPDATE schema_migrations SET checksum = 'deadbeef' WHERE version = 2")
            .execute(&pool)
            .await
            .unwrap();
        assert!(migrate(&pool, migs, false).await.is_err());
    }

    /// 0033 rebuilds media_markers (a new marker type, millisecond columns):
    /// every row written under the old shape survives it, with its edges
    /// carried into the new columns, and the index is still there.
    #[tokio::test]
    async fn the_marker_table_rebuild_keeps_every_existing_row() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        let before: Vec<_> = MIGRATIONS.iter().filter(|m| m.0 < 33).copied().collect();
        migrate(&pool, &before, false).await.unwrap();
        for (kind, id, marker, start, end, source) in [
            ("movie", 7, "intro", 0, 90, "manual"),
            ("movie", 7, "credits", 5400, 5700, "imported"),
            ("episode", 3, "intro", 61, 121, "detected"),
        ] {
            sqlx::query(
                "INSERT INTO media_markers (media_kind, media_id, marker_type, start_secs, \
                 end_secs, source, updated_at) VALUES (?, ?, ?, ?, ?, ?, 'then')",
            )
            .bind(kind)
            .bind(id)
            .bind(marker)
            .bind(start)
            .bind(end)
            .bind(source)
            .execute(&pool)
            .await
            .unwrap();
        }
        // The old table refuses a recap.
        let recap = "INSERT INTO media_markers (media_kind, media_id, marker_type, start_secs, \
                     end_secs, source, updated_at) VALUES ('episode', 3, 'recap', 0, 40, 'detected', 'now')";
        assert!(sqlx::query(recap).execute(&pool).await.is_err());

        migrate(&pool, MIGRATIONS, false).await.unwrap();
        type Row = (
            String,
            i64,
            String,
            i64,
            i64,
            String,
            String,
            Option<i64>,
            Option<i64>,
        );
        let rows: Vec<Row> = sqlx::query_as(
            "SELECT media_kind, media_id, marker_type, start_secs, end_secs, source, updated_at, \
             start_ms, end_ms FROM media_markers ORDER BY media_kind, media_id, marker_type",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        let row = |kind: &str, id, marker: &str, start: i64, end: i64, source: &str| -> Row {
            (
                kind.into(),
                id,
                marker.into(),
                start,
                end,
                source.into(),
                "then".into(),
                Some(start * 1000),
                Some(end * 1000),
            )
        };
        assert_eq!(
            rows,
            vec![
                row("episode", 3, "intro", 61, 121, "detected"),
                row("movie", 7, "credits", 5400, 5700, "imported"),
                row("movie", 7, "intro", 0, 90, "manual"),
            ]
        );
        // The new table takes a recap, still refuses an unknown type and a
        // second marker of one type, and kept its index.
        sqlx::query(recap).execute(&pool).await.unwrap();
        assert!(
            sqlx::query(sqlx::AssertSqlSafe(recap.replace("'recap'", "'outro'")))
                .execute(&pool)
                .await
                .is_err()
        );
        assert!(sqlx::query(recap).execute(&pool).await.is_err());
        let objects: Vec<String> = sqlx::query_scalar(
            "SELECT name FROM sqlite_master WHERE tbl_name LIKE 'media_markers%' ORDER BY name",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(
            objects,
            [
                "media_markers",
                "media_markers_by_item",
                "sqlite_autoindex_media_markers_1"
            ]
        );
    }

    #[tokio::test]
    async fn migrate_is_idempotent_and_sets_version() {
        let db = Db::connect_memory().await.unwrap();
        let expected = crate::SCHEMA_VERSION;
        assert_eq!(db.schema_version().await.unwrap(), expected);
        // Running again must not error or duplicate.
        db.migrate().await.unwrap();
        assert_eq!(db.schema_version().await.unwrap(), expected);
        // Core tables exist.
        let n: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name IN \
             ('media_files','movies','shows','episodes','media_watch_state','scan_state')",
        )
        .fetch_one(&db.pool)
        .await
        .unwrap();
        assert_eq!(n, 6);
        // The FTS5 search tables (§7-7) exist too.
        let fts: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM sqlite_master WHERE name IN \
             ('movies_fts','shows_fts','episodes_fts')",
        )
        .fetch_one(&db.pool)
        .await
        .unwrap();
        assert_eq!(fts, 3, "FTS5 virtual tables must be created by 0003");
    }

    #[tokio::test]
    async fn episode_negcache_columns_exist_after_migration() {
        // S0 item 4: migration 0009 adds the negative-result cache columns the
        // scanner uses to stop re-probing permanently-404 episodes. Without them
        // `episode_lookup_due` / `record_episode_lookup_failure` can't persist
        // state and the retry storm returns.
        let db = Db::connect_memory().await.unwrap();
        let cols: Vec<String> =
            sqlx::query_scalar("SELECT name FROM pragma_table_info('episodes')")
                .fetch_all(&db.pool)
                .await
                .unwrap();
        assert!(
            cols.iter().any(|c| c == "tmdb_lookup_attempts"),
            "episodes must have tmdb_lookup_attempts; got {cols:?}"
        );
        assert!(
            cols.iter().any(|c| c == "tmdb_lookup_failed_at"),
            "episodes must have tmdb_lookup_failed_at; got {cols:?}"
        );
        // The default keeps existing rows re-probeable (0 attempts, no failure
        // stamp) rather than mass-suppressing the current library. `dflt_value`
        // comes back as the raw SQL text, so compare as text.
        let default_attempts: Option<String> = sqlx::query_scalar(
            "SELECT dflt_value FROM pragma_table_info('episodes') \
             WHERE name = 'tmdb_lookup_attempts'",
        )
        .fetch_one(&db.pool)
        .await
        .unwrap();
        assert_eq!(default_attempts.as_deref(), Some("0"));
    }

    #[tokio::test]
    async fn content_rating_columns_exist_after_migration() {
        // S2 item S3: migration 0010 adds the US certification / content-rating
        // column the parental gate filters on. Without it the scanner cannot
        // persist a rating and the /api/media library exposes nothing a
        // restricted profile can be blocked on.
        let db = Db::connect_memory().await.unwrap();
        let movie_cols: Vec<String> =
            sqlx::query_scalar("SELECT name FROM pragma_table_info('movies')")
                .fetch_all(&db.pool)
                .await
                .unwrap();
        assert!(
            movie_cols.iter().any(|c| c == "content_rating"),
            "movies must have content_rating; got {movie_cols:?}"
        );
        let show_cols: Vec<String> =
            sqlx::query_scalar("SELECT name FROM pragma_table_info('shows')")
                .fetch_all(&db.pool)
                .await
                .unwrap();
        assert!(
            show_cols.iter().any(|c| c == "content_rating"),
            "shows must have content_rating; got {show_cols:?}"
        );
        // Nullable with no default: an un-enriched row reads NULL ("unknown"),
        // which the client treats like an unrated item rather than being
        // mass-hidden until a rescan backfills it.
        let default_rating: Option<String> = sqlx::query_scalar(
            "SELECT dflt_value FROM pragma_table_info('movies') \
             WHERE name = 'content_rating'",
        )
        .fetch_one(&db.pool)
        .await
        .unwrap();
        assert_eq!(default_rating, None);
    }

    #[tokio::test]
    async fn movie_match_negcache_columns_exist_after_migration() {
        // Migration 0012 adds the match-search negative cache columns the scanner
        // uses to stop re-searching unmatchable (NULL tmdb_id) movies every scan.
        let db = Db::connect_memory().await.unwrap();
        let cols: Vec<String> = sqlx::query_scalar("SELECT name FROM pragma_table_info('movies')")
            .fetch_all(&db.pool)
            .await
            .unwrap();
        assert!(
            cols.iter().any(|c| c == "match_lookup_attempts"),
            "movies must have match_lookup_attempts; got {cols:?}"
        );
        assert!(
            cols.iter().any(|c| c == "match_lookup_failed_at"),
            "movies must have match_lookup_failed_at; got {cols:?}"
        );
        // Default keeps the current library re-searchable (0 attempts).
        let default_attempts: Option<String> = sqlx::query_scalar(
            "SELECT dflt_value FROM pragma_table_info('movies') \
             WHERE name = 'match_lookup_attempts'",
        )
        .fetch_one(&db.pool)
        .await
        .unwrap();
        assert_eq!(default_attempts.as_deref(), Some("0"));
    }

    #[tokio::test]
    async fn images_table_and_audiobook_art_path_exist_after_migration() {
        let db = Db::connect_memory().await.unwrap();
        let cols: Vec<String> = sqlx::query_scalar("SELECT name FROM pragma_table_info('images')")
            .fetch_all(&db.pool)
            .await
            .unwrap();
        for c in [
            "key",
            "blurhash",
            "width",
            "height",
            "fetched_at",
            "failed_at",
            "attempts",
        ] {
            assert!(cols.iter().any(|n| n == c), "images.{c} missing: {cols:?}");
        }
        let art: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM pragma_table_info('audiobooks') WHERE name = 'art_path'",
        )
        .fetch_one(&db.pool)
        .await
        .unwrap();
        assert_eq!(art, 1, "0016 adds audiobooks.art_path");
    }

    #[tokio::test]
    async fn video_codec_tag_column_exists_and_is_null_for_old_rows() {
        // 0017 adds media_files.video_codec_tag. A row written before it (no
        // tag in the INSERT) must read NULL -- "not probed yet" -- so the
        // direct-play decision keeps today's behavior until the backfill runs.
        let db = Db::connect_memory().await.unwrap();
        let cols: Vec<String> =
            sqlx::query_scalar("SELECT name FROM pragma_table_info('media_files')")
                .fetch_all(&db.pool)
                .await
                .unwrap();
        assert!(
            cols.iter().any(|c| c == "video_codec_tag"),
            "media_files must have video_codec_tag; got {cols:?}"
        );
        sqlx::query(
            "INSERT INTO media_files (path, size_bytes, mtime, container, video_codec, \
             audio_tracks_json, subtitle_tracks_json, scanned_at) \
             VALUES ('/m/a.mp4', 1, 't', 'mov', 'hevc', '[]', '[]', 't')",
        )
        .execute(&db.pool)
        .await
        .unwrap();
        let tag: Option<String> =
            sqlx::query_scalar("SELECT video_codec_tag FROM media_files WHERE path = '/m/a.mp4'")
                .fetch_one(&db.pool)
                .await
                .unwrap();
        assert_eq!(tag, None);
    }

    #[tokio::test]
    async fn migrate_fails_loud_on_applied_checksum_mismatch() {
        // An applied migration whose recorded checksum no longer matches the
        // embedded SQL means the DB schema came from a different migration
        // text than this binary carries; boot must fail, not run blind.
        let db = Db::connect_memory().await.unwrap();
        sqlx::query("UPDATE schema_migrations SET checksum = 'tampered' WHERE version = 1")
            .execute(&db.pool)
            .await
            .unwrap();

        let err = match migrate(&db.pool, MIGRATIONS, false).await {
            Ok(()) => panic!("migrate must fail on a checksum mismatch"),
            Err(e) => e.to_string(),
        };
        assert!(
            err.contains("checksum mismatch") && err.contains("ALLOW_MIGRATION_CHECKSUM_MISMATCH"),
            "error must name the mismatch and the escape hatch, got: {err}"
        );
    }

    #[tokio::test]
    async fn migrate_mismatch_escape_hatch_allows_boot() {
        // The deliberate-repair path: with the escape hatch set the mismatch
        // is logged but boot proceeds, and the schema version is unchanged.
        let db = Db::connect_memory().await.unwrap();
        sqlx::query("UPDATE schema_migrations SET checksum = 'tampered' WHERE version = 1")
            .execute(&db.pool)
            .await
            .unwrap();

        migrate(&db.pool, MIGRATIONS, true)
            .await
            .expect("escape hatch must allow boot despite the mismatch");
        assert_eq!(db.schema_version().await.unwrap(), crate::SCHEMA_VERSION);
    }

    #[tokio::test]
    async fn migrate_verifies_checksums_match_on_healthy_db() {
        // Sanity for the verification path itself: an untampered DB passes
        // strict verification (no false positives on the recorded hashes).
        let db = Db::connect_memory().await.unwrap();
        migrate(&db.pool, MIGRATIONS, false)
            .await
            .expect("healthy ledger must verify clean");
    }

    #[tokio::test]
    async fn file_backed_db_uses_wal_with_busy_timeout() {
        // The Node backend reads the same file concurrently; the connection
        // must come up in WAL mode with a non-zero busy_timeout, not the
        // default rollback journal that blocks readers during scan writes.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("media.db");
        let db = Db::connect(path.to_str().unwrap()).await.unwrap();

        let mode: String = sqlx::query_scalar("PRAGMA journal_mode")
            .fetch_one(&db.pool)
            .await
            .unwrap();
        assert_eq!(mode.to_lowercase(), "wal");

        let timeout_ms: i64 = sqlx::query_scalar("PRAGMA busy_timeout")
            .fetch_one(&db.pool)
            .await
            .unwrap();
        assert!(
            timeout_ms >= 5000,
            "busy_timeout must be set (got {timeout_ms}ms)"
        );
    }

    #[tokio::test]
    async fn connect_surfaces_directory_creation_failure() {
        // Create a regular file, then ask to open a DB whose parent directory
        // would have to be created *underneath* that file. `create_dir_all`
        // cannot succeed, so the error must be attributed to directory
        // creation rather than being swallowed and re-surfacing later as a
        // confusing connect error.
        let mut blocker = std::env::temp_dir();
        blocker.push(format!("media_core_db_test_blocker_{}", std::process::id()));
        std::fs::write(&blocker, b"not a directory").unwrap();

        // <blocker>/subdir/media.db — the parent <blocker>/subdir cannot be
        // created because <blocker> is a file.
        let db_path = blocker.join("subdir").join("media.db");
        let result = Db::connect(db_path.to_str().unwrap()).await;

        std::fs::remove_file(&blocker).ok();

        // `Db` is not `Debug`, so match on the Result rather than `expect_err`.
        let msg = match result {
            Ok(_) => panic!("connect should fail when the parent dir cannot be created"),
            Err(e) => e.to_string(),
        };
        assert!(
            msg.contains("failed to create parent directory"),
            "error should attribute the failure to directory creation, got: {msg}"
        );
    }

    #[tokio::test]
    async fn household_collection_upgrade_reserves_existing_suffixes_and_is_restartable() {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        migrate(&pool, &MIGRATIONS[..25], false).await.unwrap();
        for (sub, name) in [
            ("plex:1", "Christmas"),
            ("plex:2", "christmas"),
            ("plex:2", "christmas (2)"),
            ("plex:3", "Christmas (2-2)"),
            ("plex:4", "CHRISTMAS"),
        ] {
            sqlx::query(
                "INSERT INTO collections(sub,name,created_at,updated_at) VALUES (?,?,'t','t')",
            )
            .bind(sub)
            .bind(name)
            .execute(&pool)
            .await
            .unwrap();
        }
        sqlx::query("INSERT INTO collection_items VALUES (2,'movie',7,'t')")
            .execute(&pool)
            .await
            .unwrap();
        for _ in 0..2 {
            migrate(&pool, MIGRATIONS, false).await.unwrap();
            let names: Vec<String> = sqlx::query_scalar("SELECT name FROM collections ORDER BY id")
                .fetch_all(&pool)
                .await
                .unwrap();
            assert_eq!(
                names,
                [
                    "Christmas",
                    "christmas (2-3)",
                    "christmas (2)",
                    "Christmas (2-2)",
                    "CHRISTMAS (5)"
                ]
            );
            let owner: String = sqlx::query_scalar(
                "SELECT sub FROM collections JOIN collection_items ON id = collection_id WHERE media_id = 7"
            ).fetch_one(&pool).await.unwrap();
            assert_eq!(owner, "plex:2");
        }
    }

    #[tokio::test]
    async fn household_collection_names_keep_old_rows_and_become_unique() {
        // 0026: collections were per member, so two members may hold one name.
        // The later row is renamed rather than lost, then names are unique
        // across the household without case.
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        let before: Vec<_> = MIGRATIONS.iter().copied().filter(|m| m.0 < 26).collect();
        migrate(&pool, &before, false).await.unwrap();
        for (sub, name) in [
            ("plex:1", "Christmas"),
            ("plex:2", "christmas"),
            ("plex:2", "Ghibli"),
        ] {
            sqlx::query(
                "INSERT INTO collections (sub, name, created_at, updated_at) VALUES (?, ?, 't', 't')",
            )
            .bind(sub)
            .bind(name)
            .execute(&pool)
            .await
            .unwrap();
        }
        sqlx::query("INSERT INTO collection_items VALUES (2, 'movie', 7, 't')")
            .execute(&pool)
            .await
            .unwrap();
        migrate(&pool, MIGRATIONS, false).await.unwrap();
        let names: Vec<(i64, String)> =
            sqlx::query_as("SELECT id, name FROM collections ORDER BY id")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(
            names,
            vec![
                (1, "Christmas".into()),
                (2, "christmas (2)".into()),
                (3, "Ghibli".into())
            ]
        );
        let items: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM collection_items")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(items, 1);
        let dup = sqlx::query(
            "INSERT INTO collections (sub, name, created_at, updated_at) VALUES ('plex:3', 'GHIBLI', 't', 't')",
        )
        .execute(&pool)
        .await;
        assert!(dup.is_err(), "a household name is taken whatever the case");
    }
}
