use super::*;
use crate::models::{AudioTrack, SubtitleTrack};

/// A TMDB client with no key never matches — exercises the
/// best-effort/no-enrichment path without network access.
fn no_tmdb() -> TmdbClient {
    TmdbClient::new(None)
}

fn sample_probe() -> FileProbe {
    FileProbe {
        container: Some("matroska".into()),
        duration_secs: Some(7200),
        video_codec: Some("hevc".into()),
        video_height: Some(1080),
        video_profile: Some("Main 10".into()),
        video_codec_tag: None,
        hdr_format: Some("hdr10".into()),
        audio_tracks: vec![AudioTrack {
            index: 1,
            codec: Some("eac3".into()),
            channels: Some(6),
            language: Some("eng".into()),
            title: None,
        }],
        subtitle_tracks: vec![SubtitleTrack {
            index: 2,
            codec: Some("subrip".into()),
            language: Some("eng".into()),
            title: None,
            forced: false,
        }],
        format_tags: Default::default(),
        chapters: Vec::new(),
    }
}

async fn count(db: &Db, table: &str) -> i64 {
    // Test-only helper; `table` is a hardcoded test literal. sqlx 0.9
    // requires an explicit safety assertion for non-'static SQL.
    sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT COUNT(*) FROM {table}")))
        .fetch_one(&db.pool)
        .await
        .unwrap()
}

/// Insert a minimal `media_files` row and return its id. `episodes.file_id`
/// is a foreign key into `media_files`, so episode upserts need a real id.
async fn seed_media_file(db: &Db, path: &str) -> i64 {
    seed_media_file_h(db, path, 1080).await
}

