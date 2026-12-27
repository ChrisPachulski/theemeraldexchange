use super::*;

async fn file_row(db: &Db, path: &std::path::Path) -> i64 {
    sqlx::query(
            "INSERT INTO media_files (path, size_bytes, mtime, audio_tracks_json, subtitle_tracks_json, scanned_at) \
             VALUES (?, 1, 't', '[]', '[]', 't')",
        )
        .bind(path.to_str().unwrap())
        .execute(&db.pool)
        .await
        .unwrap()
        .last_insert_rowid()
}

fn heat() -> TmdbMatch {
    TmdbMatch {
        tmdb_id: 949,
        title: "Heat".into(),
        year: Some(1995),
        imdb_id: None,
        tvdb_id: None,
        overview: None,
        poster_path: None,
        content_rating: None,
    }
}

async fn movie_file(db: &Db) -> Option<i64> {
    sqlx::query_scalar("SELECT file_id FROM movies WHERE tmdb_id = 949")
        .fetch_optional(&db.pool)
        .await
        .unwrap()
}

// 2026-10-16 review item 8: the matched UPDATE never moved file_id, so the
// prune of the old path cascade-deleted the movie and its watch state.
#[tokio::test]
async fn renaming_a_matched_movie_keeps_it() {
    let dir = tempfile::tempdir().unwrap();
    let (old, new) = (
        dir.path().join("Heat.1995.mkv"),
        dir.path().join("Heat (1995).mkv"),
    );
    std::fs::write(&old, b"x").unwrap();
    let db = Db::connect_memory().await.unwrap();
    let f1 = file_row(&db, &old).await;
    upsert_movie(&db, "Heat", Some(1995), f1, "t", Some(&heat()))
        .await
        .unwrap();

    std::fs::rename(&old, &new).unwrap();
    let f2 = file_row(&db, &new).await;
    upsert_movie(&db, "Heat", Some(1995), f2, "t", Some(&heat()))
        .await
        .unwrap();
    prune_missing_files(&db, &[dir.path().to_path_buf()])
        .await
        .unwrap();

    assert_eq!(
        movie_file(&db).await,
        Some(f2),
        "the movie follows its file"
    );
}

// The bound rip of a film is deleted while a second copy no row holds
// stays (a quarantine, or Radarr removing one of two): the cascade took
// the movie row and the GC its watch state, and the copy came back as a
// new row with neither.
#[tokio::test]
async fn a_pruned_movie_file_hands_its_row_to_the_surviving_copy() {
    let root = tempfile::tempdir().unwrap();
    let folder = root.path().join("Heat (1995)");
    std::fs::create_dir_all(&folder).unwrap();
    let gone = folder.join("Heat.1995.2160p.UHD.BluRay.x265-GRP.mkv");
    let copy = folder.join("Heat (1995) Bluray-1080p.mkv");
    let other = folder.join("Heat.1986.1080p.mkv");
    std::fs::write(&copy, b"x").unwrap();
    std::fs::write(&other, b"x").unwrap();
    let db = Db::connect_memory().await.unwrap();
    let f1 = file_row(&db, &gone).await;
    upsert_movie(&db, "Heat", Some(1995), f1, "t", Some(&heat()))
        .await
        .unwrap();
    let f2 = file_row(&db, &copy).await;
    file_row(&db, &other).await;
    let movie: i64 = sqlx::query_scalar("SELECT id FROM movies")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO media_watch_state (sub, media_kind, media_id, watched_at, completed) \
             VALUES ('u', 'movie', ?, 't', 1)",
    )
    .bind(movie)
    .execute(&db.pool)
    .await
    .unwrap();

    let removed = prune_missing_files(&db, &[root.path().to_path_buf()])
        .await
        .unwrap();
    gc_orphan_watch_state(&db).await.unwrap();

    assert_eq!(removed, 1);
    assert_eq!(movie_file(&db).await, Some(f2), "the row follows the copy");
    let kept: Vec<i64> =
        sqlx::query_scalar("SELECT media_id FROM media_watch_state WHERE media_kind = 'movie'")
            .fetch_all(&db.pool)
            .await
            .unwrap();
    assert_eq!(kept, vec![movie], "the watch state stays on the same row");
}

