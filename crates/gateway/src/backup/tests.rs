use std::fs;

use chrono::TimeZone;
use serde_json::{Value, json};

use super::*;
use crate::stores::{Kind, Policy, Signal};
use crate::testutil::{self, ADMIN, BOB};

fn names(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    v.sort();
    v
}

fn at(day: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 10, day, 3, 30, 0).unwrap()
}

async fn open(dir: &tempfile::TempDir, keep: &str) -> AppState {
    let mut config = testutil::config(&[("DB_BACKUP_KEEP", keep)]);
    let path = |name: &str| dir.path().join(name).to_str().unwrap().to_owned();
    config.auth.server_db_path = path("server.db");
    config.auth.iptv_service_url = "http://127.0.0.1:9".into();
    config.media_db_path = path("media.db");
    config.recommender_db_path = path("exchange.db");
    config.db_backup_dir = path("backups");
    config.usage_log_path = path("usage.jsonl");
    config.user_policies_path = path("user-policies.json");
    config.user_watchlist_path = path("user-watchlist.json");
    config.user_feedback_path = path("user-feedback.json");
    config.rejections_path = path("rejections.json");
    let pool = auth::db::open(&config.auth.server_db_path).await.unwrap();
    AppState::new(pool, config)
}

async fn state(dir: &tempfile::TempDir, keep: &str) -> AppState {
    let st = open(dir, keep).await;
    prepare(&st).await.unwrap();
    testutil::mark_claimed(&st.auth.pool).await;
    st
}

