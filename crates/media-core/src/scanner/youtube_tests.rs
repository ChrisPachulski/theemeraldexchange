use super::*;

#[test]
fn classify_youtube_prefers_info_json_then_file_name() {
    let info = serde_json::json!({
        "title": "Homeopathy Explained",
        "upload_date": "20180222",
        "description": "Gentle healing or reckless fraud?",
        "duration": 612.4
    });
    let stem = "s2018.e022201 - Homeopathy Explained – Gentle Healing";
    assert_eq!(
        classify_youtube(Some(&info), stem),
        YoutubeMeta {
            title: "Homeopathy Explained".into(),
            upload_date: Some("2018-02-22".into()),
            description: Some("Gentle healing or reckless fraud?".into()),
            duration_secs: Some(612),
        }
    );
    // No sidecar: date and title come from ytdl-sub's file name.
    let meta = classify_youtube(None, stem);
    assert_eq!(meta.title, "Homeopathy Explained – Gentle Healing");
    assert_eq!(meta.upload_date.as_deref(), Some("2018-02-22"));
    assert_eq!(meta.duration_secs, None);
    // A name without ytdl-sub's code keeps the whole stem and no date.
    let plain = classify_youtube(None, "Some Upload");
    assert_eq!(plain.title, "Some Upload");
    assert_eq!(plain.upload_date, None);
    assert_eq!(
        ytdl_sub_date("s2018.e139901"),
        None,
        "month 13 is not a date"
    );
}

#[tokio::test]
#[cfg(unix)]
async fn youtube_scan_indexes_channels_skips_loose_files_and_prunes() {
    let stub_dir = tempfile::tempdir().unwrap();
    let stub = crate::probe::write_echoing_stub_path(stub_dir.path());
    let tmp = tempfile::tempdir().unwrap();
    let season = tmp.path().join("Kurzgesagt").join("Season 2018");
    std::fs::create_dir_all(&season).unwrap();
    let video = season.join("s2018.e022201 - Homeopathy Explained.mp4");
    std::fs::write(&video, b"video").unwrap();
    std::fs::write(
        season.join("s2018.e022201 - Homeopathy Explained-thumb.jpg"),
        b"jpg",
    )
    .unwrap();
    std::fs::write(
        season.join("s2018.e022201 - Homeopathy Explained.info.json"),
        br#"{"title":"Homeopathy Explained","upload_date":"20180222","duration":612}"#,
    )
    .unwrap();
    std::fs::write(tmp.path().join("loose.mp4"), b"no channel").unwrap();

    let db = Db::connect_memory().await.unwrap();
    let roots = vec![tmp.path().to_path_buf()];
    let first = scan_youtube_once_with_probe_bin(&db, &roots, stub.to_str().unwrap())
        .await
        .unwrap();
    assert_eq!(first.files_seen, 2, "both videos walked");
    assert_eq!(first.files_added, 1, "the loose file has no channel");
    let row: (String, String, String, Option<String>, Option<i64>, Option<String>) = sqlx::query_as(
            "SELECT channel, channel_dir, title, upload_date, duration_secs, thumb_path FROM youtube_videos",
        )
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(row.0, "Kurzgesagt");
    assert_eq!(row.1, tmp.path().join("Kurzgesagt").to_str().unwrap());
    assert_eq!(row.2, "Homeopathy Explained");
    assert_eq!(row.3.as_deref(), Some("2018-02-22"));
    assert_eq!(row.4, Some(612));
    assert!(row.5.unwrap().ends_with("Homeopathy Explained-thumb.jpg"));

    let again = scan_youtube_once_with_probe_bin(&db, &roots, stub.to_str().unwrap())
        .await
        .unwrap();
    assert_eq!(
        (again.files_added, again.files_updated),
        (0, 0),
        "unchanged files are skipped"
    );

    std::fs::remove_file(&video).unwrap();
    let held = scan_youtube_once_with_probe_bin(&db, &roots, stub.to_str().unwrap())
        .await
        .unwrap();
    assert_eq!(held.files_removed, 0);
    std::fs::write(roots[0].join(prune::CONFIRM), "").unwrap();
    let pruned = scan_youtube_once_with_probe_bin(&db, &roots, stub.to_str().unwrap())
        .await
        .unwrap();
    assert_eq!(pruned.files_removed, 1);
    let left: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM youtube_videos")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(left, 0, "the cascade removed the video row");
}
