use super::*;
use crate::tmdb::stub::StubServer;

fn fixture() -> serde_json::Value {
    serde_json::from_str(include_str!("../../tests/fixtures/tmdb-split-shows.json"))
        .expect("split-show fixture parses")
}

/// A TMDB stub answering from the fixture: details, search, episodes; 404
/// for anything the fixture lacks.
fn tmdb_stub() -> StubServer {
    let fx = fixture();
    StubServer::start(move |raw| {
        let path = raw.split('?').next().unwrap_or(raw);
        let path = path.strip_prefix("/3").unwrap_or(path);
        let hit = if path == "/search/tv" {
            let name = if raw.contains("Bake") {
                "The Great British Bake Off"
            } else {
                "Doctor Who"
            };
            fx["search"].get(name).cloned()
        } else if let Some(rest) = path.strip_prefix("/tv/") {
            let parts: Vec<&str> = rest.split('/').collect();
            match parts.as_slice() {
                [id] => fx["details"].get(*id).cloned(),
                [id, "season", s, "episode", e] => {
                    fx["episodes"].get(format!("{id}/{s}/{e}")).cloned()
                }
                _ => None,
            }
        } else {
            None
        };
        match hit {
            Some(v) => (200, v.to_string()),
            None => (404, "{}".to_string()),
        }
    })
}

async fn seed_show(db: &Db, title: &str, tmdb_id: i64, tvdb_id: Option<i64>) -> i64 {
    let matched = TmdbMatch {
        tmdb_id,
        title: title.into(),
        year: None,
        overview: None,
        poster_path: None,
        imdb_id: None,
        tvdb_id,
        content_rating: None,
    };
    upsert_show(db, title, "t", Some(&matched)).await.unwrap()
}

async fn seed_episode(db: &Db, show_id: i64, season: i64, episode: i64, title: Option<&str>) {
    let path = format!("/lib/{show_id}/S{season:02}E{episode:02}.mkv");
    sqlx::query(
        "INSERT INTO media_files \
             (path, size_bytes, mtime, container, duration_secs, video_codec, \
              video_height, video_profile, hdr_format, audio_tracks_json, \
              subtitle_tracks_json, scanned_at) \
             VALUES (?, 1, 't', 'mkv', 1, 'h264', 1080, NULL, NULL, '[]', '[]', 't')",
    )
    .bind(&path)
    .execute(&db.pool)
    .await
    .unwrap();
    let file_id: i64 = sqlx::query_scalar("SELECT id FROM media_files WHERE path = ?")
        .bind(&path)
        .fetch_one(&db.pool)
        .await
        .unwrap();
    let ep = title.map(|t| TmdbEpisode {
        title: Some(t.into()),
        air_date: None,
    });
    upsert_episode(db, show_id, season, episode, file_id, ep.as_ref())
        .await
        .unwrap();
}

async fn episode_row(
    db: &Db,
    show_id: i64,
    season: i64,
    episode: i64,
) -> (Option<String>, Option<String>, i64) {
    sqlx::query_as(
        "SELECT title, air_date, tmdb_lookup_attempts FROM episodes \
             WHERE show_id = ? AND season = ? AND episode = ?",
    )
    .bind(show_id)
    .bind(season)
    .bind(episode)
    .fetch_one(&db.pool)
    .await
    .unwrap()
}