// Radarr replaced or renamed a matched film while TMDB could not answer
// (keyless, or a transient failure): the new file found no movie row by
// TMDB id or file, so a second row was inserted, and the prune of the
// vanished file cascade-deleted the old row and its watch state.
#[tokio::test]
#[cfg(unix)]
async fn a_replaced_movie_file_keeps_its_row_and_watch_state_without_tmdb() {
    let stub_dir = tempfile::tempdir().unwrap();
    let stub = crate::probe::write_echoing_stub_path(stub_dir.path());
    let root = tempfile::tempdir().unwrap();
    let folder = root.path().join("Heat (1995)");
    std::fs::create_dir_all(&folder).unwrap();
    let old = folder.join("Heat.1995.1080p.BluRay.x264-GRP.mkv");
    let new = folder.join("Heat (1995) Bluray-1080p.mkv");
    let db = Db::connect_memory().await.unwrap();
    // The old file is gone from disk; its rows are still there.
    let f1 = file_row(&db, &old).await;
    upsert_movie(&db, "Heat", Some(1995), f1, "t", Some(&heat()))
        .await
        .unwrap();
    let movie: i64 = sqlx::query_scalar("SELECT id FROM movies")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO media_watch_state (sub, media_kind, media_id, watched_at, completed) \
             VALUES ('u', 'movie', ?, 't', 1)",
    )
    .bind(movie)
    .execute(&db.pool)
    .await
    .unwrap();
    std::fs::write(&new, b"x").unwrap();

    let roots = vec![LibraryRoot {
        path: root.path().to_path_buf(),
        kind: crate::filename::RootKind::Movies,
    }];
    let report = scan_once_with_probe_bin(
        &db,
        &roots,
        &crate::tmdb::TmdbClient::new(None),
        stub.to_str().unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(
        (report.files_added, report.files_removed, report.errors),
        (1, 1, 0)
    );
    let rows: Vec<(i64, Option<i64>, String)> = sqlx::query_as(
        "SELECT v.id, v.tmdb_id, f.path FROM movies v JOIN media_files f ON f.id = v.file_id",
    )
    .fetch_all(&db.pool)
    .await
    .unwrap();
    assert_eq!(
        rows,
        vec![(movie, Some(949), new.to_str().unwrap().to_string())]
    );
    let watched: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM media_watch_state")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(watched, 1, "the watch state stays with the movie");
}

// The scan log's tmdb_requests is how a steady scan's zero is checked on
// prod: it must count what the client actually sent.
#[tokio::test]
#[cfg(unix)]
async fn the_scan_report_counts_every_tmdb_request_it_made() {
    let stub_dir = tempfile::tempdir().unwrap();
    let probe = crate::probe::write_echoing_stub_path(stub_dir.path());
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("Ronin (1998).mkv"), b"x").unwrap();
    std::fs::write(root.path().join("Heat (1995).mkv"), b"x").unwrap();
    let tmdb_stub = crate::tmdb::stub::StubServer::start(|path| {
        if path.contains("/search/movie") {
            (200, r#"{"results":[]}"#.to_string())
        } else {
            (404, "{}".to_string())
        }
    });
    let tmdb = TmdbClient::with_base(Some("k".into()), tmdb_stub.base.clone());
    let db = Db::connect_memory().await.unwrap();
    let roots = vec![LibraryRoot {
        path: root.path().to_path_buf(),
        kind: crate::filename::RootKind::Movies,
    }];
    let report = scan_once_with_probe_bin(&db, &roots, &tmdb, probe.to_str().unwrap())
        .await
        .unwrap();
    assert!(report.tmdb_searches > 0, "{report:?}");
    assert_eq!(report.tmdb_requests, tmdb_stub.total_hits());
    assert_eq!(
        report.tmdb_searches,
        tmdb_stub.hit_count_containing("/search/")
    );
    // A second scan of the unchanged library is counted on its own.
    let before = tmdb_stub.total_hits();
    let again = scan_once_with_probe_bin(&db, &roots, &tmdb, probe.to_str().unwrap())
        .await
        .unwrap();
    assert_eq!(again.tmdb_requests, tmdb_stub.total_hits() - before);
}