async fn stamp(st: &AppState) -> Option<(String, String)> {
    sqlx::query_as("SELECT value, ts FROM server_state WHERE key = 'last_backup_at'")
        .fetch_optional(&st.auth.pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn prunes_only_complete_sets_and_skips_absent_sidecars() {
    let dir = tempfile::tempdir().unwrap();
    let st = state(&dir, "2").await;
    let root = dir.path().join("backups");
    std::fs::create_dir_all(&root).unwrap();
    for name in [
        "media-pre-plex-watch.db",
        "iptv-keep.db",
        "server-legacy.db",
    ] {
        std::fs::write(root.join(name), b"other backup").unwrap();
    }
    for day in 1..=4 {
        run(&st, at(day)).await.unwrap();
    }
    assert_eq!(
        names(&root),
        [
            "gateway-2026-10-03T03-30-00-000Z",
            "gateway-2026-10-04T03-30-00-000Z",
            "iptv-keep.db",
            "media-pre-plex-watch.db",
            "server-legacy.db",
        ]
    );
    let ts = "2026-10-04T03:30:00.000Z".to_owned();
    assert_eq!(stamp(&st).await, Some((ts.clone(), ts)));
    assert_eq!(
        names(&root.join(generation::name(at(4)))),
        [
            "gateway-v1.json",
            "rejections.json",
            "server.db",
            "user-feedback.json",
            "user-policies.json",
            "user-watchlist.json",
        ]
    );
}

#[tokio::test]
async fn failed_media_snapshot_is_not_published_stamped_or_pruned() {
    let dir = tempfile::tempdir().unwrap();
    let st = state(&dir, "1").await;
    let path = dir.path().join("media.db");
    std::fs::write(&path, b"not a database").unwrap();
    assert!(run(&st, at(1)).await.is_err());
    assert_eq!(stamp(&st).await, None);
    assert!(names(Path::new(&st.config.db_backup_dir)).is_empty());
}

#[tokio::test]
async fn two_members_paired_device_filters_and_resume_survive_an_empty_directory_restore() {
    use auth::device_tokens::{MintInput, mint};
    use media_core::db::Db;

    let dir = tempfile::tempdir().unwrap();
    let st = state(&dir, "1").await;
    fs::write(dir.path().join("secrets.env"), "DO_NOT_COPY=fixture").unwrap();
    let server_id = auth::ensure_server_id(&st.auth.pool).await.unwrap();
    let adult_cookie = testutil::member(&st, ADMIN, "adult", "admin").await;
    testutil::add_member(&st, BOB, "child", "user").await;
    let token = mint(
        &st.auth.pool,
        st.auth.device_keys.as_ref().unwrap(),
        &MintInput {
            sub: BOB,
            role: auth::Role::User,
            admin_allowed: false,
            auth_mode: auth::AuthMode::Google,
            device_id: "01ARZ3NDEKTSV4RRFFQ69G5FAV",
            device_platform: "tvos",
            device_name: "TV",
            username: Some("child"),
            server_id: &server_id,
        },
    )
    .await
    .unwrap();
    let restricted = json!({
        "kid": true, "maxContentRating": "G",
        "allowedSections": {"live": false,"downloads": false,"arr": false},
        "filters": {"language": {"action": "mute", "minLevel": 2}}
    });
    st.stores
        .policies
        .set(BOB, crate::routes::parse_policy(&restricted).unwrap())
        .await
        .unwrap();
    st.stores
        .watchlist
        .upsert(BOB, Kind::Movie, 88, "Saved", None)
        .await
        .unwrap();
    st.stores
        .watchlist
        .upsert(ADMIN, Kind::Tv, 17, "Adult list", None)
        .await
        .unwrap();
    st.stores
        .feedback
        .set(BOB, Kind::Movie, 5, "Veto", Some(Signal::Dislike))
        .await
        .unwrap();
    st.stores
        .rejections
        .add(Kind::Movie, 5, "Veto")
        .await
        .unwrap();

    let media = Db::connect(&st.config.media_db_path).await.unwrap();
    sqlx::query("INSERT INTO media_watch_state (sub, media_kind, media_id, position_secs, watched_at) VALUES (?, 'movie', 42, 378, datetime('now'))")
        .bind(BOB).execute(&media.pool).await.unwrap();
    let mut rec = SqliteConnectOptions::new()
        .filename(&st.config.recommender_db_path)
        .create_if_missing(true)
        .journal_mode(SqliteJournalMode::Wal)
        .connect()
        .await
        .unwrap();
    sqlx::query("CREATE TABLE user_feedback (sub TEXT, tmdb_id INTEGER)")
        .execute(&mut rec)
        .await
        .unwrap();
    sqlx::query("INSERT INTO user_feedback VALUES (?, 5)")
        .bind(BOB)
        .execute(&mut rec)
        .await
        .unwrap();

    let (set, stamped) = run(&st, at(18)).await.unwrap();
    assert_eq!(stamped, "2026-10-18T03:30:00.000Z");
    assert_eq!(stamp(&st).await, Some((stamped.clone(), stamped)));
    assert_eq!(
        names(&set),
        [
            "exchange.db",
            "gateway-v1.json",
            "media.db",
            "rejections.json",
            "server.db",
            "user-feedback.json",
            "user-policies.json",
            "user-watchlist.json"
        ]
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&set).unwrap().permissions().mode() & 0o777,
            0o700
        );
        for file in fs::read_dir(&set).unwrap() {
            assert_eq!(
                file.unwrap().metadata().unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
    }
    for file in generation::JSON {
        assert_eq!(
            fs::read(set.join(file)).unwrap(),
            fs::read(dir.path().join(file)).unwrap()
        );
    }
    // Neither later live mutations nor a wrong-generation file can bleed through.
    st.stores
        .policies
        .set(BOB, Policy::default())
        .await
        .unwrap();

    let target = tempfile::tempdir().unwrap();
    for path in names(&set) {
        if path != MANIFEST {
            fs::copy(set.join(&path), target.path().join(path)).unwrap();
        }
    }
    let restored = open(&target, "1").await;
    prepare(&restored).await.unwrap();
    assert_eq!(
        auth::ensure_server_id(&restored.auth.pool).await.unwrap(),
        server_id
    );
    let app = crate::router(restored.clone());
    let child_get = |path: &'static str| {
        let mut req = testutil::get_req(path);
        req.headers_mut()
            .insert("authorization", format!("Bearer {token}").parse().unwrap());
        testutil::send(&app, req)
    };
    let policy = child_get("/api/policy").await;
    assert_eq!(policy.status, 200, "{}", policy.body);
    assert_eq!(
        serde_json::from_str::<Value>(&policy.body).unwrap(),
        restricted
    );
    let blocked = child_get("/api/iptv/categories").await;
    assert_eq!(blocked.status, 403, "{}", blocked.body);
    assert_eq!(
        serde_json::from_str::<Value>(&blocked.body).unwrap()["error"],
        "section_blocked"
    );
    let child_list = child_get("/api/watchlist").await;
    assert_eq!(
        serde_json::from_str::<Value>(&child_list.body).unwrap()["items"][0]["id"],
        88
    );
    let adult = testutil::send(
        &app,
        testutil::json_req("GET", "/api/watchlist", Some(&adult_cookie), None),
    )
    .await;
    assert_eq!(
        serde_json::from_str::<Value>(&adult.body).unwrap()["items"][0]["id"],
        17
    );
    assert_eq!(
        restored
            .stores
            .feedback
            .user(BOB)
            .await
            .unwrap()
            .movie
            .disliked[0]
            .id,
        5
    );
    assert!(
        restored
            .stores
            .rejections
            .ids(Kind::Movie)
            .await
            .unwrap()
            .contains(&5)
    );

    let media = Db::connect(&restored.config.media_db_path).await.unwrap();
    let position: i64 = sqlx::query_scalar(
        "SELECT position_secs FROM media_watch_state WHERE sub = ? AND media_id = 42",
    )
    .bind(BOB)
    .fetch_one(&media.pool)
    .await
    .unwrap();
    assert_eq!(position, 378);
    let mut conn = SqliteConnectOptions::new()
        .filename(&restored.config.recommender_db_path)
        .read_only(true)
        .connect()
        .await
        .unwrap();
    let row: String = sqlx::query_scalar("SELECT sub FROM user_feedback WHERE tmdb_id = 5")
        .fetch_one(&mut conn)
        .await
        .unwrap();
    assert_eq!(row, BOB);

    // A legitimate edit after a verified restore must survive the next boot.
    restored
        .stores
        .watchlist
        .remove(BOB, Kind::Movie, 88)
        .await
        .unwrap();
    restored.auth.pool.close().await;
    let next = open(&target, "1").await;
    prepare(&next).await.unwrap();
    assert!(
        next.stores
            .watchlist
            .user(BOB)
            .await
            .unwrap()
            .movie
            .is_empty()
    );
}

#[tokio::test]
async fn recovery_rejects_a_freshly_created_or_wrong_generation_sidecar() {
    let source = tempfile::tempdir().unwrap();
    let st = state(&source, "2").await;
    let create = async |path: &std::path::Path| {
        let db = media_core::db::Db::connect(path.to_str().unwrap())
            .await
            .unwrap();
        db.pool.close().await;
    };
    create(std::path::Path::new(&st.config.media_db_path)).await;
    let (first, _) = run(&st, at(1)).await.unwrap();
    let (next, _) = run(&st, at(2)).await.unwrap();
    let target = tempfile::tempdir().unwrap();
    for file in names(&next) {
        if file != "media.db" {
            fs::copy(next.join(&file), target.path().join(file)).unwrap();
        }
    }
    let restored = open(&target, "1").await;
    // A sidecar can start before the gateway, creating an empty database.
    let media = target.path().join("media.db");
    create(&media).await;
    assert!(
        prepare(&restored).await.is_err(),
        "fresh DB accepted as a restore"
    );
    fs::copy(first.join("media.db"), &media).unwrap();
    assert!(
        prepare(&restored).await.is_err(),
        "mixed generations accepted"
    );
    fs::copy(next.join("media.db"), &media).unwrap();
    prepare(&restored).await.unwrap();
    // Re-snapshotting a restored database must replace its old marker.
    let (third, _) = run(&restored, at(3)).await.unwrap();
    assert!(third.join("media.db").is_file());
}

#[tokio::test]
async fn partial_restore_never_materializes_empty_files_or_accepts_mixed_generations() {
    let dir = tempfile::tempdir().unwrap();
    let st = state(&dir, "1").await;
    testutil::add_member(&st, BOB, "child", "user").await;
    st.stores
        .policies
        .set(
            BOB,
            Policy {
                kid: true,
                ..Policy::default()
            },
        )
        .await
        .unwrap();
    let (set, _) = run(&st, at(1)).await.unwrap();
    let target = tempfile::tempdir().unwrap();
    let copy = |name: &str| fs::copy(set.join(name), target.path().join(name)).unwrap();
    copy("server.db");
    let restored = open(&target, "1").await;
    assert!(prepare(&restored).await.is_err());
    for name in generation::JSON {
        assert!(!target.path().join(name).exists());
        copy(name);
    }
    for name in generation::JSON {
        let path = target.path().join(name);
        fs::remove_file(&path).unwrap();
        assert!(prepare(&restored).await.is_err(), "missing {name}");
        assert!(!path.exists());
        fs::write(&path, b"{} ").unwrap();
        assert!(prepare(&restored).await.is_err(), "wrong {name}");
        copy(name);
    }
    prepare(&restored).await.unwrap();
    fs::remove_file(&restored.config.user_policies_path).unwrap();
    assert!(
        restored.stores.policies.policy(BOB).await.is_err(),
        "a cold read must fail closed"
    );
    assert!(prepare(&restored).await.is_err());
}

#[tokio::test]
async fn corrupt_or_missing_policy_after_success_preserves_last_good_set_and_stamp() {
    let dir = tempfile::tempdir().unwrap();
    let st = state(&dir, "1").await;
    st.stores
        .policies
        .set(
            BOB,
            Policy {
                kid: true,
                ..Policy::default()
            },
        )
        .await
        .unwrap();
    let (set, _) = run(&st, at(1)).await.unwrap();
    let expected = stamp(&st).await;
    let path = &st.config.user_policies_path;
    let good = fs::read(path).unwrap();
    for bad in [
        Some("{"),
        Some(r#"{"member":{"kid":"oops"}}"#),
        Some("{}"),
        None,
    ] {
        if let Some(bad) = bad {
            fs::write(path, bad).unwrap();
        } else {
            fs::remove_file(path).unwrap();
        }
        assert!(run(&st, at(2)).await.is_err());
        assert_eq!(stamp(&st).await, expected);
        assert_eq!(
            names(Path::new(&st.config.db_backup_dir)),
            [generation::name(at(1))]
        );
        assert_eq!(fs::read(set.join("user-policies.json")).unwrap(), good);
    }
}

#[tokio::test]
async fn legacy_members_without_a_policy_get_a_one_time_warning_and_an_explicit_empty_store() {
    let dir = tempfile::tempdir().unwrap();
    let st = open(&dir, "2").await;
    testutil::add_member(&st, BOB, "member", "user").await;
    testutil::capture_logs();
    prepare(&st).await.unwrap();
    assert!(testutil::logs().contains("legacy server.db has members"));
    assert_eq!(
        st.stores.policies.policy(BOB).await.unwrap(),
        Policy::default()
    );
    assert_eq!(fs::read(&st.config.user_policies_path).unwrap(), b"{}\n");
    fs::remove_file(&st.config.user_policies_path).unwrap();
    assert!(prepare(&st).await.is_err());
}

#[tokio::test]
async fn retention_never_removes_unrelated_files_or_counts_an_incomplete_set() {
    let dir = tempfile::tempdir().unwrap();
    let st = state(&dir, "1").await;
    let (prior, _) = run(&st, at(1)).await.unwrap();
    fs::write(prior.join("operator-notes"), b"keep").unwrap();
    let (next, _) = run(&st, at(2)).await.unwrap();
    let newer = next.with_file_name(generation::name(at(3)));
    fs::create_dir(&newer).unwrap();
    for file in ["server.db", MANIFEST] {
        fs::copy(next.join(file), newer.join(file)).unwrap();
    }
    generation::prune(next.parent().unwrap(), 1, at(4)).unwrap();
    assert!(next.join("user-policies.json").exists());
    assert_eq!(fs::read(prior.join("operator-notes")).unwrap(), b"keep");
    assert!(newer.join("server.db").is_file());
}

#[tokio::test]
async fn damaged_staging_copy_and_same_timestamp_collision_cannot_replace_a_good_set() {
    let dir = tempfile::tempdir().unwrap();
    let st = state(&dir, "1").await;
    let (set, _) = run(&st, at(1)).await.unwrap();
    let expected = stamp(&st).await;
    assert!(run(&st, at(1)).await.is_err());
    let root = set.parent().unwrap();
    let temp = Staging::create(root).unwrap();
    stage(&st, &temp.0, at(2)).await.unwrap();
    assert!(!root.join(generation::name(at(2))).exists());
    fs::write(temp.0.join("user-policies.json"), b"{} ").unwrap();
    assert!(temp.publish(&root.join(generation::name(at(2)))).is_err());
    assert_eq!(names(root), [generation::name(at(1))]);
    assert_eq!(stamp(&st).await, expected);
}

#[tokio::test]
async fn missing_previously_backed_up_database_prevents_rotation() {
    let dir = tempfile::tempdir().unwrap();
    let st = state(&dir, "1").await;
    let path = &st.config.media_db_path;
    let mut conn = SqliteConnectOptions::new()
        .filename(path)
        .create_if_missing(true)
        .connect()
        .await
        .unwrap();
    sqlx::query("CREATE TABLE media_watch_state (sub TEXT)")
        .execute(&mut conn)
        .await
        .unwrap();
    conn.close().await.unwrap();
    let (first, _) = run(&st, at(1)).await.unwrap();
    let expected = stamp(&st).await;
    fs::rename(path, dir.path().join("offline.db")).unwrap();
    assert!(run(&st, at(2)).await.is_err());
    assert_eq!(names(first.parent().unwrap()), [generation::name(at(1))]);
    assert_eq!(stamp(&st).await, expected);
}

#[tokio::test]
async fn a_snapshot_waits_for_both_halves_of_a_feedback_change() {
    let dir = tempfile::tempdir().unwrap();
    let st = state(&dir, "1").await;
    // Model the gap inside routes::locked, after the veto but before the
    // member's signal. The backup must not capture the half-written change.
    let mutation = st.stores.feedback_writes.read().await;
    st.stores
        .rejections
        .add(Kind::Movie, 12, "Title")
        .await
        .unwrap();
    let capture = st.stores.snapshot(false, std::future::ready(Ok(())));
    tokio::pin!(capture);
    // Poll the snapshot once. A queued writer must also hold back later
    // transactions, without taking either store away from the active one.
    tokio::select! {
        biased;
        _ = &mut capture => panic!("snapshot finished during an active transaction"),
        _ = std::future::ready(()) => {}
    }
    assert!(st.stores.feedback_writes.try_read().is_err());
    st.stores
        .feedback
        .set(BOB, Kind::Movie, 12, "Title", Some(Signal::Dislike))
        .await
        .unwrap();
    drop(mutation);
    let (_, images) = capture.await.unwrap();
    let veto: Value = serde_json::from_slice(&images["rejections.json"]).unwrap();
    let signal: Value = serde_json::from_slice(&images["user-feedback.json"]).unwrap();
    assert_eq!(veto["movie"][0]["id"], 12);
    assert_eq!(signal[BOB]["movie"]["disliked"][0]["id"], 12);
}