async fn split_state(db: &Db, show_id: i64) -> (Option<String>, Option<String>) {
    sqlx::query_as("SELECT tmdb_split_key, tmdb_split_chain FROM shows WHERE id = ?")
        .bind(show_id)
        .fetch_one(&db.pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn bake_off_is_re_enriched_through_the_bbc_and_channel_4_chain() {
    // Production state of show 181: matched 87012 (Channel 4), no TVDB id,
    // S1E2 titled from 87012 S1E2, S11+ untitled after 5 failed lookups.
    let db = Db::connect_memory().await.unwrap();
    let show = seed_show(&db, "The Great British Bake Off", 87012, None).await;
    seed_episode(&db, show, 1, 2, Some("Biscuit Week")).await;
    seed_episode(&db, show, 7, 10, Some("wrong")).await;
    seed_episode(&db, show, 11, 1, None).await;
    seed_episode(&db, show, 17, 9, None).await;
    sqlx::query("UPDATE episodes SET tmdb_lookup_attempts = 5 WHERE season = 11")
        .execute(&db.pool)
        .await
        .unwrap();
    let stub = tmdb_stub();
    let tmdb = TmdbClient::with_base(Some("k".into()), stub.base.clone());

    let report = reconcile_split_shows(&db, &tmdb).await.unwrap();
    assert_eq!(
        report,
        SplitReconcileReport {
            checked: 1,
            rechained: 1,
            episodes: 4,
            transient: 0
        }
    );
    // UK series 1 episode 2 is the BBC entry's, not Channel 4's.
    assert_eq!(
        episode_row(&db, show, 1, 2).await,
        (Some("Biscuits Week".into()), Some("2010-08-24".into()), 0)
    );
    assert_eq!(
        episode_row(&db, show, 7, 10).await,
        (Some("The Final".into()), Some("2016-10-26".into()), 0)
    );
    // UK series 11 = Channel 4 season 4; its negcache is cleared.
    assert_eq!(
        episode_row(&db, show, 11, 1).await,
        (Some("Cake Week".into()), Some("2020-09-22".into()), 0)
    );
    // Not in the fixture (404): stays untitled and is negcached.
    let (title, _, attempts) = episode_row(&db, show, 17, 9).await;
    assert_eq!((title, attempts), (None, 1));
    assert!(stub.hit_count_containing("/tv/87012/season/10/episode/9") == 1);
    let (key, chain) = split_state(&db, show).await;
    assert_eq!(key.as_deref(), Some("87012:17"));
    assert_eq!(
        chain.as_deref(),
        Some(
            r#"{"links":[{"tmdb_id":34549,"first_season":1},{"tmdb_id":87012,"first_season":8}]}"#
        )
    );

    // Steady state: the next pass issues zero TMDB requests.
    let before = stub.total_hits();
    let again = reconcile_split_shows(&db, &tmdb).await.unwrap();
    assert_eq!(again, SplitReconcileReport::default());
    assert_eq!(stub.total_hits(), before);

    // Per-file lookups go through the stored chain: local S8E2 is 87012
    // S1E2 and local S3E1 is 34549 S3E1.
    assert_eq!(
        episode_target(&db, show, 87012, 8, 2).await.unwrap(),
        (87012, 1, 2)
    );
    assert_eq!(
        episode_target(&db, show, 87012, 3, 1).await.unwrap(),
        (34549, 3, 1)
    );
    // Specials keep the matched entry's numbering.
    assert_eq!(
        episode_target(&db, show, 87012, 0, 1).await.unwrap(),
        (87012, 0, 1)
    );
    // A chain stored for another match is ignored.
    assert_eq!(
        episode_target(&db, show, 999, 3, 1).await.unwrap(),
        (999, 3, 1)
    );
}

#[tokio::test]
async fn doctor_who_inside_its_tmdb_entry_is_left_alone() {
    // Control: seasons 1-13 fit TMDB 57243's 13. One details request, no
    // search, no episode lookups, titles untouched, decision stored.
    let db = Db::connect_memory().await.unwrap();
    let show = seed_show(&db, "Doctor Who", 57243, Some(78804)).await;
    seed_episode(&db, show, 13, 1, Some("The Halloween Apocalypse")).await;
    let stub = tmdb_stub();
    let tmdb = TmdbClient::with_base(Some("k".into()), stub.base.clone());

    let report = reconcile_split_shows(&db, &tmdb).await.unwrap();
    assert_eq!(
        report,
        SplitReconcileReport {
            checked: 1,
            ..Default::default()
        }
    );
    assert_eq!(stub.hits().len(), 1, "only /tv/57243: {:?}", stub.hits());
    assert!(stub.hits()[0].starts_with("/3/tv/57243?"));
    assert_eq!(
        episode_row(&db, show, 13, 1).await.0.as_deref(),
        Some("The Halloween Apocalypse")
    );
    assert_eq!(
        split_state(&db, show).await,
        (Some("57243:13".into()), None)
    );
    assert_eq!(
        episode_target(&db, show, 57243, 13, 1).await.unwrap(),
        (57243, 13, 1)
    );
}

#[tokio::test]
async fn a_transient_failure_stores_nothing_and_retries_next_pass() {
    let db = Db::connect_memory().await.unwrap();
    let show = seed_show(&db, "The Great British Bake Off", 87012, None).await;
    seed_episode(&db, show, 11, 1, None).await;
    let stub = StubServer::start(|_| (503, "{}".to_string()));
    let tmdb = TmdbClient::with_base(Some("k".into()), stub.base.clone());

    let report = reconcile_split_shows(&db, &tmdb).await.unwrap();
    assert_eq!(report.transient, 1);
    assert_eq!(split_state(&db, show).await, (None, None));
    assert_eq!(episode_row(&db, show, 11, 1).await.2, 0);
}

#[tokio::test]
async fn keyless_pass_is_a_no_op() {
    let db = Db::connect_memory().await.unwrap();
    let show = seed_show(&db, "The Great British Bake Off", 87012, None).await;
    seed_episode(&db, show, 11, 1, None).await;
    let report = reconcile_split_shows(&db, &TmdbClient::new(None))
        .await
        .unwrap();
    assert_eq!(report, SplitReconcileReport::default());
    assert_eq!(split_state(&db, show).await, (None, None));
}