// A different film that left the same folder is not a replacement.
#[tokio::test]
#[cfg(unix)]
async fn another_film_in_the_folder_does_not_take_a_vanished_movie_row() {
    let stub_dir = tempfile::tempdir().unwrap();
    let stub = crate::probe::write_echoing_stub_path(stub_dir.path());
    let root = tempfile::tempdir().unwrap();
    let old = root.path().join("Heat (1995).mkv");
    let new = root.path().join("Ronin (1998).mkv");
    let db = Db::connect_memory().await.unwrap();
    let f1 = file_row(&db, &old).await;
    upsert_movie(&db, "Heat", Some(1995), f1, "t", Some(&heat()))
        .await
        .unwrap();
    std::fs::write(&new, b"x").unwrap();

    let roots = vec![LibraryRoot {
        path: root.path().to_path_buf(),
        kind: crate::filename::RootKind::Movies,
    }];
    let tmdb = crate::tmdb::TmdbClient::new(None);
    scan_once_with_probe_bin(&db, &roots, &tmdb, stub.to_str().unwrap())
        .await
        .unwrap();
    let rows: Vec<(Option<i64>, String)> =
        sqlx::query_as("SELECT v.tmdb_id, v.title FROM movies v")
            .fetch_all(&db.pool)
            .await
            .unwrap();
    assert_eq!(rows, vec![(None, "Ronin".to_string())]);
}

#[tokio::test]
async fn a_keyless_follow_keeps_the_tmdb_title() {
    let dir = tempfile::tempdir().unwrap();
    let (old, new) = (
        dir.path().join("Heat.1995.mkv"),
        dir.path().join("Heat (1995) Remux-1080p.mkv"),
    );
    let db = Db::connect_memory().await.unwrap();
    let f1 = file_row(&db, &old).await;
    upsert_movie(&db, "Heat", Some(1995), f1, "t", Some(&heat()))
        .await
        .unwrap();
    std::fs::write(&new, b"x").unwrap();
    let f2 = file_row(&db, &new).await;
    upsert_movie(&db, "heat", Some(1995), f2, "t", None)
        .await
        .unwrap();

    let row: (String, Option<i64>, Option<i64>, i64) =
        sqlx::query_as("SELECT title, year, tmdb_id, file_id FROM movies")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(row, ("Heat".to_string(), Some(1995), Some(949), f2));
}

#[tokio::test]
async fn a_second_rip_does_not_steal_the_movie() {
    let dir = tempfile::tempdir().unwrap();
    let (hd, uhd) = (
        dir.path().join("Heat.1080p.mkv"),
        dir.path().join("Heat.2160p.mkv"),
    );
    std::fs::write(&hd, b"x").unwrap();
    std::fs::write(&uhd, b"x").unwrap();
    let db = Db::connect_memory().await.unwrap();
    let f1 = file_row(&db, &hd).await;
    let f2 = file_row(&db, &uhd).await;
    upsert_movie(&db, "Heat", Some(1995), f1, "t", Some(&heat()))
        .await
        .unwrap();
    upsert_movie(&db, "Heat", Some(1995), f2, "t", Some(&heat()))
        .await
        .unwrap();
    assert_eq!(movie_file(&db).await, Some(f1));
}