/// Like [`seed_media_file`] but with an explicit `video_height`, for the
/// dual-version quality-preference tests.
async fn seed_media_file_h(db: &Db, path: &str, height: i64) -> i64 {
    sqlx::query(
        "INSERT INTO media_files \
             (path, size_bytes, mtime, container, duration_secs, video_codec, \
              video_height, video_profile, hdr_format, audio_tracks_json, \
              subtitle_tracks_json, scanned_at) \
             VALUES (?, 1, 't', 'mkv', 1, 'h264', ?, NULL, NULL, '[]', '[]', 't')",
    )
    .bind(path)
    .bind(height)
    .execute(&db.pool)
    .await
    .unwrap();
    sqlx::query_scalar("SELECT id FROM media_files WHERE path = ?")
        .bind(path)
        .fetch_one(&db.pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn movie_indexes_media_file_and_movie_row() {
    let db = Db::connect_memory().await.unwrap();
    let parsed = ParsedName::Movie {
        title: "Blade Runner".into(),
        year: Some(1982),
    };
    index_file(
        &db,
        "/lib/Blade Runner (1982).mkv",
        1234,
        "2024-01-01T00:00:00+00:00",
        &sample_probe(),
        &parsed,
        &no_tmdb(),
    )
    .await
    .unwrap();

    assert_eq!(count(&db, "media_files").await, 1);
    assert_eq!(count(&db, "movies").await, 1);
    assert_eq!(count(&db, "shows").await, 0);
    assert_eq!(count(&db, "episodes").await, 0);

    let (title, year): (String, Option<i64>) =
        sqlx::query_as("SELECT title, year FROM movies LIMIT 1")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(title, "Blade Runner");
    assert_eq!(year, Some(1982));

    // Probe fields persisted, tracks round-trip through JSON.
    let (container, codec, audio_json): (Option<String>, Option<String>, String) =
        sqlx::query_as("SELECT container, video_codec, audio_tracks_json FROM media_files LIMIT 1")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(container.as_deref(), Some("matroska"));
    assert_eq!(codec.as_deref(), Some("hevc"));
    let audio: Vec<AudioTrack> = serde_json::from_str(&audio_json).unwrap();
    assert_eq!(audio.len(), 1);
    assert_eq!(audio[0].language.as_deref(), Some("eng"));
}

#[tokio::test]
async fn episode_indexes_media_file_show_and_episode() {
    let db = Db::connect_memory().await.unwrap();
    let parsed = ParsedName::Episode {
        show: "The Wire".into(),
        season: 2,
        episode: 5,
    };
    index_file(
        &db,
        "/lib/The Wire - S02E05.mkv",
        42,
        "2024-02-02T00:00:00+00:00",
        &sample_probe(),
        &parsed,
        &no_tmdb(),
    )
    .await
    .unwrap();

    assert_eq!(count(&db, "media_files").await, 1);
    assert_eq!(count(&db, "shows").await, 1);
    assert_eq!(count(&db, "episodes").await, 1);
    assert_eq!(count(&db, "movies").await, 0);

    let (season, episode): (i64, i64) =
        sqlx::query_as("SELECT season, episode FROM episodes LIMIT 1")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!((season, episode), (2, 5));
}

#[tokio::test]
async fn reindexing_same_path_is_idempotent() {
    let db = Db::connect_memory().await.unwrap();
    let parsed = ParsedName::Movie {
        title: "Heat".into(),
        year: Some(1995),
    };
    let path = "/lib/Heat (1995).mkv";
    for _ in 0..3 {
        index_file(
            &db,
            path,
            999,
            "2024-03-03T00:00:00+00:00",
            &sample_probe(),
            &parsed,
            &no_tmdb(),
        )
        .await
        .unwrap();
    }
    assert_eq!(count(&db, "media_files").await, 1);
    assert_eq!(count(&db, "movies").await, 1);
}

#[tokio::test]
async fn rescan_of_changed_file_preserves_ids_and_watch_state() {
    // Regression: index_file used INSERT OR REPLACE, which DELETEs the
    // conflicting media_files row, cascades movies/episodes (file_id ON
    // DELETE CASCADE), reissues new autoincrement ids, and orphans every
    // media_watch_state row keyed on the old ids. A size/mtime change on
    // rescan must keep the same file AND movie ids so watch state resolves.
    let db = Db::connect_memory().await.unwrap();
    let parsed = ParsedName::Movie {
        title: "Heat".into(),
        year: Some(1995),
    };
    let path = "/lib/Heat (1995).mkv";
    index_file(&db, path, 100, "t1", &sample_probe(), &parsed, &no_tmdb())
        .await
        .unwrap();
    let (file_id, movie_id): (i64, i64) = sqlx::query_as("SELECT file_id, id FROM movies LIMIT 1")
        .fetch_one(&db.pool)
        .await
        .unwrap();

    // Record progress against the movie, as POST /watch does.
    sqlx::query(
        "INSERT INTO media_watch_state \
             (sub, media_kind, media_id, position_secs, watched_at, completed) \
             VALUES ('plex:1', 'movie', ?, 1200, 't1', 0)",
    )
    .bind(movie_id)
    .execute(&db.pool)
    .await
    .unwrap();

    // The file changed on disk (new size + mtime) and is reindexed.
    index_file(&db, path, 200, "t2", &sample_probe(), &parsed, &no_tmdb())
        .await
        .unwrap();

    let (new_file_id, new_movie_id, size): (i64, i64, i64) = sqlx::query_as(
        "SELECT m.file_id, m.id, f.size_bytes FROM movies m \
             JOIN media_files f ON f.id = m.file_id LIMIT 1",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(new_file_id, file_id, "media_files id must be stable");
    assert_eq!(new_movie_id, movie_id, "movie id must be stable");
    assert_eq!(size, 200, "the changed stat must still be persisted");

    // The watch row still resolves to the (same) movie.
    let resumable: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM media_watch_state w \
             JOIN movies m ON m.id = w.media_id WHERE w.media_kind = 'movie'",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(resumable, 1, "watch state must survive a rescan");
}

#[tokio::test]
async fn two_episodes_share_one_show_row() {
    let db = Db::connect_memory().await.unwrap();
    let ep1 = ParsedName::Episode {
        show: "Fargo".into(),
        season: 1,
        episode: 1,
    };
    let ep2 = ParsedName::Episode {
        show: "Fargo".into(),
        season: 1,
        episode: 2,
    };
    index_file(
        &db,
        "/lib/Fargo S01E01.mkv",
        1,
        "t1",
        &sample_probe(),
        &ep1,
        &no_tmdb(),
    )
    .await
    .unwrap();
    index_file(
        &db,
        "/lib/Fargo S01E02.mkv",
        2,
        "t2",
        &sample_probe(),
        &ep2,
        &no_tmdb(),
    )
    .await
    .unwrap();

    assert_eq!(count(&db, "shows").await, 1);
    assert_eq!(count(&db, "episodes").await, 2);
    assert_eq!(count(&db, "media_files").await, 2);
}

#[tokio::test]
async fn show_year_variants_collapse_to_one_row() {
    let db = Db::connect_memory().await.unwrap();
    let ep1 = ParsedName::Episode {
        show: "Adventure Time".into(),
        season: 1,
        episode: 1,
    };
    let ep2 = ParsedName::Episode {
        show: "Adventure Time 2008".into(),
        season: 2,
        episode: 3,
    };
    index_file(
        &db,
        "/lib/at_a.mkv",
        1,
        "t1",
        &sample_probe(),
        &ep1,
        &no_tmdb(),
    )
    .await
    .unwrap();
    index_file(
        &db,
        "/lib/at_b.mkv",
        2,
        "t2",
        &sample_probe(),
        &ep2,
        &no_tmdb(),
    )
    .await
    .unwrap();

    // Both variants normalize to one show; both episodes repointed to it.
    assert_eq!(count(&db, "shows").await, 1);
    assert_eq!(count(&db, "episodes").await, 2);
    let norm: String = sqlx::query_scalar("SELECT norm_title FROM shows LIMIT 1")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(norm, "adventure time");
}

#[tokio::test]
async fn failing_tmdb_leaves_metadata_null_without_erroring() {
    let db = Db::connect_memory().await.unwrap();
    let parsed = ParsedName::Movie {
        title: "Heat".into(),
        year: Some(1995),
    };
    // No key → no match; the row still inserts with NULL tmdb_id.
    let enriched = index_file(
        &db,
        "/lib/Heat (1995).mkv",
        1,
        "t1",
        &sample_probe(),
        &parsed,
        &no_tmdb(),
    )
    .await
    .unwrap();
    assert!(!enriched);
    let tmdb_id: Option<i64> = sqlx::query_scalar("SELECT tmdb_id FROM movies LIMIT 1")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(tmdb_id, None);
}

#[tokio::test]
async fn two_files_same_tmdb_id_collapse_to_one_movie() {
    // A library with two files for one film (e.g. a 1080p and a 4K rip)
    // resolves both to the same TMDB id. They must collapse onto a single
    // movies row rather than collide on the UNIQUE tmdb_id constraint.
    let db = Db::connect_memory().await.unwrap();

    async fn seed_file(db: &Db, path: &str) -> i64 {
        sqlx::query(
            "INSERT INTO media_files \
                 (path, size_bytes, mtime, container, duration_secs, video_codec, \
                  video_height, video_profile, hdr_format, audio_tracks_json, \
                  subtitle_tracks_json, scanned_at) \
                 VALUES (?, 1, 't', 'mkv', 1, 'h264', 1080, NULL, NULL, '[]', '[]', 't')",
        )
        .bind(path)
        .execute(&db.pool)
        .await
        .unwrap();
        sqlx::query_scalar("SELECT id FROM media_files WHERE path = ?")
            .bind(path)
            .fetch_one(&db.pool)
            .await
            .unwrap()
    }

    let m = TmdbMatch {
        tmdb_id: 812,
        title: "Aladdin".into(),
        year: Some(2019),
        imdb_id: Some("tt6139732".into()),
        tvdb_id: None,
        overview: Some("A kindhearted street urchin...".into()),
        poster_path: Some("/poster.jpg".into()),
        content_rating: Some("PG".into()),
    };

    let f1 = seed_file(&db, "/media/Movies/Aladdin (2019)/Aladdin.1080p.mkv").await;
    let f2 = seed_file(&db, "/media/Movies/Aladdin (2019)/Aladdin.2160p.4K.mkv").await;

    // Both files enrich to the same tmdb_id; the second must not error.
    upsert_movie(&db, "Aladdin", Some(2019), f1, "t", Some(&m))
        .await
        .unwrap();
    upsert_movie(&db, "Aladdin", Some(2019), f2, "t", Some(&m))
        .await
        .unwrap();

    // One logical movie, not two; no UNIQUE collision.
    assert_eq!(count(&db, "movies").await, 1);
    let (tmdb_id, title): (Option<i64>, String) =
        sqlx::query_as("SELECT tmdb_id, title FROM movies LIMIT 1")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(tmdb_id, Some(812));
    assert_eq!(title, "Aladdin");
    // The US certification from the TMDB match must be persisted so the
    // parental gate has a rating to filter the downloaded library on.
    let content_rating: Option<String> =
        sqlx::query_scalar("SELECT content_rating FROM movies LIMIT 1")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(content_rating.as_deref(), Some("PG"));
}

#[tokio::test]
async fn shows_root_unparseable_basename_yields_no_movie_row() {
    // Invariant: no media file under a Shows root ever creates a movies row.
    use crate::filename::{RootKind, classify};
    use std::path::Path;
    let db = Db::connect_memory().await.unwrap();
    let path = Path::new("/media/tv_shows/Foo/random clip.mkv");
    let parsed = classify(RootKind::Shows, path, "random clip.mkv");
    assert!(!matches!(parsed, ParsedName::Movie { .. }));
    index_file(
        &db,
        "/media/tv_shows/Foo/random clip.mkv",
        1,
        "t1",
        &sample_probe(),
        &parsed,
        &no_tmdb(),
    )
    .await
    .unwrap();
    assert_eq!(count(&db, "movies").await, 0);
}

#[tokio::test]
async fn upsert_episode_binds_title_and_air_date() {
    // M8: episode title/air_date must be written when TMDB episode metadata
    // is available, not left perpetually NULL.
    let db = Db::connect_memory().await.unwrap();
    let show_id = upsert_show(&db, "Breaking Bad", "t", None).await.unwrap();
    let file_id = seed_media_file(&db, "/lib/Breaking Bad - S01E01.mkv").await;
    let ep = TmdbEpisode {
        title: Some("Pilot".into()),
        air_date: Some("2008-01-20".into()),
    };
    upsert_episode(&db, show_id, 1, 1, file_id, Some(&ep))
        .await
        .unwrap();

    let (title, air_date): (Option<String>, Option<String>) =
        sqlx::query_as("SELECT title, air_date FROM episodes LIMIT 1")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(title.as_deref(), Some("Pilot"));
    assert_eq!(air_date.as_deref(), Some("2008-01-20"));
}

#[tokio::test]
async fn upsert_episode_backfills_metadata_on_reindex() {
    // A first pass with no episode metadata leaves title/air_date NULL; a
    // later enriched pass must backfill them without clobbering on missing.
    let db = Db::connect_memory().await.unwrap();
    let show_id = upsert_show(&db, "Severance", "t", None).await.unwrap();
    let file_id = seed_media_file(&db, "/lib/Severance - S01E01.mkv").await;

    upsert_episode(&db, show_id, 1, 1, file_id, None)
        .await
        .unwrap();
    let title: Option<String> = sqlx::query_scalar("SELECT title FROM episodes LIMIT 1")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(title, None);

    let ep = TmdbEpisode {
        title: Some("Good News About Hell".into()),
        air_date: None,
    };
    upsert_episode(&db, show_id, 1, 1, file_id, Some(&ep))
        .await
        .unwrap();
    // Still exactly one row (UNIQUE upsert), now with a title backfilled.
    assert_eq!(count(&db, "episodes").await, 1);
    let title: Option<String> = sqlx::query_scalar("SELECT title FROM episodes LIMIT 1")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(title.as_deref(), Some("Good News About Hell"));
}

// ── TMDB episode negative-result cache (S0 item 4) ────────────────────
//
// A permanently-unresolvable episode (file S/E doesn't line up with TMDB's
// numbering — absolute-numbered anime, alternate-cut sitcoms) 404s forever.
// The historical short-circuit was ONLY `title IS NOT NULL`, so every
// ~hourly scan re-probed it, burning tens of thousands of TMDB calls. These
// tests lock the broadened negative-cache short-circuit.

#[test]
fn should_attempt_episode_lookup_negative_cache_rules() {
    let now = Utc::now();
    let recent = (now - chrono::Duration::days(1)).to_rfc3339();
    let stale = (now - chrono::Duration::days(EPISODE_LOOKUP_COOLDOWN_DAYS + 1)).to_rfc3339();

    // Already titled: never re-probe (the pre-existing guard).
    assert!(!should_attempt_episode_lookup(true, 0, None, now));
    // Never attempted, still NULL: due.
    assert!(should_attempt_episode_lookup(false, 0, None, now));
    // Failed recently: suppressed for the whole cooldown — this is the
    // storm the fix stops (no re-probe on the very next scan).
    assert!(!should_attempt_episode_lookup(false, 1, Some(&recent), now));
    // Failed long ago: the cooldown elapsed → due again (a renumber can
    // still recover on a monthly cadence).
    assert!(should_attempt_episode_lookup(false, 1, Some(&stale), now));
    // Past the attempt cap: permanently skipped even after the cooldown.
    assert!(!should_attempt_episode_lookup(
        false,
        EPISODE_LOOKUP_MAX_ATTEMPTS,
        Some(&stale),
        now
    ));
    // A corrupt timestamp must not wedge the episode as un-retryable.
    assert!(should_attempt_episode_lookup(
        false,
        1,
        Some("not-a-date"),
        now
    ));
}

#[tokio::test]
async fn episode_lookup_due_reads_negative_cache_state() {
    let db = Db::connect_memory().await.unwrap();
    let show_id = upsert_show(&db, "Bleach", "t", None).await.unwrap();
    let file_id = seed_media_file(&db, "/lib/Bleach - S01E020.mkv").await;

    // No row yet → a first-index lookup is due.
    assert!(
        episode_lookup_due(&db, show_id, 1, 20, Utc::now())
            .await
            .unwrap()
    );

    // Insert the episode with a NULL title (an unresolved mis-numbered ep).
    upsert_episode(&db, show_id, 1, 20, file_id, None)
        .await
        .unwrap();
    // NULL title, no failure recorded → still due.
    assert!(
        episode_lookup_due(&db, show_id, 1, 20, Utc::now())
            .await
            .unwrap()
    );

    // Record a failure → now inside the cooldown → NOT due (the second
    // consecutive scan no longer re-probes it — the gate's core behavior).
    record_episode_lookup_failure(&db, show_id, 1, 20)
        .await
        .unwrap();
    assert!(
        !episode_lookup_due(&db, show_id, 1, 20, Utc::now())
            .await
            .unwrap()
    );

    // ...but due again once the cooldown has elapsed (simulate a future now).
    let later = Utc::now() + chrono::Duration::days(EPISODE_LOOKUP_COOLDOWN_DAYS + 1);
    assert!(
        episode_lookup_due(&db, show_id, 1, 20, later)
            .await
            .unwrap()
    );

    // A resolved title short-circuits regardless of the cache columns.
    let ep = TmdbEpisode {
        title: Some("The Death Trilogy Overture".into()),
        air_date: None,
    };
    upsert_episode(&db, show_id, 1, 20, file_id, Some(&ep))
        .await
        .unwrap();
    assert!(
        !episode_lookup_due(&db, show_id, 1, 20, Utc::now())
            .await
            .unwrap()
    );
    assert!(
        !episode_lookup_due(&db, show_id, 1, 20, later)
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn record_episode_lookup_failure_bumps_attempts_and_stamps_time() {
    let db = Db::connect_memory().await.unwrap();
    let show_id = upsert_show(&db, "One Piece", "t", None).await.unwrap();
    let file_id = seed_media_file(&db, "/lib/One Piece - S01E500.mkv").await;
    upsert_episode(&db, show_id, 1, 500, file_id, None)
        .await
        .unwrap();

    // Fresh row: attempts default 0, no failure stamp.
    let (attempts, failed_at): (i64, Option<String>) =
        sqlx::query_as("SELECT tmdb_lookup_attempts, tmdb_lookup_failed_at FROM episodes LIMIT 1")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(attempts, 0);
    assert_eq!(failed_at, None);

    record_episode_lookup_failure(&db, show_id, 1, 500)
        .await
        .unwrap();
    record_episode_lookup_failure(&db, show_id, 1, 500)
        .await
        .unwrap();
    let (attempts, failed_at): (i64, Option<String>) =
        sqlx::query_as("SELECT tmdb_lookup_attempts, tmdb_lookup_failed_at FROM episodes LIMIT 1")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(attempts, 2, "each failure bumps the attempt count");
    assert!(failed_at.is_some(), "the failure time is stamped");
}

#[tokio::test]
async fn upsert_show_binds_tvdb_id() {
    // M8: shows.tvdb_id must be written when the TMDB external_ids response
    // carries one, instead of being discarded.
    let db = Db::connect_memory().await.unwrap();
    let m = TmdbMatch {
        tmdb_id: 1396,
        title: "Breaking Bad".into(),
        year: Some(2008),
        imdb_id: Some("tt0903747".into()),
        tvdb_id: Some(81189),
        overview: Some("A chemistry teacher...".into()),
        poster_path: Some("/bb.jpg".into()),
        content_rating: Some("TV-MA".into()),
    };
    upsert_show(&db, "Breaking Bad", "t", Some(&m))
        .await
        .unwrap();

    let (tvdb_id, content_rating): (Option<i64>, Option<String>) =
        sqlx::query_as("SELECT tvdb_id, content_rating FROM shows LIMIT 1")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(tvdb_id, Some(81189));
    assert_eq!(content_rating.as_deref(), Some("TV-MA"));
}

#[tokio::test]
async fn two_shows_same_tmdb_id_collapse_to_one_row() {
    // Two filename variants that normalize differently ("Adventure Time" vs
    // "Adventure Time With Finn And Jake") but resolve to the SAME TMDB id
    // must collapse onto one shows row, not collide on the UNIQUE tmdb_id
    // (which previously surfaced as a scan error and dropped the show).
    let db = Db::connect_memory().await.unwrap();
    let m = TmdbMatch {
        tmdb_id: 15260,
        title: "Adventure Time".into(),
        year: Some(2010),
        imdb_id: Some("tt1305826".into()),
        tvdb_id: Some(152831),
        overview: Some("Finn and Jake...".into()),
        poster_path: Some("/at.jpg".into()),
        content_rating: None,
    };

    let id1 = upsert_show(&db, "Adventure Time", "t", Some(&m))
        .await
        .unwrap();
    // Different norm_title, same TMDB id — must reuse the first row.
    let id2 = upsert_show(&db, "Adventure Time With Finn And Jake", "t", Some(&m))
        .await
        .unwrap();

    assert_eq!(id1, id2, "same tmdb_id must collapse to one show id");
    assert_eq!(count(&db, "shows").await, 1);
}

// 2026-10-16 review item 26: a second same-name series matched to another
// TMDB id merged into the first and overwrote its tmdb_id.
#[tokio::test]
async fn same_name_series_with_different_tmdb_ids_stay_apart() {
    let db = Db::connect_memory().await.unwrap();
    let classic = TmdbMatch {
        tmdb_id: 121,
        title: "Doctor Who".into(),
        year: Some(1963),
        imdb_id: None,
        tvdb_id: None,
        overview: None,
        poster_path: None,
        content_rating: None,
    };
    let revival = TmdbMatch {
        tmdb_id: 57243,
        year: Some(2005),
        ..classic.clone()
    };
    let id1 = upsert_show(&db, "Doctor Who 1963", "t", Some(&classic))
        .await
        .unwrap();
    let id2 = upsert_show(&db, "Doctor Who 2005", "t", Some(&revival))
        .await
        .unwrap();
    assert_ne!(id1, id2);
    let tmdb: i64 = sqlx::query_scalar("SELECT tmdb_id FROM shows WHERE id = ?")
        .bind(id1)
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(tmdb, 121);
    assert_eq!(
        upsert_show(&db, "Doctor Who 2005", "t", Some(&revival))
            .await
            .unwrap(),
        id2
    );
}

#[tokio::test]
async fn episodes_for_aliased_show_share_one_row_no_errors() {
    // End-to-end of the alias collapse via index_file with a fake match is
    // not possible without network, so exercise the upsert path directly:
    // two episodes whose show resolves to the same tmdb_id land under one
    // show with no UNIQUE collision.
    let db = Db::connect_memory().await.unwrap();
    let m = TmdbMatch {
        tmdb_id: 15260,
        title: "Adventure Time".into(),
        year: Some(2010),
        imdb_id: None,
        tvdb_id: None,
        overview: None,
        poster_path: None,
        content_rating: None,
    };
    let s1 = upsert_show(&db, "Adventure Time", "t", Some(&m))
        .await
        .unwrap();
    let s2 = upsert_show(&db, "Adventure Time With Finn And Jake", "t", Some(&m))
        .await
        .unwrap();
    assert_eq!(s1, s2);
    let f1 = seed_media_file(&db, "/lib/at_s01e01.mkv").await;
    let f2 = seed_media_file(&db, "/lib/at_s01e02.mkv").await;
    upsert_episode(&db, s1, 1, 1, f1, None).await.unwrap();
    upsert_episode(&db, s2, 1, 2, f2, None).await.unwrap();
    assert_eq!(count(&db, "shows").await, 1);
    assert_eq!(count(&db, "episodes").await, 2);
}

#[tokio::test]
async fn upsert_episode_keeps_higher_resolution_file() {
    // Dual-version: a 1080p and a 2160p rip back the same episode. The
    // higher-resolution file must win deterministically regardless of which
    // arrives second, instead of plain last-wins.
    let db = Db::connect_memory().await.unwrap();
    let show_id = upsert_show(&db, "Dune", "t", None).await.unwrap();
    let hd = seed_media_file_h(&db, "/lib/Dune S01E01 1080p.mkv", 1080).await;
    let uhd = seed_media_file_h(&db, "/lib/Dune S01E01 2160p.mkv", 2160).await;

    // 1080p first, then 2160p arrives → 2160p wins.
    upsert_episode(&db, show_id, 1, 1, hd, None).await.unwrap();
    upsert_episode(&db, show_id, 1, 1, uhd, None).await.unwrap();
    let fid: i64 = sqlx::query_scalar("SELECT file_id FROM episodes LIMIT 1")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(fid, uhd, "higher-res file should back the episode");

    // 1080p arrives again afterward → must NOT downgrade.
    upsert_episode(&db, show_id, 1, 1, hd, None).await.unwrap();
    let fid: i64 = sqlx::query_scalar("SELECT file_id FROM episodes LIMIT 1")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(fid, uhd, "a lower-res rescan must not downgrade the file");
    assert_eq!(count(&db, "episodes").await, 1);
}

#[tokio::test]
async fn backfill_metadata_no_key_is_noop_without_error() {
    // The backfill path for an unchanged file with no TMDB key must be a
    // safe no-op: it never errors and reports nothing backfilled.
    let db = Db::connect_memory().await.unwrap();
    // Seed an unenriched movie (mirrors a pre-enrichment indexed row).
    let file_id = seed_media_file(&db, "/lib/Heat (1995).mkv").await;
    upsert_movie(&db, "Heat", Some(1995), file_id, "t", None)
        .await
        .unwrap();
    let parsed = ParsedName::Movie {
        title: "Heat".into(),
        year: Some(1995),
    };
    let did = backfill_metadata(&db, "/lib/Heat (1995).mkv", &parsed, &no_tmdb())
        .await
        .unwrap();
    assert!(!did, "no key → nothing backfilled");
    // Row untouched.
    assert_eq!(count(&db, "movies").await, 1);
}

/// Seed a matched-but-unrated movie (a pre-0010 row) backed by `file_id`,
/// the fixture the rating-backfill negcache tests share.
async fn seed_matched_unrated_movie(db: &Db, path: &str, tmdb_id: i64) -> i64 {
    let file_id = seed_media_file(db, path).await;
    let matched = TmdbMatch {
        tmdb_id,
        title: "Heat".into(),
        year: Some(1995),
        overview: None,
        poster_path: None,
        imdb_id: None,
        tvdb_id: None,
        content_rating: None,
    };
    upsert_movie(db, "Heat", Some(1995), file_id, "t", Some(&matched))
        .await
        .unwrap();
    file_id
}

#[tokio::test]
async fn backfill_rating_keyless_does_not_stamp_negcache() {
    // Finding #1 (tri-state): a keyless deploy window is a TRANSIENT failure,
    // not a definitive "no rating" — it must NOT stamp the 0011 negcache and
    // burn the retry budget (the old code stamped attempts=1; this asserts
    // the inverted, correct behavior of leaving it at 0).
    let db = Db::connect_memory().await.unwrap();
    let file_id = seed_matched_unrated_movie(&db, "/lib/Heat (1995).mkv", 949).await;
    let parsed = ParsedName::Movie {
        title: "Heat".into(),
        year: Some(1995),
    };
    let did = backfill_metadata(&db, "/lib/Heat (1995).mkv", &parsed, &no_tmdb())
        .await
        .unwrap();
    assert!(!did, "keyless rating fetch backfills nothing");
    let (attempts, failed_at): (i64, Option<String>) = sqlx::query_as(
        "SELECT rating_lookup_attempts, rating_lookup_failed_at FROM movies WHERE file_id = ?",
    )
    .bind(file_id)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(
        attempts, 0,
        "keyless (transient) must NOT stamp the negcache"
    );
    assert!(failed_at.is_none());
}

#[tokio::test]
async fn backfill_rating_transient_outage_does_not_stamp() {
    // A 5xx gateway blip (the NAS cloudflared netns outage class) is
    // transient: the rating column stays NULL but the retry budget is
    // untouched so the next scan retries.
    let db = Db::connect_memory().await.unwrap();
    let file_id = seed_matched_unrated_movie(&db, "/lib/Heat (1995).mkv", 949).await;
    let stub = crate::tmdb::stub::StubServer::start(|_| (502, "{}".to_string()));
    let tmdb = TmdbClient::with_base(Some("k".into()), stub.base.clone());
    let parsed = ParsedName::Movie {
        title: "Heat".into(),
        year: Some(1995),
    };
    let did = backfill_metadata(&db, "/lib/Heat (1995).mkv", &parsed, &tmdb)
        .await
        .unwrap();
    assert!(!did);
    let attempts: i64 =
        sqlx::query_scalar("SELECT rating_lookup_attempts FROM movies WHERE file_id = ?")
            .bind(file_id)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(attempts, 0, "transient 5xx must NOT burn the retry budget");
    assert!(stub.hit_count_containing("/release_dates") >= 1);
}

#[tokio::test]
async fn backfill_rating_definitive_miss_stamps_and_cools_down() {
    // A 200 with no US certification is a DEFINITIVE miss: stamp the negcache
    // so the title re-probes on the cooldown schedule, and the very next scan
    // inside the cooldown must not re-attempt (attempts stays at 1).
    let db = Db::connect_memory().await.unwrap();
    let file_id = seed_matched_unrated_movie(&db, "/lib/Heat (1995).mkv", 949).await;
    // Empty results = the movie carries no US certification.
    let stub = crate::tmdb::stub::StubServer::start(|_| (200, r#"{"results":[]}"#.to_string()));
    let tmdb = TmdbClient::with_base(Some("k".into()), stub.base.clone());
    let parsed = ParsedName::Movie {
        title: "Heat".into(),
        year: Some(1995),
    };
    let did = backfill_metadata(&db, "/lib/Heat (1995).mkv", &parsed, &tmdb)
        .await
        .unwrap();
    assert!(!did, "definitive miss backfills no rating");
    let (attempts, failed_at): (i64, Option<String>) = sqlx::query_as(
        "SELECT rating_lookup_attempts, rating_lookup_failed_at FROM movies WHERE file_id = ?",
    )
    .bind(file_id)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(attempts, 1, "definitive miss stamps the negcache");
    assert!(failed_at.is_some());

    // Second pass inside the cooldown: skipped, attempts unchanged, and NO
    // further TMDB request is issued.
    let hits_before = stub.total_hits();
    let did2 = backfill_metadata(&db, "/lib/Heat (1995).mkv", &parsed, &tmdb)
        .await
        .unwrap();
    assert!(!did2);
    let attempts2: i64 =
        sqlx::query_scalar("SELECT rating_lookup_attempts FROM movies WHERE file_id = ?")
            .bind(file_id)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(attempts2, 1, "cooldown must suppress the re-probe");
    assert_eq!(
        stub.total_hits(),
        hits_before,
        "cooldown must issue zero further TMDB requests"
    );
}

// ── The path parser's second reading (films, episode numbers) ─────────

/// A TMDB stub whose `/search/movie` knows one film, "Tallow Street"
/// (2011, id 5150); every other search completes with no results.
fn tallow_stub() -> crate::tmdb::stub::StubServer {
    crate::tmdb::stub::StubServer::start(|raw| {
        let known = raw.starts_with("/3/search/movie")
            && (raw.contains("query=Tallow+Street&")
                || raw.contains("query=Tallow%20Street&")
                || raw.ends_with("query=Tallow+Street")
                || raw.ends_with("query=Tallow%20Street"));
        if known {
            let doc =
                r#"{"results":[{"id":5150,"title":"Tallow Street","release_date":"2011-04-01"}]}"#;
            (200, doc.to_string())
        } else if raw.starts_with("/3/search/") {
            (200, r#"{"results":[]}"#.to_string())
        } else {
            (404, "{}".to_string())
        }
    })
}

const TALLOW: &str = "/lib/Tallow Street (2011)/Tallow.Street.TRUEFRENCH.DVDRip.XviD-GRP.avi";

fn tallow_parsed() -> ParsedName {
    let path = Path::new(TALLOW);
    let name = path.file_name().unwrap().to_str().unwrap();
    let parsed = filename::classify(filename::RootKind::Movies, path, name);
    // What the scan has always read here, and still does.
    assert_eq!(
        parsed,
        ParsedName::Movie {
            title: "Tallow Street TRUEFRENCH".into(),
            year: None
        }
    );
    parsed
}

#[tokio::test]
async fn an_unmatched_film_matches_under_the_reparsed_title() {
    let db = Db::connect_memory().await.unwrap();
    let file_id = seed_media_file(&db, TALLOW).await;
    upsert_movie(&db, "Tallow Street TRUEFRENCH", None, file_id, "t", None)
        .await
        .unwrap();
    let stub = tallow_stub();
    let tmdb = TmdbClient::with_base(Some("k".into()), stub.base.clone())
        .with_second_reading(SecondReading::On);
    let did = backfill_metadata(&db, TALLOW, &tallow_parsed(), &tmdb)
        .await
        .unwrap();
    assert!(did);
    let row: (String, Option<i64>, Option<i64>) =
        sqlx::query_as("SELECT title, year, tmdb_id FROM movies WHERE file_id = ?")
            .bind(file_id)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(row, ("Tallow Street".into(), Some(2011), Some(5150)));
    // The old title's search, then the reparsed one's.
    assert_eq!(stub.hit_count_containing("/search/movie"), 2);
}

#[tokio::test]
async fn a_film_neither_title_matches_is_stamped_once_and_cools_down() {
    let db = Db::connect_memory().await.unwrap();
    let path = "/lib/Marrow Lane (2011)/Marrow.Lane.TRUEFRENCH.DVDRip.XviD-GRP.avi";
    let file_id = seed_media_file(&db, path).await;
    upsert_movie(&db, "Marrow Lane TRUEFRENCH", None, file_id, "t", None)
        .await
        .unwrap();
    let stub = tallow_stub();
    let tmdb = TmdbClient::with_base(Some("k".into()), stub.base.clone())
        .with_second_reading(SecondReading::On);
    let parsed = ParsedName::Movie {
        title: "Marrow Lane TRUEFRENCH".into(),
        year: None,
    };
    assert!(!backfill_metadata(&db, path, &parsed, &tmdb).await.unwrap());
    let searched = stub.hit_count_containing("/search/movie");
    assert!(searched >= 2, "both titles were searched");
    // Within the cooldown neither title is searched again.
    assert!(!backfill_metadata(&db, path, &parsed, &tmdb).await.unwrap());
    assert_eq!(stub.hit_count_containing("/search/movie"), searched);
    let row: (String, Option<i64>, i64) = sqlx::query_as(
        "SELECT title, tmdb_id, match_lookup_attempts FROM movies WHERE file_id = ?",
    )
    .bind(file_id)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(row, ("Marrow Lane TRUEFRENCH".into(), None, 1));
}

#[tokio::test]
async fn a_bound_film_is_never_searched_under_any_title() {
    let db = Db::connect_memory().await.unwrap();
    // Locked on another film than the one its name reparses to.
    let file_id = seed_matched_unrated_movie(&db, TALLOW, 949).await;
    sqlx::query("UPDATE movies SET match_locked = 1, content_rating = 'R' WHERE file_id = ?")
        .bind(file_id)
        .execute(&db.pool)
        .await
        .unwrap();
    let stub = tallow_stub();
    let tmdb = TmdbClient::with_base(Some("k".into()), stub.base.clone())
        .with_second_reading(SecondReading::On);
    assert!(
        !backfill_metadata(&db, TALLOW, &tallow_parsed(), &tmdb)
            .await
            .unwrap()
    );
    // A second rip beside it is the bound film's too.
    let copy = "/lib/Tallow Street (2011)/Tallow.Street.TRUEFRENCH.BDRip.x264-GRP.mkv";
    seed_media_file(&db, copy).await;
    let parsed = ParsedName::Movie {
        title: "Tallow Street TRUEFRENCH".into(),
        year: None,
    };
    assert!(!backfill_metadata(&db, copy, &parsed, &tmdb).await.unwrap());
    assert_eq!(stub.total_hits(), 0);
    let rows: Vec<(String, Option<i64>)> =
        sqlx::query_as("SELECT title, tmdb_id FROM movies ORDER BY id")
            .fetch_all(&db.pool)
            .await
            .unwrap();
    assert_eq!(rows, vec![("Heat".to_string(), Some(949))]);
}

#[tokio::test]
async fn an_overridden_film_is_bound_not_searched() {
    let db = Db::connect_memory().await.unwrap();
    let file_id = seed_matched_unrated_movie(&db, TALLOW, 949).await;
    sqlx::query("UPDATE movies SET content_rating = 'R' WHERE file_id = ?")
        .bind(file_id)
        .execute(&db.pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO match_overrides (path, kind, tmdb_id, set_at) VALUES (?, 'movie', 949, 't')",
    )
    .bind(TALLOW)
    .execute(&db.pool)
    .await
    .unwrap();
    let stub = tallow_stub();
    let tmdb = TmdbClient::with_base(Some("k".into()), stub.base.clone())
        .with_second_reading(SecondReading::On);
    backfill_metadata(&db, TALLOW, &tallow_parsed(), &tmdb)
        .await
        .unwrap();
    assert_eq!(stub.hit_count_containing("/search/"), 0);
    let row: (String, Option<i64>, bool) =
        sqlx::query_as("SELECT title, tmdb_id, match_locked = 1 FROM movies WHERE file_id = ?")
            .bind(file_id)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(row, ("Heat".into(), Some(949), true));
}

/// An unnumbered file's S0E0 row on a new unmatched show: `(show id,
/// file id)`. Only the path parser reads this name's number.
const UNNUMBERED: &str = "/tv/Glass Harbor/Season 2/Glass Harbor 07.mkv";

async fn seed_unnumbered(db: &Db) -> (i64, i64) {
    let show = upsert_show(db, "Glass Harbor", "t", None).await.unwrap();
    let file_id = seed_media_file(db, UNNUMBERED).await;
    upsert_episode(db, show, 0, 0, file_id, None).await.unwrap();
    (show, file_id)
}

async fn slots(db: &Db) -> Vec<(i64, i64, i64)> {
    sqlx::query_as("SELECT show_id, season, episode FROM episodes ORDER BY id")
        .fetch_all(&db.pool)
        .await
        .unwrap()
}

fn glass_harbor(season: i64, episode: i64) -> ParsedName {
    ParsedName::Episode {
        show: "Glass Harbor".into(),
        season,
        episode,
    }
}

async fn filed(db: &Db, path: &str) -> ParsedName {
    let path = Path::new(path);
    let name = path.file_name().unwrap().to_str().unwrap();
    filed_reading(db, SecondReading::On, filename::RootKind::Shows, path, name)
        .await
        .unwrap()
}

#[tokio::test]
async fn an_unnumbered_file_is_filed_by_the_second_reading() {
    let db = Db::connect_memory().await.unwrap();
    // Not indexed yet, then held at S0E0: read S02E07 both times.
    assert_eq!(filed(&db, UNNUMBERED).await, glass_harbor(2, 7));
    let (show, _) = seed_unnumbered(&db).await;
    assert_eq!(filed(&db, UNNUMBERED).await, glass_harbor(2, 7));
    // The S0E0 row moves to the slot; nothing is added.
    let mut report = StrayReport::default();
    reslot_unnumbered_episodes(&db, &mut report, SecondReading::On)
        .await
        .unwrap();
    assert_eq!(report.reslotted, 1);
    assert_eq!(slots(&db).await, vec![(show, 2, 7)]);
    // A name the older readings number is read by them alone.
    let numbered = "/tv/Glass Harbor/Season 2/Glass.Harbor.S02E08.mkv";
    assert_eq!(filed(&db, numbered).await, glass_harbor(2, 8));
}

#[tokio::test]
async fn a_slot_a_file_already_holds_is_never_replaced() {
    let db = Db::connect_memory().await.unwrap();
    let (show, file_id) = seed_unnumbered(&db).await;
    // A later pass placed the file elsewhere than the name reads.
    sqlx::query("UPDATE episodes SET season = 2, episode = 9 WHERE file_id = ?")
        .bind(file_id)
        .execute(&db.pool)
        .await
        .unwrap();
    assert_eq!(filed(&db, UNNUMBERED).await, glass_harbor(0, 0));
    let mut report = StrayReport::default();
    reslot_unnumbered_episodes(&db, &mut report, SecondReading::On)
        .await
        .unwrap();
    assert_eq!(report.reslotted, 0);
    assert_eq!(slots(&db).await, vec![(show, 2, 9)]);
}

#[tokio::test]
async fn a_bound_shows_files_keep_their_old_reading() {
    // The show an admin bound (Fix Match).
    let db = Db::connect_memory().await.unwrap();
    let (show, _) = seed_unnumbered(&db).await;
    sqlx::query("UPDATE shows SET tmdb_id = 4242, match_locked = 1 WHERE id = ?")
        .bind(show)
        .execute(&db.pool)
        .await
        .unwrap();
    assert_eq!(filed(&db, UNNUMBERED).await, glass_harbor(0, 0));
    // A new file in its folder, which no row holds yet.
    let new = "/tv/Glass Harbor/Season 2/Glass Harbor 08.mkv";
    assert_eq!(filed(&db, new).await, glass_harbor(0, 0));
    let mut report = StrayReport::default();
    reslot_unnumbered_episodes(&db, &mut report, SecondReading::On)
        .await
        .unwrap();
    assert_eq!(report.reslotted, 0);
    assert_eq!(slots(&db).await, vec![(show, 0, 0)]);
    let title: String = sqlx::query_scalar("SELECT title FROM shows WHERE id = ?")
        .bind(show)
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(title, "Glass Harbor");

    // A file an admin bound by its path.
    let db = Db::connect_memory().await.unwrap();
    let (show, _) = seed_unnumbered(&db).await;
    sqlx::query(
        "INSERT INTO match_overrides (path, kind, tmdb_id, set_at) VALUES (?, 'show', 4242, 't')",
    )
    .bind(UNNUMBERED)
    .execute(&db.pool)
    .await
    .unwrap();
    assert_eq!(filed(&db, UNNUMBERED).await, glass_harbor(0, 0));
    let mut report = StrayReport::default();
    reslot_unnumbered_episodes(&db, &mut report, SecondReading::On)
        .await
        .unwrap();
    assert_eq!(slots(&db).await, vec![(show, 0, 0)]);
}

// ── MEDIA_SECOND_READING: off, dry-run, on ────────────────────────────

/// [`tallow_stub`], plus `/movie/5150` (the film a dry run lists) and a
/// `/search/tv` that knows one series, "Glass Harbor" (4242).
fn modes_stub() -> crate::tmdb::stub::StubServer {
    crate::tmdb::stub::StubServer::start(|raw| {
        let (path, query) = raw.split_once('?').unwrap_or((raw, ""));
        let q = query
            .split('&')
            .find_map(|kv| kv.strip_prefix("query="))
            .unwrap_or("")
            .replace('+', " ")
            .replace("%20", " ");
        let film = r#"{"id":5150,"title":"Tallow Street","release_date":"2011-04-01"}"#;
        match (path, q.as_str()) {
            ("/3/search/movie", "Tallow Street") => (200, format!(r#"{{"results":[{film}]}}"#)),
            ("/3/search/tv", "Glass Harbor") => (
                200,
                r#"{"results":[{"id":4242,"name":"Glass Harbor","first_air_date":"2019-03-01"}]}"#
                    .to_string(),
            ),
            ("/3/search/movie" | "/3/search/tv", _) => (200, r#"{"results":[]}"#.to_string()),
            ("/3/movie/5150", _) => (200, film.to_string()),
            _ => (404, "{}".to_string()),
        }
    })
}

fn client(stub: &crate::tmdb::stub::StubServer, mode: SecondReading) -> TmdbClient {
    TmdbClient::with_base(Some("k".into()), stub.base.clone()).with_second_reading(mode)
}

/// `(path, kind, proposed season, episode, TMDB id, first_seen, last_seen)`.
type Listed = (
    String,
    String,
    Option<i64>,
    Option<i64>,
    Option<i64>,
    String,
    String,
);

async fn listed(db: &Db) -> Vec<Listed> {
    sqlx::query_as(
        "SELECT path, kind, proposed_season, proposed_episode, proposed_tmdb_id, \
             first_seen, last_seen FROM second_reading_proposals ORDER BY path",
    )
    .fetch_all(&db.pool)
    .await
    .unwrap()
}

async fn filed_under(db: &Db, mode: SecondReading, path: &str) -> ParsedName {
    let path = Path::new(path);
    let name = path.file_name().unwrap().to_str().unwrap();
    filed_reading(db, mode, filename::RootKind::Shows, path, name)
        .await
        .unwrap()
}

async fn seed_unmatched_tallow(db: &Db) -> i64 {
    let file_id = seed_media_file(db, TALLOW).await;
    upsert_movie(db, "Tallow Street TRUEFRENCH", None, file_id, "t", None)
        .await
        .unwrap();
    file_id
}

async fn film_row(db: &Db, file_id: i64) -> (String, Option<i64>, i64) {
    sqlx::query_as("SELECT title, tmdb_id, match_lookup_attempts FROM movies WHERE file_id = ?")
        .bind(file_id)
        .fetch_one(&db.pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn off_files_and_searches_as_before_the_second_reading() {
    let db = Db::connect_memory().await.unwrap();
    let stub = modes_stub();
    let tmdb = client(&stub, SecondReading::Off);
    // The episode stays where the older readings put it.
    let (show, _) = seed_unnumbered(&db).await;
    assert_eq!(
        filed_under(&db, SecondReading::Off, UNNUMBERED).await,
        glass_harbor(0, 0)
    );
    let mut report = StrayReport::default();
    reslot_unnumbered_episodes(&db, &mut report, SecondReading::Off)
        .await
        .unwrap();
    assert_eq!(report.reslotted, 0);
    assert_eq!(fold_stray_folder_episodes(&db).await.unwrap().reslotted, 0);
    assert_eq!(slots(&db).await, vec![(show, 0, 0)]);
    // The film is searched once, under the scanner's own title.
    let file_id = seed_unmatched_tallow(&db).await;
    assert!(
        !backfill_metadata(&db, TALLOW, &tallow_parsed(), &tmdb)
            .await
            .unwrap()
    );
    assert_eq!(stub.total_hits(), 1);
    assert_eq!(
        film_row(&db, file_id).await,
        ("Tallow Street TRUEFRENCH".into(), None, 1)
    );
    second_reading::settle(&db, &tmdb).await.unwrap();
    assert_eq!(stub.total_hits(), 1);
    assert_eq!(listed(&db).await, vec![]);
}

#[tokio::test]
async fn a_dry_run_lists_an_episode_slot_and_fills_none() {
    let db = Db::connect_memory().await.unwrap();
    let (show, _) = seed_unnumbered(&db).await;
    let stub = modes_stub();
    let tmdb = client(&stub, SecondReading::DryRun);
    assert_eq!(
        filed_under(&db, SecondReading::DryRun, UNNUMBERED).await,
        glass_harbor(0, 0)
    );
    let first = listed(&db).await;
    assert_eq!(first.len(), 1);
    assert_eq!(
        (
            first[0].0.as_str(),
            first[0].1.as_str(),
            first[0].2,
            first[0].3
        ),
        (UNNUMBERED, "episode", Some(2), Some(7))
    );
    let standing: (Option<String>, Option<i64>, Option<i64>) = sqlx::query_as(
        "SELECT standing_title, standing_season, standing_episode FROM second_reading_proposals",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(standing, (Some("Glass Harbor".into()), Some(0), Some(0)));
    // The rest of a scan: nothing moves, the row stays.
    let mut report = StrayReport::default();
    reslot_unnumbered_episodes(&db, &mut report, SecondReading::DryRun)
        .await
        .unwrap();
    let left = second_reading::settle(&db, &tmdb).await.unwrap();
    assert_eq!((left.episode, left.film, left.show), (1, 0, 0));
    assert_eq!(slots(&db).await, vec![(show, 0, 0)]);
    // A second scan refreshes the one row.
    assert_eq!(
        filed_under(&db, SecondReading::DryRun, UNNUMBERED).await,
        glass_harbor(0, 0)
    );
    second_reading::settle(&db, &tmdb).await.unwrap();
    let second = listed(&db).await;
    assert_eq!(second.len(), 1);
    assert_eq!(second[0].5, first[0].5, "first_seen is kept");
    assert!(second[0].6 >= first[0].6);
    assert_eq!(stub.total_hits(), 0, "episode proposals ask TMDB nothing");
    // The file leaves the library: so does its row.
    sqlx::query("DELETE FROM media_files WHERE path = ?")
        .bind(UNNUMBERED)
        .execute(&db.pool)
        .await
        .unwrap();
    second_reading::settle(&db, &tmdb).await.unwrap();
    assert_eq!(listed(&db).await, vec![]);
}

#[tokio::test]
async fn a_dry_run_lists_a_film_match_and_stores_none() {
    let db = Db::connect_memory().await.unwrap();
    let file_id = seed_unmatched_tallow(&db).await;
    let stub = modes_stub();
    let tmdb = client(&stub, SecondReading::DryRun);
    assert!(
        !backfill_metadata(&db, TALLOW, &tallow_parsed(), &tmdb)
            .await
            .unwrap()
    );
    // Unmatched as before, and stamped like any miss.
    assert_eq!(
        film_row(&db, file_id).await,
        ("Tallow Street TRUEFRENCH".into(), None, 1)
    );
    let searches = stub.hit_count_containing("/search/movie");
    assert_eq!(searches, 2, "the dry run's whole cost: one more search");
    let first = listed(&db).await;
    assert_eq!(first.len(), 1);
    assert_eq!(
        (first[0].0.as_str(), first[0].1.as_str(), first[0].4),
        (TALLOW, "film", Some(5150))
    );
    let row: (Option<String>, Option<String>, Option<i64>, Option<String>) = sqlx::query_as(
        "SELECT standing_title, proposed_title, proposed_year, proposed_tmdb_title \
             FROM second_reading_proposals",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(
        row,
        (
            Some("Tallow Street TRUEFRENCH".into()),
            Some("Tallow Street".into()),
            Some(2011),
            Some("Tallow Street".into())
        )
    );
    // The next scan is inside the cooldown: no search, no details read,
    // and the row is still the one row.
    let before = stub.total_hits();
    assert!(
        !backfill_metadata(&db, TALLOW, &tallow_parsed(), &tmdb)
            .await
            .unwrap()
    );
    let left = second_reading::settle(&db, &tmdb).await.unwrap();
    assert_eq!((left.episode, left.film, left.show), (0, 1, 0));
    assert_eq!(stub.total_hits(), before);
    assert_eq!(listed(&db).await, first);
    assert_eq!(film_row(&db, file_id).await.1, None);
}

#[tokio::test]
async fn on_applies_what_a_dry_run_listed_and_leaves_no_row() {
    let db = Db::connect_memory().await.unwrap();
    let (show, _) = seed_unnumbered(&db).await;
    let file_id = seed_unmatched_tallow(&db).await;
    let stub = modes_stub();
    let dry = client(&stub, SecondReading::DryRun);
    filed_under(&db, SecondReading::DryRun, UNNUMBERED).await;
    backfill_metadata(&db, TALLOW, &tallow_parsed(), &dry)
        .await
        .unwrap();
    second_reading::settle(&db, &dry).await.unwrap();
    assert_eq!(listed(&db).await.len(), 2);

    // The mode is set to `on`: the next scan.
    let on = client(&stub, SecondReading::On);
    assert_eq!(
        filed_under(&db, SecondReading::On, UNNUMBERED).await,
        glass_harbor(2, 7)
    );
    let mut report = StrayReport::default();
    reslot_unnumbered_episodes(&db, &mut report, SecondReading::On)
        .await
        .unwrap();
    assert_eq!(slots(&db).await, vec![(show, 2, 7)]);
    // The film's search is cooling down after the dry run's miss; the
    // listed match is applied by its id, with no search.
    let searches = stub.hit_count_containing("/search/");
    backfill_metadata(&db, TALLOW, &tallow_parsed(), &on)
        .await
        .unwrap();
    let left = second_reading::settle(&db, &on).await.unwrap();
    assert_eq!(stub.hit_count_containing("/search/"), searches);
    assert_eq!(
        film_row(&db, file_id).await,
        ("Tallow Street".into(), Some(5150), 1)
    );
    assert_eq!((left.episode, left.film, left.show), (0, 0, 0));
    assert_eq!(listed(&db).await, vec![]);
}

#[tokio::test]
async fn on_from_the_start_lists_nothing() {
    let db = Db::connect_memory().await.unwrap();
    seed_unnumbered(&db).await;
    let file_id = seed_unmatched_tallow(&db).await;
    let stub = modes_stub();
    let on = client(&stub, SecondReading::On);
    assert_eq!(
        filed_under(&db, SecondReading::On, UNNUMBERED).await,
        glass_harbor(2, 7)
    );
    assert!(
        backfill_metadata(&db, TALLOW, &tallow_parsed(), &on)
            .await
            .unwrap()
    );
    assert_eq!(film_row(&db, file_id).await.1, Some(5150));
    assert_eq!(listed(&db).await, vec![]);
}

#[tokio::test]
async fn a_dry_run_lists_a_show_once_under_its_folder() {
    let db = Db::connect_memory().await.unwrap();
    let folder = "/nowhere/tv/GH";
    let show = upsert_show(&db, "GH", "t", None).await.unwrap();
    let mut files = Vec::new();
    for e in [2, 3] {
        let path = format!("{folder}/Season 1/Glass.Harbor.S01E0{e}.1080p.WEB.x264-GRP.mkv");
        let file_id = seed_media_file(&db, &path).await;
        upsert_episode(&db, show, 1, e, file_id, None)
            .await
            .unwrap();
        files.push((path, e));
    }
    let parsed = |e: i64| ParsedName::Episode {
        show: "GH".into(),
        season: 1,
        episode: e,
    };
    let stub = modes_stub();
    let dry = client(&stub, SecondReading::DryRun);
    for (path, e) in &files {
        backfill_metadata(&db, path, &parsed(*e), &dry)
            .await
            .unwrap();
    }
    let left = second_reading::settle(&db, &dry).await.unwrap();
    assert_eq!((left.episode, left.film, left.show), (0, 0, 1));
    let rows = listed(&db).await;
    assert_eq!(
        (rows[0].0.as_str(), rows[0].1.as_str(), rows[0].4),
        (folder, "show", Some(4242))
    );
    let matched: Option<i64> = sqlx::query_scalar("SELECT tmdb_id FROM shows WHERE id = ?")
        .bind(show)
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(matched, None, "the show stays unmatched");
    assert_eq!(stub.hit_count_containing("/search/tv"), 2);

    // `on`: the show takes the match and its row goes.
    let on = client(&stub, SecondReading::On);
    backfill_metadata(&db, &files[0].0, &parsed(2), &on)
        .await
        .unwrap();
    second_reading::settle(&db, &on).await.unwrap();
    let matched: Vec<Option<i64>> = sqlx::query_scalar("SELECT tmdb_id FROM shows")
        .fetch_all(&db.pool)
        .await
        .unwrap();
    assert_eq!(matched, vec![Some(4242)]);
    assert_eq!(listed(&db).await, vec![]);
}

#[tokio::test]
async fn bound_titles_are_never_listed() {
    // A show an admin bound, and a new file in its folder.
    let db = Db::connect_memory().await.unwrap();
    let (show, _) = seed_unnumbered(&db).await;
    let stub = modes_stub();
    let dry = client(&stub, SecondReading::DryRun);
    filed_under(&db, SecondReading::DryRun, UNNUMBERED).await;
    assert_eq!(listed(&db).await.len(), 1);
    // Bound after it was listed: the row goes at the next scan's end.
    sqlx::query("UPDATE shows SET tmdb_id = 4242, match_locked = 1 WHERE id = ?")
        .bind(show)
        .execute(&db.pool)
        .await
        .unwrap();
    second_reading::settle(&db, &dry).await.unwrap();
    assert_eq!(listed(&db).await, vec![]);
    for path in [UNNUMBERED, "/tv/Glass Harbor/Season 2/Glass Harbor 08.mkv"] {
        assert_eq!(
            filed_under(&db, SecondReading::DryRun, path).await,
            glass_harbor(0, 0)
        );
    }
    assert_eq!(listed(&db).await, vec![]);

    // An episode file and a film bound by their paths.
    let db = Db::connect_memory().await.unwrap();
    seed_unnumbered(&db).await;
    let file_id = seed_unmatched_tallow(&db).await;
    for (path, kind) in [(UNNUMBERED, "show"), (TALLOW, "movie")] {
        sqlx::query(
            "INSERT INTO match_overrides (path, kind, tmdb_id, set_at) VALUES (?, ?, 949, 't')",
        )
        .bind(path)
        .bind(kind)
        .execute(&db.pool)
        .await
        .unwrap();
    }
    filed_under(&db, SecondReading::DryRun, UNNUMBERED).await;
    let got =
        second_reading::match_film(&db, &dry, TALLOW, ("Tallow Street TRUEFRENCH", None), None)
            .await
            .unwrap();
    assert_eq!(got, TmdbFetch::DefinitiveMiss);
    assert_eq!(listed(&db).await, vec![]);

    // A film whose row an admin locked: not searched by the scan at all.
    sqlx::query("DELETE FROM match_overrides")
        .execute(&db.pool)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE movies SET tmdb_id = 949, match_locked = 1, content_rating = 'R' \
             WHERE file_id = ?",
    )
    .bind(file_id)
    .execute(&db.pool)
    .await
    .unwrap();
    let before = stub.total_hits();
    backfill_metadata(&db, TALLOW, &tallow_parsed(), &dry)
        .await
        .unwrap();
    second_reading::settle(&db, &dry).await.unwrap();
    assert_eq!(stub.total_hits(), before);
    assert_eq!(listed(&db).await, vec![]);
}

// ── Runtime evidence on a title that already has a match ──────────────

/// A TMDB stub for same-name titles told apart by length: films from
/// `tests/fixtures/tmdb-film-runtime.json` (two "Aladdin": 812 at 90
/// minutes, 420817 at 128), and two series named "Glass Harbor" (4242
/// at 22 minutes an episode, 4343 at 58).
fn runtime_stub() -> crate::tmdb::stub::StubServer {
    let fx: serde_json::Value =
        serde_json::from_str(include_str!("../../tests/fixtures/tmdb-film-runtime.json"))
            .expect("film runtime fixture parses");
    let series = |id: i64, year: i64, minutes: i64| {
        serde_json::json!({
            "id": id, "name": "Glass Harbor", "first_air_date": format!("{year}-03-01"),
            "episode_run_time": [minutes],
            "seasons": [{ "season_number": 1, "episode_count": 10 }],
        })
    };
    crate::tmdb::stub::StubServer::start(move |raw| {
        let (path, query) = raw.split_once('?').unwrap_or((raw, ""));
        let q = query
            .split('&')
            .find_map(|kv| kv.strip_prefix("query="))
            .unwrap_or("")
            .replace('+', " ")
            .replace("%20", " ");
        let hit = match path {
            "/3/search/movie" => fx["search"].get(&q).cloned(),
            "/3/search/tv" if q == "Glass Harbor" => Some(serde_json::json!({
                "results": [series(4242, 2019, 22), series(4343, 2005, 58)],
            })),
            "/3/tv/4242" => Some(series(4242, 2019, 22)),
            "/3/tv/4343" => Some(series(4343, 2005, 58)),
            _ => path
                .strip_prefix("/3/movie/")
                .and_then(|id| fx["movie"].get(id).cloned()),
        };
        match hit {
            Some(doc) => (200, doc.to_string()),
            None => (404, "{}".to_string()),
        }
    })
}

const ALADDIN: &str = "/lib/Aladdin/Aladdin.mkv";

fn aladdin() -> ParsedName {
    ParsedName::Movie {
        title: "Aladdin".into(),
        year: None,
    }
}

/// A probe of the 2019 film's length (2 h 8 min).
fn long_probe() -> FileProbe {
    FileProbe {
        duration_secs: Some(128 * 60 + 12),
        ..sample_probe()
    }
}

/// The Aladdin file on a row matched to the 1992 film (812).
async fn seed_aladdin_1992(db: &Db) -> i64 {
    let file_id = seed_media_file(db, ALADDIN).await;
    let matched = TmdbMatch {
        tmdb_id: 812,
        title: "Aladdin".into(),
        year: Some(1992),
        overview: None,
        poster_path: None,
        imdb_id: None,
        tvdb_id: None,
        content_rating: None,
    };
    upsert_movie(db, "Aladdin", None, file_id, "t", Some(&matched))
        .await
        .unwrap();
    file_id
}

/// The file changed on disk: the scan indexes it again.
async fn reindex_aladdin(db: &Db, tmdb: &TmdbClient, mtime: &str) {
    index_file(db, ALADDIN, 100, mtime, &long_probe(), &aladdin(), tmdb)
        .await
        .unwrap();
}

async fn film_ids(db: &Db) -> Vec<Option<i64>> {
    sqlx::query_scalar("SELECT tmdb_id FROM movies ORDER BY id")
        .fetch_all(&db.pool)
        .await
        .unwrap()
}

/// `(path, kind, standing id, proposed id, first_seen)` of every row.
async fn moves(db: &Db) -> Vec<(String, String, Option<i64>, Option<i64>, String)> {
    sqlx::query_as(
        "SELECT path, kind, standing_tmdb_id, proposed_tmdb_id, first_seen \
             FROM second_reading_proposals ORDER BY path",
    )
    .fetch_all(&db.pool)
    .await
    .unwrap()
}

fn details_read(stub: &crate::tmdb::stub::StubServer) -> usize {
    stub.hits()
        .iter()
        .filter(|p| {
            let path = p.split('?').next().unwrap_or_default();
            path.strip_prefix("/3/movie/")
                .or(path.strip_prefix("/3/tv/"))
                .is_some_and(|id| !id.contains('/'))
        })
        .count()
}

#[tokio::test]
async fn a_matched_film_keeps_its_match_in_a_dry_run_and_the_runtime_pick_is_listed() {
    let db = Db::connect_memory().await.unwrap();
    seed_aladdin_1992(&db).await;
    let stub = runtime_stub();
    let dry = client(&stub, SecondReading::DryRun);
    reindex_aladdin(&db, &dry, "t2").await;
    assert_eq!(film_ids(&db).await, vec![Some(812)]);
    let first = moves(&db).await;
    assert_eq!(first.len(), 1);
    assert_eq!(
        (
            first[0].0.as_str(),
            first[0].1.as_str(),
            first[0].2,
            first[0].3
        ),
        (ALADDIN, "film", Some(812), Some(420817))
    );
    // No more requests than `on` spends: the two films' details.
    assert_eq!(details_read(&stub), 2);
    assert_eq!(stub.hit_count_containing("/search/movie"), 1);
    // The end of the scan keeps the row; the file changing again, and a
    // scan that does not touch it, leave the one row.
    second_reading::settle(&db, &dry).await.unwrap();
    reindex_aladdin(&db, &dry, "t3").await;
    let left = second_reading::settle(&db, &dry).await.unwrap();
    assert_eq!((left.episode, left.film, left.show), (0, 1, 0));
    let second = moves(&db).await;
    assert_eq!(second.len(), 1);
    assert_eq!(second[0].4, first[0].4, "first_seen is kept");
    assert_eq!(film_ids(&db).await, vec![Some(812)]);

    // `on`: the listed pick is applied at the end of the next scan,
    // though the file is unchanged and nothing searches it again.
    let on = client(&stub, SecondReading::On);
    let searches = stub.hit_count_containing("/search/");
    let left = second_reading::settle(&db, &on).await.unwrap();
    assert_eq!(stub.hit_count_containing("/search/"), searches);
    assert_eq!(film_ids(&db).await, vec![Some(420817)]);
    assert_eq!((left.episode, left.film, left.show), (0, 0, 0));
    assert_eq!(moves(&db).await, vec![]);
}

#[tokio::test]
async fn off_reads_no_runtime_for_a_matched_film_and_on_applies_it() {
    let db = Db::connect_memory().await.unwrap();
    seed_aladdin_1992(&db).await;
    let stub = runtime_stub();
    let off = client(&stub, SecondReading::Off);
    reindex_aladdin(&db, &off, "t2").await;
    second_reading::settle(&db, &off).await.unwrap();
    assert_eq!(film_ids(&db).await, vec![Some(812)]);
    assert_eq!(moves(&db).await, vec![]);
    assert_eq!(details_read(&stub), 0, "as before runtimes were read");
    // `on`, with nothing listed first: the file's length decides.
    let on = client(&stub, SecondReading::On);
    reindex_aladdin(&db, &on, "t3").await;
    second_reading::settle(&db, &on).await.unwrap();
    assert_eq!(film_ids(&db).await, vec![Some(420817)]);
    assert_eq!(moves(&db).await, vec![]);
}

#[tokio::test]
async fn a_new_film_is_picked_by_its_runtime_in_every_mode() {
    for mode in [SecondReading::Off, SecondReading::DryRun, SecondReading::On] {
        let db = Db::connect_memory().await.unwrap();
        let stub = runtime_stub();
        let tmdb = client(&stub, mode);
        reindex_aladdin(&db, &tmdb, "t1").await;
        second_reading::settle(&db, &tmdb).await.unwrap();
        assert_eq!(film_ids(&db).await, vec![Some(420817)], "{mode:?}");
        assert_eq!(moves(&db).await, vec![], "{mode:?}");
    }
}

#[tokio::test]
async fn a_matched_film_moved_to_another_folder_keeps_its_row() {
    for mode in [SecondReading::Off, SecondReading::DryRun] {
        let db = Db::connect_memory().await.unwrap();
        seed_aladdin_1992(&db).await;
        let row: i64 = sqlx::query_scalar("SELECT id FROM movies")
            .fetch_one(&db.pool)
            .await
            .unwrap();
        // The old path is gone; the file is on disk in a new folder.
        let dir = tempfile::tempdir().unwrap();
        let moved = dir.path().join("Aladdin.mkv");
        std::fs::write(&moved, "x").unwrap();
        let moved = moved.to_str().unwrap();
        let stub = runtime_stub();
        let tmdb = client(&stub, mode);
        index_file(&db, moved, 100, "t2", &long_probe(), &aladdin(), &tmdb)
            .await
            .unwrap();
        let films: Vec<(i64, Option<i64>, String)> = sqlx::query_as(
            "SELECT v.id, v.tmdb_id, f.path FROM movies v \
                 JOIN media_files f ON f.id = v.file_id",
        )
        .fetch_all(&db.pool)
        .await
        .unwrap();
        assert_eq!(films, vec![(row, Some(812), moved.to_string())], "{mode:?}");
        let listed: Vec<_> = moves(&db).await.into_iter().map(|m| (m.2, m.3)).collect();
        let want = match mode {
            SecondReading::DryRun => vec![(Some(812), Some(420817))],
            _ => vec![],
        };
        assert_eq!(listed, want, "{mode:?}");
    }
}

#[tokio::test]
async fn a_bound_film_is_not_weighed_or_listed() {
    let db = Db::connect_memory().await.unwrap();
    let file_id = seed_aladdin_1992(&db).await;
    let stub = runtime_stub();
    let dry = client(&stub, SecondReading::DryRun);
    // Listed, then bound by an admin: the row goes at the scan's end.
    reindex_aladdin(&db, &dry, "t2").await;
    assert_eq!(moves(&db).await.len(), 1);
    sqlx::query("UPDATE movies SET match_locked = 1 WHERE file_id = ?")
        .bind(file_id)
        .execute(&db.pool)
        .await
        .unwrap();
    second_reading::settle(&db, &dry).await.unwrap();
    assert_eq!(moves(&db).await, vec![]);
    // And a bound film's changed file is not searched at all.
    let before = stub.total_hits();
    reindex_aladdin(&db, &dry, "t3").await;
    second_reading::settle(&db, &client(&stub, SecondReading::On))
        .await
        .unwrap();
    assert_eq!(stub.total_hits(), before);
    assert_eq!(film_ids(&db).await, vec![Some(812)]);
    assert_eq!(moves(&db).await, vec![]);
}

const HARBOR: &str = "/nowhere/tv/Glass Harbor";

fn harbor_file(episode: i64) -> String {
    format!("{HARBOR}/Season 1/Glass.Harbor.S01E0{episode}.1080p.WEB.x264-GRP.mkv")
}

/// A show matched to the 22-minute series (4242), not yet checked under
/// the current rule, whose three files run 58 minutes.
async fn seed_harbor_on_the_short_series(db: &Db) -> i64 {
    let matched = TmdbMatch {
        tmdb_id: 4242,
        title: "Glass Harbor".into(),
        year: Some(2019),
        overview: None,
        poster_path: None,
        imdb_id: None,
        tvdb_id: None,
        content_rating: None,
    };
    let show = upsert_show(db, "Glass Harbor", "t", Some(&matched))
        .await
        .unwrap();
    for e in 1..=3 {
        let file_id = seed_media_file(db, &harbor_file(e)).await;
        sqlx::query("UPDATE media_files SET duration_secs = ? WHERE id = ?")
            .bind(58 * 60 + e)
            .bind(file_id)
            .execute(&db.pool)
            .await
            .unwrap();
        upsert_episode(db, show, 1, e, file_id, None).await.unwrap();
    }
    show
}

async fn show_ids(db: &Db) -> Vec<Option<i64>> {
    sqlx::query_scalar("SELECT tmdb_id FROM shows ORDER BY id")
        .fetch_all(&db.pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn a_matched_series_keeps_its_match_in_a_dry_run_and_the_runtime_pick_is_listed() {
    let db = Db::connect_memory().await.unwrap();
    let show = seed_harbor_on_the_short_series(&db).await;
    let stub = runtime_stub();
    let dry = client(&stub, SecondReading::DryRun);
    let report = reconcile_show_matches(&db, &dry).await.unwrap();
    assert_eq!((report.checked, report.rematched), (1, 0));
    assert_eq!(show_ids(&db).await, vec![Some(4242)]);
    let first = moves(&db).await;
    assert_eq!(first.len(), 1);
    assert_eq!(
        (
            first[0].0.as_str(),
            first[0].1.as_str(),
            first[0].2,
            first[0].3
        ),
        (HARBOR, "show", Some(4242), Some(4343))
    );
    // The two candidates' details, as `on` reads them; nothing twice.
    assert_eq!(details_read(&stub), 2);
    let left = second_reading::settle(&db, &dry).await.unwrap();
    assert_eq!((left.episode, left.film, left.show), (0, 0, 1));
    // Later scans: the show is checked, a new file of it is indexed, the
    // rule is bumped and it is checked again. One row throughout.
    reconcile_show_matches(&db, &dry).await.unwrap();
    let picked = second_reading::match_show(
        &db,
        &dry,
        ("Glass Harbor", Path::new(&harbor_file(4))),
        Some(4242),
        &[],
        Some(58 * 60),
    )
    .await
    .unwrap();
    assert_eq!(picked.map(|m| m.tmdb_id), Some(4242));
    sqlx::query("UPDATE shows SET tmdb_match_rule = NULL WHERE id = ?")
        .bind(show)
        .execute(&db.pool)
        .await
        .unwrap();
    reconcile_show_matches(&db, &dry).await.unwrap();
    second_reading::settle(&db, &dry).await.unwrap();
    let second = moves(&db).await;
    assert_eq!(second.len(), 1);
    assert_eq!(second[0].4, first[0].4, "first_seen is kept");
    assert_eq!(show_ids(&db).await, vec![Some(4242)]);

    // `on`: the listed series is applied at the end of the next scan,
    // though the show is checked and no pass would pick it again.
    let on = client(&stub, SecondReading::On);
    let left = second_reading::settle(&db, &on).await.unwrap();
    assert_eq!(show_ids(&db).await, vec![Some(4343)]);
    assert_eq!((left.episode, left.film, left.show), (0, 0, 0));
    assert_eq!(moves(&db).await, vec![]);
}

#[tokio::test]
async fn off_reads_no_runtime_for_a_matched_series_and_on_applies_it() {
    let db = Db::connect_memory().await.unwrap();
    seed_harbor_on_the_short_series(&db).await;
    let stub = runtime_stub();
    let off = client(&stub, SecondReading::Off);
    let report = reconcile_show_matches(&db, &off).await.unwrap();
    assert_eq!((report.checked, report.rematched), (1, 0));
    // A new file of the show, with the folder's median to hand.
    let picked = second_reading::match_show(
        &db,
        &off,
        ("Glass Harbor", Path::new(&harbor_file(4))),
        Some(4242),
        &[],
        Some(58 * 60),
    )
    .await
    .unwrap();
    assert_eq!(picked.map(|m| m.tmdb_id), Some(4242));
    second_reading::settle(&db, &off).await.unwrap();
    assert_eq!(show_ids(&db).await, vec![Some(4242)]);
    assert_eq!(moves(&db).await, vec![]);
    assert_eq!(details_read(&stub), 0, "as before runtimes were read");

    // `on`, with nothing listed first: the folder's runtime decides.
    let db = Db::connect_memory().await.unwrap();
    seed_harbor_on_the_short_series(&db).await;
    let on = client(&stub, SecondReading::On);
    let report = reconcile_show_matches(&db, &on).await.unwrap();
    assert_eq!(report.rematched, 1);
    second_reading::settle(&db, &on).await.unwrap();
    assert_eq!(show_ids(&db).await, vec![Some(4343)]);
    assert_eq!(moves(&db).await, vec![]);
}

#[tokio::test]
async fn a_bound_series_is_not_weighed_or_listed() {
    let db = Db::connect_memory().await.unwrap();
    let show = seed_harbor_on_the_short_series(&db).await;
    let stub = runtime_stub();
    let dry = client(&stub, SecondReading::DryRun);
    // Listed, then bound by an admin: the row goes at the scan's end.
    reconcile_show_matches(&db, &dry).await.unwrap();
    assert_eq!(moves(&db).await.len(), 1);
    sqlx::query("UPDATE shows SET match_locked = 1, tmdb_match_rule = NULL WHERE id = ?")
        .bind(show)
        .execute(&db.pool)
        .await
        .unwrap();
    second_reading::settle(&db, &dry).await.unwrap();
    assert_eq!(moves(&db).await, vec![]);
    // Bound from the start: never picked again, never listed, and `on`
    // has nothing to apply.
    let before = stub.total_hits();
    let report = reconcile_show_matches(&db, &dry).await.unwrap();
    assert_eq!(report.checked, 0);
    second_reading::settle(&db, &client(&stub, SecondReading::On))
        .await
        .unwrap();
    assert_eq!(stub.total_hits(), before);
    assert_eq!(show_ids(&db).await, vec![Some(4242)]);
    assert_eq!(moves(&db).await, vec![]);
}

#[tokio::test]
async fn a_new_series_is_picked_by_its_runtime_in_a_dry_run() {
    let db = Db::connect_memory().await.unwrap();
    let stub = runtime_stub();
    let dry = client(&stub, SecondReading::DryRun);
    dry.begin_scan();
    // A folder of 58-minute files with no show row yet.
    let file = harbor_file(1);
    let picked = second_reading::match_show(
        &db,
        &dry,
        ("Glass Harbor", Path::new(&file)),
        None,
        &[],
        Some(58 * 60),
    )
    .await
    .unwrap();
    assert_eq!(picked.map(|m| m.tmdb_id), Some(4343));
    assert_eq!(moves(&db).await, vec![]);

    // A show the scan's first file matched before the folder had a
    // median (to the short series) is still being matched: its later
    // files and the post-scan re-match weigh the folder straight away.
    let db = Db::connect_memory().await.unwrap();
    let dry = client(&stub, SecondReading::DryRun);
    dry.begin_scan();
    let first = second_reading::match_show(
        &db,
        &dry,
        ("Glass Harbor", Path::new(&file)),
        None,
        &[],
        None,
    )
    .await
    .unwrap();
    assert_eq!(first.map(|m| m.tmdb_id), Some(4242));
    seed_harbor_on_the_short_series(&db).await;
    let report = reconcile_show_matches(&db, &dry).await.unwrap();
    assert_eq!(report.rematched, 1);
    second_reading::settle(&db, &dry).await.unwrap();
    assert_eq!(show_ids(&db).await, vec![Some(4343)]);
    assert_eq!(moves(&db).await, vec![]);
}

#[tokio::test]
async fn backfill_skips_matched_and_rated_movie_entirely() {
    // Fully-enriched row (tmdb_id + content_rating): zero work, zero
    // negcache churn — the common steady-state must stay free.
    let db = Db::connect_memory().await.unwrap();
    let file_id = seed_media_file(&db, "/lib/Heat (1995).mkv").await;
    let matched = TmdbMatch {
        tmdb_id: 949,
        title: "Heat".into(),
        year: Some(1995),
        overview: None,
        poster_path: None,
        imdb_id: None,
        tvdb_id: None,
        content_rating: Some("R".into()),
    };
    upsert_movie(&db, "Heat", Some(1995), file_id, "t", Some(&matched))
        .await
        .unwrap();
    let parsed = ParsedName::Movie {
        title: "Heat".into(),
        year: Some(1995),
    };
    let did = backfill_metadata(&db, "/lib/Heat (1995).mkv", &parsed, &no_tmdb())
        .await
        .unwrap();
    assert!(!did);
    let attempts: i64 =
        sqlx::query_scalar("SELECT rating_lookup_attempts FROM movies WHERE file_id = ?")
            .bind(file_id)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(attempts, 0, "rated row must not touch the negcache");
}

/// Seed a fully-enriched show (matched + rated) with one titled episode
/// backed by `path`, and return `(show_id, file_id)`. The shared fixture for
/// the steady-state request-avoidance and episode-tri-state tests.
async fn seed_enriched_show_episode(db: &Db, show: &str, path: &str, titled: bool) -> (i64, i64) {
    let file_id = seed_media_file(db, path).await;
    let matched = TmdbMatch {
        tmdb_id: 2316,
        title: show.into(),
        year: Some(2005),
        overview: None,
        poster_path: None,
        imdb_id: None,
        tvdb_id: None,
        content_rating: Some("TV-14".into()),
    };
    let show_id = upsert_show(db, show, "t", Some(&matched)).await.unwrap();
    let ep = titled.then(|| TmdbEpisode {
        title: Some("Pilot".into()),
        air_date: Some("2005-03-24".into()),
    });
    upsert_episode(db, show_id, 1, 1, file_id, ep.as_ref())
        .await
        .unwrap();
    (show_id, file_id)
}

#[tokio::test]
async fn backfill_unmatched_movie_negcaches_and_stops_re_searching() {
    // Finding #86: a movie that never matches TMDB (NULL tmdb_id) used to
    // issue a live /search/movie on every scan forever. After a definitive
    // no-results it must stamp the 0012 match negcache and issue ZERO
    // further search requests inside the cooldown.
    let db = Db::connect_memory().await.unwrap();
    let path = "/lib/Home Movies/birthday.mkv";
    let file_id = seed_media_file(&db, path).await;
    // An unmatched row: upsert_movie with no TMDB match (tmdb_id NULL).
    upsert_movie(&db, "birthday", None, file_id, "t", None)
        .await
        .unwrap();
    // Empty results = TMDB has no such title (a definitive no-results).
    let stub = crate::tmdb::stub::StubServer::start(|_| (200, r#"{"results":[]}"#.to_string()));
    let tmdb = TmdbClient::with_base(Some("k".into()), stub.base.clone());
    let parsed = ParsedName::Movie {
        title: "birthday".into(),
        year: None,
    };

    let did = backfill_metadata(&db, path, &parsed, &tmdb).await.unwrap();
    assert!(!did);
    let attempts: i64 =
        sqlx::query_scalar("SELECT match_lookup_attempts FROM movies WHERE file_id = ?")
            .bind(file_id)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(
        attempts, 1,
        "definitive no-results must stamp the match negcache"
    );
    let searches_after_first = stub.hit_count_containing("/search/movie");
    assert!(searches_after_first >= 1, "first pass must issue a search");

    // Second pass inside the cooldown: ZERO further search requests.
    let did2 = backfill_metadata(&db, path, &parsed, &tmdb).await.unwrap();
    assert!(!did2);
    assert_eq!(
        stub.hit_count_containing("/search/movie"),
        searches_after_first,
        "cooldown must issue zero further /search/movie requests"
    );
    let attempts2: i64 =
        sqlx::query_scalar("SELECT match_lookup_attempts FROM movies WHERE file_id = ?")
            .bind(file_id)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(attempts2, 1, "cooled-down row must not re-attempt");
}

#[tokio::test]
async fn backfill_unmatched_movie_transient_does_not_stamp() {
    // A transient outage on the match search must NOT stamp the negcache, so
    // a real title is not permanently suppressed by a passing 5xx window.
    let db = Db::connect_memory().await.unwrap();
    let path = "/lib/Movies/obscure.mkv";
    let file_id = seed_media_file(&db, path).await;
    upsert_movie(&db, "obscure", None, file_id, "t", None)
        .await
        .unwrap();
    let stub = crate::tmdb::stub::StubServer::start(|_| (503, "{}".to_string()));
    let tmdb = TmdbClient::with_base(Some("k".into()), stub.base.clone());
    let parsed = ParsedName::Movie {
        title: "obscure".into(),
        year: None,
    };
    backfill_metadata(&db, path, &parsed, &tmdb).await.unwrap();
    let attempts: i64 =
        sqlx::query_scalar("SELECT match_lookup_attempts FROM movies WHERE file_id = ?")
            .bind(file_id)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(
        attempts, 0,
        "transient match failure must NOT stamp the negcache"
    );
}

#[tokio::test]
async fn backfill_enriched_show_episode_issues_zero_tmdb_requests() {
    // Finding #2: a fully-enriched show (matched + rated) with a titled
    // (not-due) episode must do ZERO network work on a steady-state rescan.
    // Before the fix, match_show fired ~3 requests per unchanged episode file
    // per scan — the self-inflicted storm. The stub returns 500 on any hit,
    // so a single request would also fail loudly.
    let db = Db::connect_memory().await.unwrap();
    let path = "/lib/The Office/The Office S01E01.mkv";
    seed_enriched_show_episode(&db, "The Office", path, true).await;
    let stub = crate::tmdb::stub::StubServer::start(|_| (500, "{}".to_string()));
    let tmdb = TmdbClient::with_base(Some("k".into()), stub.base.clone());
    let parsed = ParsedName::Episode {
        show: "The Office".into(),
        season: 1,
        episode: 1,
    };
    let did = backfill_metadata(&db, path, &parsed, &tmdb).await.unwrap();
    assert!(!did);
    assert_eq!(
        stub.total_hits(),
        0,
        "fully-enriched show+episode must issue zero TMDB requests, got {:?}",
        stub.hits()
    );
}

#[tokio::test]
async fn backfill_episode_transient_does_not_stamp_definitive_does() {
    // Finding #1 at the episode negcache: a matched+rated show with an
    // untitled (DUE) episode. A 5xx on the per-episode fetch is transient and
    // must leave tmdb_lookup_attempts at 0; a 404 is a definitive miss and
    // stamps it to 1.
    let path = "/lib/The Office/The Office S01E01.mkv";
    let parsed = ParsedName::Episode {
        show: "The Office".into(),
        season: 1,
        episode: 1,
    };

    // Transient 502 → no stamp.
    let db = Db::connect_memory().await.unwrap();
    let (show_id, _) = seed_enriched_show_episode(&db, "The Office", path, false).await;
    let stub = crate::tmdb::stub::StubServer::start(|_| (502, "{}".to_string()));
    let tmdb = TmdbClient::with_base(Some("k".into()), stub.base.clone());
    backfill_metadata(&db, path, &parsed, &tmdb).await.unwrap();
    let attempts: i64 = sqlx::query_scalar(
            "SELECT tmdb_lookup_attempts FROM episodes WHERE show_id = ? AND season = 1 AND episode = 1",
        )
        .bind(show_id)
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(
        attempts, 0,
        "transient episode 5xx must NOT stamp the negcache"
    );
    assert!(stub.hit_count_containing("/episode/") >= 1);

    // Definitive 404 → stamp.
    let db2 = Db::connect_memory().await.unwrap();
    let (show_id2, _) = seed_enriched_show_episode(&db2, "The Office", path, false).await;
    let stub2 = crate::tmdb::stub::StubServer::start(|_| (404, "{}".to_string()));
    let tmdb2 = TmdbClient::with_base(Some("k".into()), stub2.base.clone());
    backfill_metadata(&db2, path, &parsed, &tmdb2)
        .await
        .unwrap();
    let attempts2: i64 = sqlx::query_scalar(
            "SELECT tmdb_lookup_attempts FROM episodes WHERE show_id = ? AND season = 1 AND episode = 1",
        )
        .bind(show_id2)
        .fetch_one(&db2.pool)
        .await
        .unwrap();
    assert_eq!(
        attempts2, 1,
        "definitive episode 404 must stamp the negcache"
    );
}

#[tokio::test]
async fn backfill_metadata_unknown_path_is_noop() {
    // An unchanged file with no stored media_files row (shouldn't happen,
    // but must not panic or error) backfills nothing.
    let db = Db::connect_memory().await.unwrap();
    let parsed = ParsedName::Episode {
        show: "Ghost".into(),
        season: 1,
        episode: 1,
    };
    let did = backfill_metadata(&db, "/lib/missing.mkv", &parsed, &no_tmdb())
        .await
        .unwrap();
    assert!(!did);
    assert_eq!(count(&db, "episodes").await, 0);
}

#[tokio::test]
async fn join_scan_contains_a_panicking_task() {
    // A panic inside the scan pass must come back as a plain Err so the
    // callers' `scanning`-flag cleanup always runs (it would otherwise
    // wedge `POST /scan` at 409 forever).
    let handle = tokio::spawn(async { panic!("synthetic scan panic") });
    let err = join_scan(handle)
        .await
        .expect_err("a panicking scan task must surface as Err");
    assert!(
        err.to_string().contains("panicked"),
        "unexpected error: {err}"
    );
}

#[test]
fn extras_dirs_are_skipped_by_path_component() {
    let root = Path::new("/media/Movies");
    for p in [
        "/media/Movies/Forgetting Sarah Marshall (2008)/Featurettes/Trailer.mkv",
        "/media/Movies/Some Movie (2002)/Plex Versions/Optimized for TV/Some Movie.mp4",
        "/media/Movies/Some Movie (2002)/Behind The Scenes/clip.mkv",
        "/media/Movies/Some Movie (2002)/extras/thing.mkv",
        "/media/Movies/.quarantine/Season 2/ep.avi",
        "/media/Movies/Some Movie (2002)/.grab/thing.mkv",
        "/media/Movies/Some Movie (2002)/BDMV/STREAM/00001.m2ts",
    ] {
        assert!(in_extras_dir(Path::new(p), root), "should skip: {p}");
    }
    for p in [
        "/media/Movies/Aladdin (2019)/Aladdin.2019.2160p.mkv",
        // The filename itself is never checked — only directories.
        "/media/Movies/Trailers (2021)/Trailer.mkv",
        "/media/Movies/The Sample Movie (1999)/sample movie.mkv",
        // A dotted title or filename is not a hidden directory.
        "/media/Movies/St. Elmo's Fire (1985)/.hidden-name.mkv",
    ] {
        // "Trailers (2021)" is not an exact component match; a title dir
        // merely CONTAINING an extras word must not be skipped.
        assert!(!in_extras_dir(Path::new(p), root), "should keep: {p}");
    }
    // TV: season-0 "Specials" must never be skipped.
    let tv_root = Path::new("/media/tv_shows");
    assert!(!in_extras_dir(
        Path::new("/media/tv_shows/Doctor Who/Specials/ep.mkv"),
        tv_root
    ));
}

#[test]
fn is_video_file_recognizes_extensions() {
    assert!(is_video_file("movie.mkv"));
    assert!(is_video_file("clip.mp4"));
    assert!(is_video_file("UPPER.MKV"));
    assert!(is_video_file("Trailer.MP4"));
    assert!(is_video_file("Film.2006.BluRay.1080p.DTS-MA.m2ts"));
    assert!(!is_video_file("subtitles.srt"));
    assert!(!is_video_file("notes.txt"));
    assert!(!is_video_file("metadata.nfo"));
    assert!(!is_video_file("noextension"));
}

// ── scan_once fixture harness ─────────────────────────────────────────
//
// These tests drive the real `scan_once` WalkDir walk end-to-end against a
// synthetic on-disk library, locking in the documented success criterion at
// the top of this file ("a 100-file fixture library scans in < 5s"). The
// lower-level tests above call `index_file`/`backfill` directly and never
// exercise the walk, the `is_video_file` filter, or the
// `files_seen`/`errors` accounting.
//
// CRITICAL: `scan_once` calls `probe::ffprobe` on every NEW video file, and
// ffprobe is a real external binary that may be absent in CI (and cannot
// probe empty files anyway). On a probe failure the code does
// `warn + errors += 1 + continue`. So these assertions target only
// counters that are deterministic regardless of whether ffprobe exists:
// `files_seen` (incremented before any probe, once per `is_video_file`
// match) is the reliable target. We do NOT assert indexed movie/episode
// counts, which depend on ffprobe succeeding.

use crate::filename::RootKind;
use tempfile::tempdir;

/// Build a synthetic library under `dir`: `n_videos` empty video files with
/// realistic movie/episode names cycling through `VIDEO_EXTENSIONS`, spread
/// across nested subdirectories to prove recursion, plus `n_decoys`
/// non-video files and an empty subdir to prove the `is_video_file` filter
/// and the `is_file()` check exclude them.
fn build_synthetic_library(dir: &std::path::Path, n_videos: usize, n_decoys: usize) {
    use std::fs::{File, create_dir_all};

    // A couple of nested subdirs so the walk has to recurse.
    let sub_a = dir.join("Movies");
    let sub_b = dir.join("Shows").join("Season 01");
    create_dir_all(&sub_a).unwrap();
    create_dir_all(&sub_b).unwrap();
    // An empty subdir that must be skipped (not a file).
    create_dir_all(dir.join("empty_dir")).unwrap();

    for i in 0..n_videos {
        let ext = VIDEO_EXTENSIONS[i % VIDEO_EXTENSIONS.len()];
        // Alternate movie-style and episode-style names, and alternate the
        // target subdirectory so recursion is exercised.
        let (name, target) = if i % 2 == 0 {
            (format!("Blade Runner {i} (1982).{ext}"), &sub_a)
        } else {
            let season = (i % 3) + 1;
            let episode = (i % 9) + 1;
            (format!("Show {i} S{season:02}E{episode:02}.{ext}"), &sub_b)
        };
        File::create(target.join(name)).unwrap();
    }

    // Decoys: non-video files plus a `.partial` (a video ext with a trailing
    // suffix, which must NOT match). Cycle through a few extensions.
    let decoy_exts = ["nfo", "srt", "txt", "jpg", "mkv.partial"];
    for i in 0..n_decoys {
        let ext = decoy_exts[i % decoy_exts.len()];
        File::create(sub_a.join(format!("decoy_{i}.{ext}"))).unwrap();
    }
}

#[tokio::test]
async fn scan_once_walks_synthetic_library_and_counts_only_videos() {
    let tmp = tempdir().unwrap();
    build_synthetic_library(tmp.path(), 12, 8);
    let db = Db::connect_memory().await.unwrap();
    let roots = vec![LibraryRoot {
        path: tmp.path().to_path_buf(),
        kind: RootKind::Movies,
    }];
    let report = scan_once(&db, &roots, &no_tmdb()).await.unwrap();
    // Only the 12 video files are seen; the 8 decoys and the directories
    // (including the empty one) are filtered out before the counter. This
    // is the core, ffprobe-independent assertion.
    assert_eq!(report.files_seen, 12);
}

#[tokio::test]
async fn scan_once_skips_unchanged_files_on_rescan() {
    // Proves the skip-unchanged fast path: when a media_files row already
    // matches the on-disk `(path, size_bytes, mtime)`, the scanner takes the
    // probe-FREE backfill branch and `continue`s — no ffprobe call. We
    // pre-seed rows whose path/size/mtime EXACTLY match the fixture files
    // (replicating `file_stat`'s RFC3339 mtime format), then assert the
    // first scan is all-skips: `files_seen == video count` and `errors == 0`
    // (a probe attempt on an empty file would otherwise bump `errors`).
    let tmp = tempdir().unwrap();
    build_synthetic_library(tmp.path(), 6, 3);
    let db = Db::connect_memory().await.unwrap();

    // Pre-seed a matching media_files row for every on-disk video file using
    // the SAME size + mtime the scanner will compute, so the
    // `prev_size == size_bytes && prev_mtime == mtime` skip branch fires.
    for entry in WalkDir::new(tmp.path()).follow_links(true) {
        let entry = entry.unwrap();
        if !entry.file_type().is_file() {
            continue;
        }
        let name = entry.file_name().to_str().unwrap();
        if !is_video_file(name) {
            continue;
        }
        let path = entry.path();
        let (size_bytes, mtime) = file_stat(path).unwrap();
        sqlx::query(
            "INSERT INTO media_files \
                 (path, size_bytes, mtime, container, duration_secs, video_codec, \
                  video_height, video_profile, hdr_format, audio_tracks_json, \
                  subtitle_tracks_json, scanned_at) \
                 VALUES (?, ?, ?, 'mkv', 1, 'h264', 1080, NULL, NULL, '[]', '[]', 't')",
        )
        .bind(path.to_str().unwrap())
        .bind(size_bytes)
        .bind(&mtime)
        .execute(&db.pool)
        .await
        .unwrap();
    }

    let roots = vec![LibraryRoot {
        path: tmp.path().to_path_buf(),
        kind: RootKind::Auto,
    }];
    let report = scan_once(&db, &roots, &no_tmdb()).await.unwrap();
    // Every video file matched an unchanged row, so the probe-free backfill
    // branch was taken for all of them: no ffprobe, hence no probe errors.
    assert_eq!(report.files_seen, 6);
    assert_eq!(
        report.errors, 0,
        "unchanged files must take the probe-free skip path (no ffprobe, no errors)"
    );
    // No new files were probed/indexed on this all-unchanged pass.
    assert_eq!(report.files_added, 0);
    assert_eq!(report.files_updated, 0);
}

/// A stub "ffprobe" that appends one line to `counter` per invocation and
/// exits 1, modeling a persistently-failing (corrupt/truncated) file so the
/// probe negcache can be observed by counting invocations across scans.
#[cfg(unix)]
fn write_counting_failing_probe_stub(
    dir: &std::path::Path,
    counter: &std::path::Path,
) -> std::path::PathBuf {
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;
    let p = dir.join("ffprobe_fail_stub.sh");
    let mut f = std::fs::File::create(&p).unwrap();
    writeln!(
        f,
        "#!/bin/sh\nprintf 'x\\n' >> \"{}\"\nexit 1",
        counter.display()
    )
    .unwrap();
    f.sync_all().unwrap();
    drop(f);
    let mut perms = std::fs::metadata(&p).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&p, perms).unwrap();
    p
}

/// A closed share is named in the report, and the films in it come back as
/// soon as the permissions are fixed: same size and mtime, so a cached
/// probe failure would hide them for a month.
#[tokio::test]
#[cfg(unix)]
async fn unreadable_films_are_named_and_return_once_readable() {
    use std::os::unix::fs::PermissionsExt;
    let chmod = |p: &std::path::Path, mode| {
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(mode)).unwrap()
    };
    let lib = tempdir().unwrap();
    let closed = lib.path().join("Closed");
    std::fs::create_dir(&closed).unwrap();
    let film = lib.path().join("Night Harbor (2019).mkv");
    std::fs::write(&film, b"film").unwrap();
    chmod(&film, 0o000);
    chmod(&closed, 0o000);
    if std::fs::File::open(&film).is_ok() {
        return; // root reads everything
    }
    let counter = lib.path().join("probes");
    let stub = write_counting_failing_probe_stub(lib.path(), &counter);
    let db = Db::connect_memory().await.unwrap();
    let roots = vec![LibraryRoot {
        path: lib.path().to_path_buf(),
        kind: RootKind::Movies,
    }];
    let scan = || async {
        scan_once_with_probe_bin(&db, &roots, &no_tmdb(), stub.to_str().unwrap()).await
    };
    let r = scan().await.unwrap();
    chmod(&closed, 0o755);
    assert_eq!((r.unreadable, r.probe_failures), (2, 0));
    assert_eq!(r.unreadable_sample.as_deref(), closed.to_str());
    assert!(!counter.exists());

    chmod(&film, 0o644);
    let r = scan().await.unwrap();
    assert_eq!((r.unreadable, r.probe_failures), (0, 1), "probed at once");
}

#[tokio::test]
#[cfg(unix)]
async fn probe_failure_is_negcached_surfaced_and_reprobed_on_reencode() {
    // Finding #84: a file whose ffprobe fails must (a) be surfaced by path in
    // the ScanReport, (b) NOT be re-probed on the next unchanged scan (the
    // per-scan storm on the 11 corrupt rips), and (c) be re-probed once it is
    // re-encoded (changed size/mtime).
    let lib = tempdir().unwrap();
    let stubdir = tempdir().unwrap();
    let counter = stubdir.path().join("invocations");
    let video = lib.path().join("Corrupt Movie (2020).mkv");
    std::fs::write(&video, b"bad").unwrap();
    let stub = write_counting_failing_probe_stub(stubdir.path(), &counter);
    let stub_bin = stub.to_str().unwrap();
    let db = Db::connect_memory().await.unwrap();
    let roots = vec![LibraryRoot {
        path: lib.path().to_path_buf(),
        kind: RootKind::Movies,
    }];
    let invocations = |c: &std::path::Path| -> usize {
        std::fs::read_to_string(c)
            .map(|s| s.lines().count())
            .unwrap_or(0)
    };

    // (1) First scan: probe fails, the path is surfaced, stub invoked once.
    let r1 = scan_once_with_probe_bin(&db, &roots, &no_tmdb(), stub_bin)
        .await
        .unwrap();
    assert_eq!(r1.probe_failures, 1, "probe failure must be counted");
    assert!(
        r1.probe_failed_paths
            .iter()
            .any(|p| p.ends_with("Corrupt Movie (2020).mkv")),
        "the failing path must be surfaced, got {:?}",
        r1.probe_failed_paths
    );
    assert_eq!(invocations(&counter), 1, "first scan probes once");

    // (2) Second scan, file unchanged: NOT re-probed, but still surfaced.
    let r2 = scan_once_with_probe_bin(&db, &roots, &no_tmdb(), stub_bin)
        .await
        .unwrap();
    assert_eq!(
        invocations(&counter),
        1,
        "an unchanged failing file must NOT be re-probed within the cooldown"
    );
    assert_eq!(
        r2.probe_failures, 1,
        "the file stays surfaced from the negcache even without a re-probe"
    );

    // (3) Re-encode (size changes) → probed again immediately.
    std::fs::write(&video, b"a longer set of different bytes now").unwrap();
    scan_once_with_probe_bin(&db, &roots, &no_tmdb(), stub_bin)
        .await
        .unwrap();
    assert_eq!(
        invocations(&counter),
        2,
        "a re-encoded file (new size/mtime) must be re-probed immediately"
    );
}

#[tokio::test]
async fn scan_prunes_deleted_files_and_reaps_orphan_watch_state() {
    // A row whose file vanished from disk must be removed at the end of
    // the pass (cascading its movie), and the watch state that pointed at
    // it reaped — while the surviving title's row and watch state stay.
    let tmp = tempdir().unwrap();
    let kept_path = tmp.path().join("Kept Movie (2020).mkv");
    std::fs::write(&kept_path, b"bytes").unwrap();
    let db = Db::connect_memory().await.unwrap();

    // Seed the surviving file with its EXACT on-disk stat so the scan
    // takes the probe-free skip branch (no real ffprobe needed).
    let (size, mtime) = file_stat(&kept_path).unwrap();
    sqlx::query(
        "INSERT INTO media_files \
             (path, size_bytes, mtime, container, duration_secs, video_codec, \
              video_height, video_profile, hdr_format, audio_tracks_json, \
              subtitle_tracks_json, scanned_at) \
             VALUES (?, ?, ?, 'mkv', 1, 'h264', 1080, NULL, NULL, '[]', '[]', 't')",
    )
    .bind(kept_path.to_str().unwrap())
    .bind(size)
    .bind(&mtime)
    .execute(&db.pool)
    .await
    .unwrap();
    let kept_file: i64 = sqlx::query_scalar("SELECT id FROM media_files WHERE path = ?")
        .bind(kept_path.to_str().unwrap())
        .fetch_one(&db.pool)
        .await
        .unwrap();
    upsert_movie(&db, "Kept Movie", Some(2020), kept_file, "t", None)
        .await
        .unwrap();

    // A second row whose path never existed on disk (a deleted file).
    let gone_path = tmp.path().join("Gone Movie (2019).mkv");
    let gone_file = seed_media_file(&db, gone_path.to_str().unwrap()).await;
    upsert_movie(&db, "Gone Movie", Some(2019), gone_file, "t", None)
        .await
        .unwrap();

    // A third row that still exists on disk but sits in a hidden
    // (quarantine) dir the walk now skips — indexed before the skip.
    let hidden_dir = tmp.path().join(".quarantine");
    std::fs::create_dir(&hidden_dir).unwrap();
    let hidden_path = hidden_dir.join("Hidden Movie (2018).mkv");
    std::fs::write(&hidden_path, b"bytes").unwrap();
    let hidden_file = seed_media_file(&db, hidden_path.to_str().unwrap()).await;
    upsert_movie(&db, "Hidden Movie", Some(2018), hidden_file, "t", None)
        .await
        .unwrap();

    let (kept_movie, gone_movie): (i64, i64) = {
        let k: i64 = sqlx::query_scalar("SELECT id FROM movies WHERE file_id = ?")
            .bind(kept_file)
            .fetch_one(&db.pool)
            .await
            .unwrap();
        let g: i64 = sqlx::query_scalar("SELECT id FROM movies WHERE file_id = ?")
            .bind(gone_file)
            .fetch_one(&db.pool)
            .await
            .unwrap();
        (k, g)
    };
    for movie_id in [kept_movie, gone_movie] {
        sqlx::query(
            "INSERT INTO media_watch_state \
                 (sub, media_kind, media_id, position_secs, watched_at, completed) \
                 VALUES ('plex:1', 'movie', ?, 10, 't', 0)",
        )
        .bind(movie_id)
        .execute(&db.pool)
        .await
        .unwrap();
    }

    let roots = vec![LibraryRoot {
        path: tmp.path().to_path_buf(),
        kind: RootKind::Movies,
    }];
    let report = scan_once(&db, &roots, &no_tmdb()).await.unwrap();

    assert_eq!(
        report.files_removed, 2,
        "the deleted file's and the hidden-dir file's rows are pruned"
    );
    assert_eq!(
        report.watch_orphans_removed, 1,
        "the orphaned watch row is reaped"
    );
    assert_eq!(count(&db, "media_files").await, 1);
    assert_eq!(count(&db, "movies").await, 1, "cascade removed the movie");
    let surviving_watch: i64 =
        sqlx::query_scalar("SELECT media_id FROM media_watch_state WHERE media_kind='movie'")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(
        surviving_watch, kept_movie,
        "the surviving title's watch state stays"
    );
}

#[tokio::test]
#[cfg(unix)]
async fn scan_counts_non_utf8_video_names_without_failing_prune() {
    // A video file with a non-UTF-8 name cannot be indexed (paths are
    // stored as TEXT) but used to vanish silently. It must be counted in
    // files_skipped_non_utf8, must NOT bump errors, and must NOT
    // disqualify the root from the missing-file prune (the condition is
    // permanent, not a transient I/O failure).
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let tmp = tempdir().unwrap();
    // Invalid UTF-8 byte in the stem; extension still reads ".mkv".
    // APFS/HFS+ (macOS) reject non-UTF-8 names outright (EILSEQ), so the
    // full scenario is only constructible on Linux filesystems — exactly
    // where prod (NAS, ext4/xfs in Docker) runs and where CI executes.
    // On a UTF-8-enforcing FS, degrade to proving the healthy-prune half.
    let bad_name = OsStr::from_bytes(b"caf\xff (2020).mkv");
    let non_utf8_supported = std::fs::write(tmp.path().join(bad_name), b"bytes").is_ok();
    if non_utf8_supported {
        // Non-video non-UTF-8 junk stays silent (no count).
        let bad_junk = OsStr::from_bytes(b"junk\xff.nfo");
        std::fs::write(tmp.path().join(bad_junk), b"x").unwrap();
    }

    let db = Db::connect_memory().await.unwrap();
    // Explicitly empty on filesystems which cannot create the invalid name.
    std::fs::write(tmp.path().join(prune::CONFIRM), "").unwrap();
    // A vanished row under the same root: prune must still fire.
    let gone = tmp.path().join("Gone (2019).mkv");
    let gone_file = seed_media_file(&db, gone.to_str().unwrap()).await;
    upsert_movie(&db, "Gone", Some(2019), gone_file, "t", None)
        .await
        .unwrap();

    let roots = vec![LibraryRoot {
        path: tmp.path().to_path_buf(),
        kind: RootKind::Movies,
    }];
    let report = scan_once(&db, &roots, &no_tmdb()).await.unwrap();

    if non_utf8_supported {
        assert_eq!(
            report.files_skipped_non_utf8, 1,
            "the non-utf8 VIDEO file is counted (junk is not)"
        );
    } else {
        eprintln!("filesystem enforces UTF-8 names; non-utf8 half skipped");
    }
    assert_eq!(report.errors, 0, "non-utf8 is a skip stat, not an error");
    assert_eq!(
        report.files_removed, 1,
        "the root stays prune-healthy despite the non-utf8 skip"
    );
}

#[tokio::test]
async fn scan_surfaces_reversed_corrupt_basenames_for_library_health() {
    // S0 item 5: a byte/char-reversed basename (upstream-renamer corruption,
    // e.g. Sons of Anarchy's byte-reversed final season) is correctly
    // refused by classify() and produces no episode row — but it used to
    // vanish silently, the only trace a WARN in ephemeral container logs.
    // The scan report must now COUNT it and sample its path so a
    // library-health view (GET /scan/status → last_report) can surface the
    // rename-on-disk-and-rescan action. Counted in the walk phase, so the
    // assertion is ffprobe-independent (empty fixtures fail to probe, which
    // only bumps `errors` — deliberately not asserted here).
    let tmp = tempdir().unwrap();
    let shows = tmp.path().join("Sons of Anarchy");
    std::fs::create_dir_all(&shows).unwrap();
    // "Sons of Anarchy S07E010.mkv" with the stem byte-reversed (extension
    // left intact by the renamer): the forward name misses every episode
    // regex, but the reversed stem matches SxxExx — exactly what
    // is_corrupt_reversed detects.
    let reversed = shows.join("010E70S yhcranA fo snoS.mkv");
    std::fs::write(&reversed, b"bytes").unwrap();
    // A healthy sibling proves only the corrupt file is flagged.
    let healthy = shows.join("Sons of Anarchy S01E01.mkv");
    std::fs::write(&healthy, b"bytes").unwrap();

    let db = Db::connect_memory().await.unwrap();
    let roots = vec![LibraryRoot {
        path: tmp.path().to_path_buf(),
        kind: RootKind::Shows,
    }];
    let report = scan_once(&db, &roots, &no_tmdb()).await.unwrap();

    assert_eq!(report.files_seen, 2, "both files are walked");
    assert_eq!(
        report.files_refused_corrupt, 1,
        "exactly the reversed basename is flagged as corrupt"
    );
    assert_eq!(report.refused_corrupt_paths.len(), 1);
    assert!(
        report.refused_corrupt_paths[0].contains("010E70S yhcranA fo snoS"),
        "the offending path is surfaced for the operator: {:?}",
        report.refused_corrupt_paths
    );
}

#[tokio::test]
#[cfg(unix)]
async fn scan_skips_symlinks_escaping_all_roots() {
    // Consistency with stream_file: a symlinked file whose canonical path
    // escapes every library root would be indexed by the scanner but
    // refused by path_within_roots at stream time — a permanently
    // unplayable row. The scanner must skip (and count) it, while a
    // symlink resolving WITHIN a root stays indexable.
    let root = tempdir().unwrap();
    let outside = tempdir().unwrap();

    // A real, in-root file (seeded as unchanged so no ffprobe is needed).
    let real = root.path().join("Inside (2020).mkv");
    std::fs::write(&real, b"bytes").unwrap();
    // An in-root symlink to an in-root target: allowed.
    let in_link = root.path().join("Also Inside (2021).mkv");
    std::os::unix::fs::symlink(&real, &in_link).unwrap();
    // An in-root symlink escaping to a file outside every root: skipped.
    let escapee_target = outside.path().join("Escapee (2022).mkv");
    std::fs::write(&escapee_target, b"bytes").unwrap();
    let escapee = root.path().join("Escapee (2022).mkv");
    std::os::unix::fs::symlink(&escapee_target, &escapee).unwrap();

    let db = Db::connect_memory().await.unwrap();
    for p in [&real, &in_link] {
        let (size, mtime) = file_stat(p).unwrap();
        sqlx::query(
            "INSERT INTO media_files \
                 (path, size_bytes, mtime, container, duration_secs, video_codec, \
                  video_height, video_profile, hdr_format, audio_tracks_json, \
                  subtitle_tracks_json, scanned_at) \
                 VALUES (?, ?, ?, 'mkv', 1, 'h264', 1080, NULL, NULL, '[]', '[]', 't')",
        )
        .bind(p.to_str().unwrap())
        .bind(size)
        .bind(&mtime)
        .execute(&db.pool)
        .await
        .unwrap();
    }

    let roots = vec![LibraryRoot {
        path: root.path().to_path_buf(),
        kind: RootKind::Movies,
    }];
    let report = scan_once(&db, &roots, &no_tmdb()).await.unwrap();

    assert_eq!(report.files_seen, 3, "all three candidates are walked");
    assert_eq!(
        report.files_skipped_outside_roots, 1,
        "exactly the escaping symlink is skipped"
    );
    let escapee_rows: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM media_files WHERE path LIKE '%Escapee%'")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(escapee_rows, 0, "the escapee must not be indexed");
    // The in-root rows survive (the escapee skip must not poison prune).
    assert_eq!(count(&db, "media_files").await, 2);
}

#[tokio::test]
async fn scan_with_missing_root_never_prunes() {
    // REGRESSION: an unmounted/missing MEDIA_LIBRARY_PATHS volume must not
    // be read as "every file was deleted". A configured root whose
    // directory does not exist enumerates 0 files; pruning against that
    // view used to delete EVERY media_files row, cascade movies/episodes,
    // and let the watch-state GC reap all progress.
    let db = Db::connect_memory().await.unwrap();
    let gone_root = std::path::PathBuf::from("/definitely-not-mounted-eex-test");
    let file_id = seed_media_file(&db, "/definitely-not-mounted-eex-test/Movie (2020).mkv").await;
    upsert_movie(&db, "Movie", Some(2020), file_id, "t", None)
        .await
        .unwrap();
    let movie_id: i64 = sqlx::query_scalar("SELECT id FROM movies WHERE file_id = ?")
        .bind(file_id)
        .fetch_one(&db.pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO media_watch_state \
             (sub, media_kind, media_id, position_secs, watched_at, completed) \
             VALUES ('plex:1', 'movie', ?, 10, 't', 0)",
    )
    .bind(movie_id)
    .execute(&db.pool)
    .await
    .unwrap();

    let roots = vec![LibraryRoot {
        path: gone_root,
        kind: RootKind::Movies,
    }];
    let report = scan_once(&db, &roots, &no_tmdb()).await.unwrap();

    assert_eq!(report.files_removed, 0, "missing root must prune nothing");
    assert_eq!(report.watch_orphans_removed, 0, "watch state must survive");
    assert!(
        report.errors >= 1,
        "the skipped root is surfaced as an error"
    );
    assert_eq!(count(&db, "media_files").await, 1);
    assert_eq!(count(&db, "movies").await, 1);
    assert_eq!(count(&db, "media_watch_state").await, 1);
}

#[tokio::test]
async fn scan_holds_empty_root_until_media_returns_or_removal_is_confirmed() {
    let db = Db::connect_memory().await.unwrap();
    let parent = tempdir().unwrap();
    let mount = parent.path().join("Movies");
    std::fs::create_dir(&mount).unwrap();
    let title = mount.join("Ocean (2018).mkv");
    let file_id = seed_media_file(&db, title.to_str().unwrap()).await;
    upsert_movie(&db, "Ocean", Some(2018), file_id, "t", None)
        .await
        .unwrap();
    sqlx::query("INSERT INTO media_watch_state(sub,media_kind,media_id,position_secs,watched_at) SELECT 'plex:1','movie',id,27,'t' FROM movies")
            .execute(&db.pool).await.unwrap();
    let roots = [LibraryRoot {
        path: mount.clone(),
        kind: RootKind::Movies,
    }];
    // A mount point may contain NAS metadata even while the share is gone.
    std::fs::write(mount.join("notes.txt"), "empty").unwrap();
    for _ in 0..2 {
        let report = scan_once(&db, &roots, &no_tmdb()).await.unwrap();
        assert_eq!((report.files_removed, report.watch_orphans_removed), (0, 0));
    }
    std::fs::write(&title, b"fixture").unwrap();
    scan_once(&db, &roots, &no_tmdb()).await.unwrap();
    let saved: (i64, i64) = sqlx::query_as(
        "SELECT file_id,position_secs FROM movies m JOIN media_watch_state w ON m.id=w.media_id",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(saved, (file_id, 27));
    std::fs::remove_file(title).unwrap();
    std::fs::write(mount.join(".emerald-prune-missing"), "").unwrap();
    let report = scan_once(&db, &roots, &no_tmdb()).await.unwrap();
    assert_eq!((report.files_removed, report.watch_orphans_removed), (1, 1));
}

#[tokio::test]
async fn scan_prunes_only_under_healthy_roots() {
    // Mixed config: one healthy root with a genuinely deleted file, one
    // missing root with intact rows. Exactly the healthy root's vanished
    // file is pruned; the missing root's catalog is untouched.
    let tmp = tempdir().unwrap();
    let db = Db::connect_memory().await.unwrap();

    // The last file in this root was deliberately removed.
    std::fs::write(tmp.path().join(prune::CONFIRM), "").unwrap();
    let gone_path = tmp.path().join("Deleted (2019).mkv");
    let gone_file = seed_media_file(&db, gone_path.to_str().unwrap()).await;
    upsert_movie(&db, "Deleted", Some(2019), gone_file, "t", None)
        .await
        .unwrap();

    // Missing root: a row that must survive.
    let kept_file = seed_media_file(&db, "/unmounted-eex-test/Kept (2021).mkv").await;
    upsert_movie(&db, "Kept", Some(2021), kept_file, "t", None)
        .await
        .unwrap();

    let roots = vec![
        LibraryRoot {
            path: tmp.path().to_path_buf(),
            kind: RootKind::Movies,
        },
        LibraryRoot {
            path: std::path::PathBuf::from("/unmounted-eex-test"),
            kind: RootKind::Movies,
        },
    ];
    let report = scan_once(&db, &roots, &no_tmdb()).await.unwrap();

    assert_eq!(
        report.files_removed, 1,
        "exactly the healthy root's deleted file is pruned"
    );
    let remaining: Vec<String> = sqlx::query_scalar("SELECT path FROM media_files")
        .fetch_all(&db.pool)
        .await
        .unwrap();
    assert_eq!(remaining, vec!["/unmounted-eex-test/Kept (2021).mkv"]);
    assert_eq!(count(&db, "movies").await, 1);
}

#[tokio::test]
async fn scan_with_no_roots_never_prunes() {
    // Empty roots (dev/tests) must never trigger the reconciliation pass —
    // otherwise a misconfigured deploy with MEDIA_LIBRARY_PATHS unset
    // would empty the entire library DB on its first scan.
    let db = Db::connect_memory().await.unwrap();
    let file_id = seed_media_file(&db, "/lib/not-on-this-machine.mkv").await;
    upsert_movie(&db, "Phantom", None, file_id, "t", None)
        .await
        .unwrap();

    let report = scan_once(&db, &[], &no_tmdb()).await.unwrap();
    assert_eq!(report.files_removed, 0);
    assert_eq!(count(&db, "media_files").await, 1);
    assert_eq!(count(&db, "movies").await, 1);
}

#[tokio::test]
async fn scan_handles_rename_as_prune_plus_add() {
    // A successfully indexed replacement makes this a normal rename. A
    // failed probe must not justify deleting the last indexed file.
    let tmp = tempdir().unwrap();
    let new_path = tmp.path().join("Renamed (2021).mkv");
    std::fs::write(&new_path, b"bytes").unwrap();
    let db = Db::connect_memory().await.unwrap();

    let old_file = seed_media_file(&db, tmp.path().join("Old (2021).mkv").to_str().unwrap()).await;
    upsert_movie(&db, "Old", Some(2021), old_file, "t", None)
        .await
        .unwrap();

    let roots = vec![LibraryRoot {
        path: tmp.path().to_path_buf(),
        kind: RootKind::Movies,
    }];
    let failed = scan_once_with_probe_bin(&db, &roots, &no_tmdb(), "/no/such/probe")
        .await
        .unwrap();
    assert_eq!(
        failed.files_removed, 0,
        "an unverified replacement cannot evict the only movie"
    );
    let (size, mtime) = file_stat(&new_path).unwrap();
    let new_id = seed_media_file(&db, new_path.to_str().unwrap()).await;
    sqlx::query("UPDATE media_files SET size_bytes=?,mtime=? WHERE id=?")
        .bind(size)
        .bind(mtime)
        .bind(new_id)
        .execute(&db.pool)
        .await
        .unwrap();
    upsert_movie(&db, "Renamed", Some(2021), new_id, "t", None)
        .await
        .unwrap();
    let report = scan_once(&db, &roots, &no_tmdb()).await.unwrap();
    assert_eq!(report.files_seen, 1, "the renamed file is walked");
    assert_eq!(report.files_removed, 1, "the old path's row is pruned");
    let old_rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM media_files WHERE path = ?")
        .bind(tmp.path().join("Old (2021).mkv").to_str().unwrap())
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(old_rows, 0);
}

#[tokio::test]
#[cfg(unix)]
async fn scan_once_100_file_library_within_perf_budget() {
    // Regression guard for the stated success criterion (scanner.rs line 11:
    // "a 100-file fixture library scans in < 5s"). Drives the REAL scan_once
    // orchestration end-to-end — walk + stat + skip-check + classify + the
    // movie/episode upserts + prune/GC reconciliation — over a 100-file
    // library. A deterministic ffprobe stub stands in for the binary so
    // every file actually PROBES + INDEXES (the bar then covers the DB write
    // path, not just the walk-then-error path empty files would take), and
    // the figure reflects scan_once's own overhead rather than ffprobe's
    // variable decode cost. Runs without real media files or an installed
    // ffprobe, as CI does.
    let stub_dir = tempfile::tempdir().unwrap();
    let stub = crate::probe::write_echoing_stub_path(stub_dir.path());

    let tmp = tempdir().unwrap();
    build_synthetic_library(tmp.path(), 100, 0);
    let db = Db::connect_memory().await.unwrap();
    let roots = vec![LibraryRoot {
        path: tmp.path().to_path_buf(),
        kind: RootKind::Movies,
    }];
    let start = std::time::Instant::now();
    let report = scan_once_with_probe_bin(&db, &roots, &no_tmdb(), stub.to_str().unwrap())
        .await
        .unwrap();
    let elapsed = start.elapsed();
    assert_eq!(report.files_seen, 100, "all 100 videos walked");
    assert_eq!(report.files_added, 100, "all 100 videos probed + indexed");
    assert_eq!(
        report.errors, 0,
        "no probe/index errors on the clean fixture"
    );
    // Wall-clock bound only where the run has the machine to itself: CI sets
    // EEX_PERF_ASSERT to a budget in seconds sized for its runner (the 5s
    // reference figure on the doc line above is for the NAS-class box; a
    // shared 2-4 vCPU runner needs headroom, and the guard exists to catch
    // an O(n^2) or per-file-probe regression, not a 20% drift). Locally, a
    // parallel vitest/cargo run spawning 100 ffprobe stubs under contention
    // blew a fixed bar spuriously, so an unset flag only reports.
    match std::env::var("EEX_PERF_ASSERT")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
    {
        Some(budget_secs) => assert!(
            elapsed < std::time::Duration::from_secs(budget_secs),
            "100-file scan took {elapsed:?} (budget {budget_secs}s; reference bar <5s)"
        ),
        None => {
            eprintln!("perf bound not asserted (EEX_PERF_ASSERT unset); elapsed={elapsed:?}")
        }
    }
}

#[test]
fn is_video_file_filters_extensions() {
    // Pins the filter behavior the harness relies on: known video
    // extensions match (case-insensitively), everything else does not.
    assert!(is_video_file("a.mkv"));
    assert!(is_video_file("A.MP4"));
    assert!(!is_video_file("a.nfo"));
    assert!(!is_video_file("noext"));
    // A trailing `.partial` suffix means the real extension is not a video
    // extension, so it must be excluded.
    assert!(!is_video_file("a.mkv.partial"));
}

/// Create a synthetic FLAT library of `n` video files (plus `noise`
/// non-video sidecar files) under `root`, returning the count of video
/// files written. Files have real bytes so `file_stat` reports a non-zero
/// size; the probe itself is driven by the deterministic echoing stub, not
/// these contents. Distinct from the nested-dir `build_synthetic_library`
/// used by the scan_once harness above — kept separate to avoid coupling
/// the throughput benchmark to that harness's directory layout.
#[cfg(unix)]
fn build_flat_probe_library(root: &Path, n: usize, noise: usize) -> usize {
    use std::io::Write;
    for i in 0..n {
        let p = root.join(format!("Movie {i} (2020).mkv"));
        let mut f = std::fs::File::create(&p).unwrap();
        f.write_all(b"not real video bytes").unwrap();
    }
    for i in 0..noise {
        let p = root.join(format!("notes_{i}.txt"));
        let mut f = std::fs::File::create(&p).unwrap();
        f.write_all(b"sidecar").unwrap();
    }
    n
}

#[tokio::test]
#[cfg(unix)]
async fn scan_probe_path_throughput_parametrized() {
    // Real benchmark for the SLOW path: empty-file scans let ffprobe fail
    // fast or be absent, so they never time the spawn+parse cost that
    // dominates a first-time production scan. This drives a SUCCESSFUL
    // ffprobe per file via a deterministic stub, plus the same file_stat +
    // is_video_file walk work production does, so it models the real scan.
    let stub_dir = tempfile::tempdir().unwrap();
    let stub = crate::probe::write_echoing_stub_path(stub_dir.path());

    for &n in &[10usize, 50, 200] {
        let tmp = tempfile::tempdir().unwrap();
        build_flat_probe_library(tmp.path(), n, n / 5);

        let mut probed = 0usize;
        let start = std::time::Instant::now();
        for entry in WalkDir::new(tmp.path()).follow_links(true) {
            let entry = entry.unwrap();
            if !entry.file_type().is_file() {
                continue;
            }
            let name = entry.file_name().to_str().unwrap();
            if !is_video_file(name) {
                continue;
            }
            let path = entry.path();
            let _stat = file_stat(path).unwrap();
            let p = crate::probe::ffprobe_with_bin_for_test(stub.to_str().unwrap(), path)
                .await
                .expect("stub probe must succeed");
            // Touch a parsed field so the parse is not optimized away.
            assert!(p.video_height.is_some());
            probed += 1;
        }
        let elapsed = start.elapsed();

        assert_eq!(probed, n, "every video file must be probed (n={n})");
        if n == 200 {
            assert!(
                elapsed < std::time::Duration::from_secs(30),
                "200-file probe-path scan took {elapsed:?} (regression tripwire)"
            );
        }
    }
}

// ── Music ─────────────────────────────────────────────────────────────

/// A `FileProbe` for an audio file: a duration + the given container-level
/// tags, no video stream (mirrors what ffprobe reports for a real track).
fn music_probe(tags: &[(&str, &str)], duration: i64) -> FileProbe {
    FileProbe {
        container: Some("flac".into()),
        duration_secs: Some(duration),
        video_codec: None,
        video_height: None,
        video_profile: None,
        video_codec_tag: None,
        hdr_format: None,
        audio_tracks: vec![AudioTrack {
            index: 0,
            codec: Some("flac".into()),
            channels: Some(2),
            language: None,
            title: None,
        }],
        subtitle_tracks: vec![],
        format_tags: tags
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect(),
        chapters: Vec::new(),
    }
}

/// An image store for scans whose tests never look at it.
fn test_images() -> crate::artwork::Store {
    crate::artwork::Store::open(
        std::env::temp_dir().join("media-core-test-images-unused"),
        u64::MAX,
    )
}

// ── Photos & audiobooks ────────────────────────────────────────────

#[test]
fn image_and_audiobook_extensions_recognized() {
    assert!(is_image_file("IMG_0001.JPG"));
    assert!(is_image_file("pic.heic"));
    assert!(!is_image_file("movie.mkv"));
    assert!(!is_image_file("noext"));
    // m4b is audiobook-only; plain audio counts for audiobooks too.
    assert!(is_audiobook_file("book.m4b"));
    assert!(is_audiobook_file("book.mp3"));
    assert!(!is_audio_file("book.m4b"));
}

#[test]
fn exif_datetime_with_a_non_ascii_tail_is_no_date() {
    // Fuzz regression: byte 19 fell inside the character and panicked.
    for raw in [
        "2023:06:14 10:20:3\u{e9}",
        "2023:06:14 10:20\u{fffd}\u{fffd}",
        "2023:06:14 \u{1F600}\u{1F600}",
    ] {
        assert_eq!(exif_datetime_to_sortable(raw), None, "{raw}");
    }
}

#[test]
fn exif_datetime_converts_to_sortable() {
    assert_eq!(
        exif_datetime_to_sortable("2023:06:14 10:20:30"),
        Some("2023-06-14T10:20:30".to_string())
    );
    assert_eq!(exif_datetime_to_sortable("garbage"), None);
    assert_eq!(exif_datetime_to_sortable("2023-06-14 10:20:30"), None);
    assert_eq!(exif_datetime_to_sortable(""), None);
}

/// Smallest JPEG kamadak-exif will parse: an SOI marker, an APP1 segment
/// holding `"Exif\0\0"` and a TIFF block, then EOI. Hand-assembled so the
/// test drives the real container/EXIF decode rather than a mocked
/// `Field`. IFD0 carries `DateTime`, and an `ExifIFDPointer` hangs a
/// sub-IFD carrying `DateTimeOriginal` plus the pixel dimension tags.
fn exif_jpeg(datetime: &str, datetime_original: Option<&str>) -> Vec<u8> {
    fn entry(buf: &mut Vec<u8>, tag: u16, kind: u16, count: u32, value: u32) {
        buf.extend_from_slice(&tag.to_le_bytes());
        buf.extend_from_slice(&kind.to_le_bytes());
        buf.extend_from_slice(&count.to_le_bytes());
        buf.extend_from_slice(&value.to_le_bytes());
    }
    let dt = format!("{datetime}\0").into_bytes();
    let dto = datetime_original.map(|s| format!("{s}\0").into_bytes());
    // IFD0 spans 2 + 2*12 + 4 bytes from offset 8; the sub-IFD spans
    // 2 + n*12 + 4 from there, and out-of-line data follows it.
    let sub_ifd_off: u32 = 38;
    let sub_entries: u32 = if dto.is_some() { 3 } else { 2 };
    let data_off: u32 = sub_ifd_off + 2 + sub_entries * 12 + 4;

    let mut tiff = Vec::new();
    tiff.extend_from_slice(b"II");
    tiff.extend_from_slice(&42u16.to_le_bytes());
    tiff.extend_from_slice(&8u32.to_le_bytes());
    tiff.extend_from_slice(&2u16.to_le_bytes()); // IFD0, 2 entries
    entry(&mut tiff, 0x0132, 2, dt.len() as u32, data_off); // DateTime
    entry(&mut tiff, 0x8769, 4, 1, sub_ifd_off); // ExifIFDPointer
    tiff.extend_from_slice(&0u32.to_le_bytes()); // no IFD1
    assert_eq!(tiff.len(), sub_ifd_off as usize, "IFD0 layout drifted");
    tiff.extend_from_slice(&(sub_entries as u16).to_le_bytes());
    if let Some(dto) = &dto {
        // DateTimeOriginal, stored out of line right after DateTime.
        entry(
            &mut tiff,
            0x9003,
            2,
            dto.len() as u32,
            data_off + dt.len() as u32,
        );
    }
    entry(&mut tiff, 0xA002, 4, 1, 1920); // PixelXDimension (inline)
    entry(&mut tiff, 0xA003, 4, 1, 1080); // PixelYDimension (inline)
    tiff.extend_from_slice(&0u32.to_le_bytes());
    assert_eq!(tiff.len(), data_off as usize, "sub-IFD layout drifted");
    tiff.extend_from_slice(&dt);
    if let Some(dto) = &dto {
        tiff.extend_from_slice(dto);
    }

    let mut app1 = b"Exif\0\0".to_vec();
    app1.extend_from_slice(&tiff);
    let mut jpeg = vec![0xFF, 0xD8, 0xFF, 0xE1];
    jpeg.extend_from_slice(&((app1.len() + 2) as u16).to_be_bytes());
    jpeg.extend_from_slice(&app1);
    jpeg.extend_from_slice(&[0xFF, 0xD9]);
    jpeg
}

#[test]
fn read_photo_meta_reads_taken_at_from_a_real_jpeg() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("shot.jpg");
    std::fs::write(
        &path,
        exif_jpeg("2023:06:14 10:20:30", Some("2021:03:04 05:06:07")),
    )
    .unwrap();

    // DateTimeOriginal wins over DateTime, and lands in the sortable
    // shape the photo gallery's ORDER BY COALESCE(taken_at, mtime)
    // relies on. Before the fix this whole field came back None.
    assert_eq!(
        read_photo_meta(&path),
        PhotoMeta {
            taken_at: Some("2021-03-04T05:06:07".to_string()),
            width: Some(1920),
            height: Some(1080),
        }
    );

    // No DateTimeOriginal → fall back to IFD0's DateTime.
    let scan = dir.path().join("scan.jpg");
    std::fs::write(&scan, exif_jpeg("2023:06:14 10:20:30", None)).unwrap();
    assert_eq!(
        read_photo_meta(&scan).taken_at,
        Some("2023-06-14T10:20:30".to_string())
    );

    // A file with no EXIF at all still degrades to defaults, not a panic.
    let bare = dir.path().join("bare.jpg");
    std::fs::write(&bare, [0xFF, 0xD8, 0xFF, 0xD9]).unwrap();
    assert_eq!(read_photo_meta(&bare), PhotoMeta::default());
}

/// Pins the trap this bug came from: kamadak-exif holds the raw,
/// spec-conformant colon-separated bytes, but `display_value()` renders
/// datetime tags with dash separators. Reading through `display_value()`
/// is what fed `exif_datetime_to_sortable` a shape it rejected, leaving
/// `taken_at` NULL for every photo. If a future kamadak-exif changes
/// either rendering, this test says so instead of the gallery silently
/// falling back to mtime again.
#[test]
fn exif_display_value_reformats_datetimes_but_raw_ascii_does_not() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("shot.jpg");
    std::fs::write(
        &path,
        exif_jpeg("2023:06:14 10:20:30", Some("2021:03:04 05:06:07")),
    )
    .unwrap();
    let file = std::fs::File::open(&path).unwrap();
    let mut reader = std::io::BufReader::new(file);
    let exif = exif::Reader::new()
        .read_from_container(&mut reader)
        .unwrap();
    let field = exif
        .get_field(exif::Tag::DateTimeOriginal, exif::In::PRIMARY)
        .expect("fixture carries DateTimeOriginal");

    // The rendering that broke it, and the raw bytes that fix it.
    assert_eq!(field.display_value().to_string(), "2021-03-04 05:06:07");
    assert_eq!(
        exif_field_ascii(field),
        Some("2021:03:04 05:06:07".to_string())
    );
    // Numeric values (the dimension tags) yield None, not a panic.
    let dims = exif
        .get_field(exif::Tag::PixelXDimension, exif::In::PRIMARY)
        .expect("fixture carries PixelXDimension");
    assert_eq!(exif_field_ascii(dims), None);
}

#[test]
fn classify_audiobook_prefers_tags_then_parent_dir() {
    let tags = |pairs: &[(&str, &str)]| -> std::collections::BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    };
    let m = classify_audiobook(
        &tags(&[
            ("artist", "Ursula K. Le Guin"),
            ("album", "The Dispossessed"),
        ]),
        "part1",
        Some("SomeDir"),
    );
    assert_eq!(m.author, "Ursula K. Le Guin");
    assert_eq!(m.title, "The Dispossessed");

    // No tags: author falls to the parent dir, title to the stem.
    let m = classify_audiobook(&tags(&[]), "The Left Hand of Darkness", Some("Le Guin"));
    assert_eq!(m.author, "Le Guin");
    assert_eq!(m.title, "The Left Hand of Darkness");

    // Nothing at all: explicit unknowns, never empty strings.
    let m = classify_audiobook(&tags(&[]), "", None);
    assert_eq!(m.author, "Unknown Author");
    assert_eq!(m.title, "Unknown Audiobook");
}

#[tokio::test]
async fn photo_scan_indexes_skips_and_prunes() {
    let db = Db::connect_memory().await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    // Not a real JPEG — EXIF read fails gracefully → NULL meta columns.
    std::fs::write(root.join("a.jpg"), b"not-really-a-jpeg").unwrap();
    std::fs::write(root.join("b.png"), b"fake-png").unwrap();
    std::fs::write(root.join("notes.txt"), b"skipped").unwrap();

    let report = scan_photos_once(&db, std::slice::from_ref(&root), &test_images())
        .await
        .unwrap();
    assert_eq!(report.files_seen, 2);
    assert_eq!(report.files_added, 2);
    assert_eq!(count(&db, "photos").await, 2);

    // Unchanged rescan is a no-op.
    let report = scan_photos_once(&db, std::slice::from_ref(&root), &test_images())
        .await
        .unwrap();
    assert_eq!(report.files_added, 0);
    assert_eq!(report.files_updated, 0);

    // Deleting a file prunes its row (root still healthy).
    std::fs::remove_file(root.join("b.png")).unwrap();
    let report = scan_photos_once(&db, std::slice::from_ref(&root), &test_images())
        .await
        .unwrap();
    assert_eq!(report.files_removed, 1);
    assert_eq!(count(&db, "photos").await, 1);

    // A vanished ROOT must not wipe the catalog.
    drop(dir);
    let report = scan_photos_once(&db, &[root], &test_images())
        .await
        .unwrap();
    assert_eq!(report.files_removed, 0);
    assert_eq!(count(&db, "photos").await, 1);
}

#[test]
fn folder_art_found_case_insensitively() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("Cover.JPG"), b"img").unwrap();
    std::fs::write(dir.path().join("notes.txt"), b"x").unwrap();
    let found = find_folder_art(dir.path()).unwrap();
    assert_eq!(found.file_name().unwrap().to_str().unwrap(), "Cover.JPG");

    let empty = tempfile::tempdir().unwrap();
    assert!(find_folder_art(empty.path()).is_none());
}

#[tokio::test]
async fn music_index_records_folder_art_once() {
    let db = Db::connect_memory().await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let art = dir.path().join("cover.jpg");
    std::fs::write(&art, b"img").unwrap();
    let track = dir.path().join("01 Song.flac");
    std::fs::write(&track, b"audio").unwrap();

    let probe = music_probe(&[("artist", "Ghost"), ("album", "Haunt")], 100);
    let art_dir = tempfile::tempdir().unwrap();
    // A stale row for the id the album will get: setting art drops it.
    sqlx::query("INSERT INTO images (key, blurhash) VALUES ('album/1', 'stale')")
        .execute(&db.pool)
        .await
        .unwrap();
    index_music_file(
        &db,
        track.to_str().unwrap(),
        5,
        "t",
        &probe,
        "01 Song",
        Some((art_dir.path(), &test_images())),
    )
    .await
    .unwrap();

    let stored: Option<String> = sqlx::query_scalar("SELECT art_path FROM albums LIMIT 1")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(stored.as_deref(), art.to_str());
    let stale: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM images")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(stale, 0);
    // No embedded art + already-set art → a rescan never overwrites.
    index_music_file(
        &db,
        track.to_str().unwrap(),
        6,
        "t2",
        &probe,
        "01 Song",
        Some((art_dir.path(), &test_images())),
    )
    .await
    .unwrap();
    let count_art: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM albums WHERE art_path IS NOT NULL")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(count_art, 1);
}

#[test]
fn is_audio_file_recognizes_extensions() {
    assert!(is_audio_file("song.mp3"));
    assert!(is_audio_file("Track 01.FLAC"));
    assert!(is_audio_file("a.m4a"));
    assert!(is_audio_file("b.opus"));
    assert!(!is_audio_file("movie.mkv"));
    assert!(!is_audio_file("cover.jpg"));
    assert!(!is_audio_file("noext"));
    // A trailing suffix means the real extension is not audio.
    assert!(!is_audio_file("song.mp3.part"));
}

#[test]
fn classify_music_prefers_album_artist_and_parses_track_and_year() {
    let tags: std::collections::BTreeMap<String, String> = [
        ("artist", "Track Artist"),
        ("album_artist", "Album Artist"),
        ("album", "Kind of Blue"),
        ("title", "So What"),
        ("track", "1/5"),
        ("date", "1959-08-17"),
    ]
    .iter()
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .collect();
    let meta = classify_music(&tags, "01 - So What");
    assert_eq!(meta.artist, "Album Artist", "album_artist wins over artist");
    assert_eq!(meta.album, "Kind of Blue");
    assert_eq!(meta.title, "So What");
    assert_eq!(meta.track_no, Some(1), "track '1/5' → 1");
    assert_eq!(meta.year, Some(1959), "date '1959-08-17' → 1959");
}

#[test]
fn classify_music_falls_back_to_unknowns_and_stem() {
    // No tags at all → Unknown Artist/Album, title from the filename stem.
    let tags = std::collections::BTreeMap::new();
    let meta = classify_music(&tags, "Untitled Demo");
    assert_eq!(meta.artist, "Unknown Artist");
    assert_eq!(meta.album, "Unknown Album");
    assert_eq!(meta.title, "Untitled Demo");
    assert_eq!(meta.track_no, None);
    assert_eq!(meta.year, None);
    // artist present but blank album_artist → falls through to artist.
    let tags: std::collections::BTreeMap<String, String> =
        [("album_artist", "  "), ("artist", "Real Artist")]
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
    assert_eq!(classify_music(&tags, "x").artist, "Real Artist");
}

#[tokio::test]
async fn music_index_is_idempotent_no_duplicate_artist_album_track() {
    // Rescanning the same file must not duplicate the artist, album, or
    // track — the whole point of the (name)/(artist,title)/(media_file_id)
    // uniqueness. Runs index_music_file directly (no ffprobe needed).
    let db = Db::connect_memory().await.unwrap();
    let probe = music_probe(
        &[
            ("album_artist", "Radiohead"),
            ("album", "OK Computer"),
            ("title", "Airbag"),
            ("track", "1"),
            ("date", "1997"),
        ],
        260,
    );
    for _ in 0..3 {
        index_music_file(
            &db,
            "/music/Radiohead/OK Computer/01 Airbag.flac",
            1,
            "t",
            &probe,
            "01 Airbag",
            None,
        )
        .await
        .unwrap();
    }
    assert_eq!(count(&db, "artists").await, 1);
    assert_eq!(count(&db, "albums").await, 1);
    assert_eq!(count(&db, "tracks").await, 1);
    assert_eq!(count(&db, "media_files").await, 1);

    let (title, track_no, dur): (String, Option<i64>, Option<i64>) =
        sqlx::query_as("SELECT title, track_no, duration_secs FROM tracks LIMIT 1")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(title, "Airbag");
    assert_eq!(track_no, Some(1));
    assert_eq!(dur, Some(260));

    // A second album by the same artist reuses the one artist row.
    let probe2 = music_probe(
        &[
            ("album_artist", "Radiohead"),
            ("album", "In Rainbows"),
            ("title", "15 Step"),
            ("track", "1"),
        ],
        238,
    );
    index_music_file(
        &db,
        "/music/Radiohead/In Rainbows/01 15 Step.flac",
        1,
        "t",
        &probe2,
        "01 15 Step",
        None,
    )
    .await
    .unwrap();
    assert_eq!(count(&db, "artists").await, 1, "same artist, one row");
    assert_eq!(count(&db, "albums").await, 2, "two albums");
    assert_eq!(count(&db, "tracks").await, 2);
}

/// Build a synthetic music library: `n` audio files across two artist/album
/// dirs, cycling `AUDIO_EXTENSIONS`, plus a couple of non-audio decoys.
fn build_music_library(dir: &std::path::Path, n: usize) {
    use std::fs::{File, create_dir_all};
    use std::io::Write;
    let a = dir.join("Artist A").join("Album One");
    let b = dir.join("Artist B").join("Album Two");
    create_dir_all(&a).unwrap();
    create_dir_all(&b).unwrap();
    for i in 0..n {
        let ext = AUDIO_EXTENSIONS[i % AUDIO_EXTENSIONS.len()];
        let target = if i % 2 == 0 { &a } else { &b };
        let mut f = File::create(target.join(format!("{:02} Track.{ext}", i + 1))).unwrap();
        f.write_all(b"audio bytes").unwrap();
    }
    // Decoys the is_audio_file filter must exclude.
    File::create(a.join("cover.jpg")).unwrap();
    File::create(a.join("notes.txt")).unwrap();
}

#[tokio::test]
#[cfg(unix)]
async fn scan_music_once_walks_audio_and_indexes_via_stub() {
    // Drives the real scan_music_once walk end-to-end against a deterministic
    // ffprobe stub (the echoing stub reports a valid probe with no music
    // tags → classify_music falls back to Unknown Artist/Album + stem title).
    let stub_dir = tempfile::tempdir().unwrap();
    let stub = crate::probe::write_echoing_stub_path(stub_dir.path());
    let tmp = tempdir().unwrap();
    build_music_library(tmp.path(), 8);
    let db = Db::connect_memory().await.unwrap();
    let roots = vec![tmp.path().to_path_buf()];

    let report = scan_music_once_with_probe_bin(
        &db,
        &roots,
        std::env::temp_dir().as_path(),
        &test_images(),
        stub.to_str().unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(report.files_seen, 8, "only the 8 audio files are walked");
    assert_eq!(report.files_added, 8, "all 8 probed + indexed");
    assert_eq!(report.tracks, 8);
    assert_eq!(report.errors, 0);
    assert_eq!(count(&db, "tracks").await, 8);
    // No tags → one Unknown Artist / Unknown Album collecting every track.
    assert_eq!(count(&db, "artists").await, 1);
    assert_eq!(count(&db, "albums").await, 1);

    // A second scan is all-skips (unchanged): no new files, no errors.
    let again = scan_music_once_with_probe_bin(
        &db,
        &roots,
        std::env::temp_dir().as_path(),
        &test_images(),
        stub.to_str().unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(again.files_seen, 8);
    assert_eq!(again.files_added, 0, "unchanged files take the skip path");
    assert_eq!(again.tracks, 0);
    assert_eq!(count(&db, "tracks").await, 8, "no duplication on rescan");
}

#[tokio::test]
async fn scan_music_empty_roots_is_noop() {
    let db = Db::connect_memory().await.unwrap();
    let report = scan_music_once(&db, &[], std::env::temp_dir().as_path(), &test_images())
        .await
        .unwrap();
    assert_eq!(report.files_seen, 0);
    assert_eq!(report.files_added, 0);
    assert_eq!(count(&db, "tracks").await, 0);
}

#[tokio::test]
async fn scan_music_prunes_deleted_track_and_sweeps_empty_album_artist() {
    // A track whose file vanished is pruned (cascading the track), and the
    // now-empty album + artist are swept — while a surviving track stays.
    let tmp = tempdir().unwrap();
    let db = Db::connect_memory().await.unwrap();

    // Kept: a real on-disk file seeded with its EXACT stat so the walk takes
    // the probe-free skip path (no dependency on a real ffprobe binary).
    let kept = tmp.path().join("keep.flac");
    std::fs::write(&kept, b"bytes").unwrap();
    let (ksize, kmtime) = file_stat(&kept).unwrap();
    let kp = music_probe(&[("album_artist", "Keeper"), ("album", "Stays")], 100);
    index_music_file(
        &db,
        kept.to_str().unwrap(),
        ksize,
        &kmtime,
        &kp,
        "keep",
        None,
    )
    .await
    .unwrap();

    // Gone: a track pointing at a path that does not exist under the root.
    let gone = tmp.path().join("gone.flac");
    let gp = music_probe(&[("album_artist", "Goner"), ("album", "Vanishes")], 100);
    index_music_file(&db, gone.to_str().unwrap(), 5, "t", &gp, "gone", None)
        .await
        .unwrap();

    assert_eq!(count(&db, "tracks").await, 2);
    assert_eq!(count(&db, "artists").await, 2);

    let roots = vec![tmp.path().to_path_buf()];
    let report = scan_music_once(&db, &roots, std::env::temp_dir().as_path(), &test_images())
        .await
        .unwrap();
    assert_eq!(
        report.files_removed, 1,
        "the deleted track's file is pruned"
    );
    assert_eq!(
        count(&db, "tracks").await,
        1,
        "only the surviving track remains"
    );
    // The Goner artist/album are swept; only Keeper survives.
    assert_eq!(count(&db, "albums").await, 1);
    assert_eq!(count(&db, "artists").await, 1);
    let name: String = sqlx::query_scalar("SELECT name FROM artists LIMIT 1")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(name, "Keeper");
}

#[tokio::test]
async fn scan_music_missing_root_never_prunes() {
    // An unmounted music root enumerates 0 files; it must NOT be read as
    // "every track was deleted" (same guard as the video scan).
    let db = Db::connect_memory().await.unwrap();
    let probe = music_probe(&[("album_artist", "Ghost"), ("album", "Haunt")], 100);
    index_music_file(
        &db,
        "/definitely-not-mounted-eex-music/song.flac",
        5,
        "t",
        &probe,
        "song",
        None,
    )
    .await
    .unwrap();

    let roots = vec![std::path::PathBuf::from(
        "/definitely-not-mounted-eex-music",
    )];
    let report = scan_music_once(&db, &roots, std::env::temp_dir().as_path(), &test_images())
        .await
        .unwrap();
    assert_eq!(report.files_removed, 0, "missing root prunes nothing");
    assert!(
        report.errors >= 1,
        "the skipped root is surfaced as an error"
    );
    assert_eq!(count(&db, "tracks").await, 1, "the track survives");
}
