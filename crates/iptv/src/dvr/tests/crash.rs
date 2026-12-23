//! What a crash can leave on disk, and what the next boot makes of it. Each
//! test builds the state by hand (parts, journal, row) and runs a fresh
//! recorder over it; `real.rs` kills an actual service mid-capture.

use super::*;
use journal::{Event, JOURNAL, MANIFEST};

/// A stub that appends a line every 50 ms until SIGTERM.
const WRITER: &str = "trap 'exit 255' TERM\necho data >> \"$out\"\ntouch \"$c/ready\"\n\
    while :; do echo data >> \"$out\"; sleep 0.05; done\n";

/// A `recording` row for 11:00-13:00 with `parts` already on disk.
async fn in_flight(r: &Rig, parts: &[(u32, &[u8])]) -> (Recording, PathBuf) {
    let row = sched(&r.pool, 7, S11, S13).await;
    let dir = r.rec.file_path_for(&row.id);
    std::fs::create_dir_all(&dir).unwrap();
    for (n, bytes) in parts {
        std::fs::write(dir.join(journal::part_name(*n)), bytes).unwrap();
    }
    mark_status(&r.pool, &row.id, "recording", dir.to_str(), None, t(NOW))
        .await
        .unwrap();
    (status(&r.pool, &row.id).await, dir)
}

fn reasons(dir: &std::path::Path, part: u32) -> Vec<String> {
    journal::read(dir)
        .into_iter()
        .filter_map(|e| match e {
            Event::End {
                part: p, reason, ..
            } if p == part => Some(reason),
            _ => None,
        })
        .collect()
}

async fn play_all(r: &Rig, id: &str) -> Bytes {
    let res = playback::serve(r.rec.file_path_for(id).to_str().unwrap(), None).await;
    assert_eq!(res.status(), StatusCode::OK);
    axum::body::to_bytes(res.into_body(), usize::MAX)
        .await
        .unwrap()
}

#[tokio::test]
async fn a_crash_mid_part_resumes_into_the_next_part_and_explains_the_gap() {
    let hands = Hands::at(NOW);
    let r = rig_clock(WRITER, hands.clock(), &[]).await;
    let (row, dir) = in_flight(&r, &[(1, b"before the crash\n")]).await;
    // The dead process journalled the start of part 1 and nothing after.
    journal::Journal::open(&dir)
        .unwrap()
        .append(&Event::Start {
            part: 1,
            at: t(NOW).timestamp_millis() - 60_000,
            pid: 999_999,
            offset: 0,
        })
        .unwrap();
    // Boot: one tick.
    tick(&r.pool, &r.rec, t(NOW)).await.unwrap();
    assert!(r.rec.running().contains(&row.id));
    r.ready().await;
    assert_eq!(reasons(&dir, 1), ["interrupted"]);
    assert_eq!(
        r.stub.argv().last().map(String::as_str),
        dir.join("part-0002.ts").to_str()
    );
    assert_eq!(
        std::fs::read(dir.join("part-0001.ts")).unwrap(),
        b"before the crash\n"
    );
    hands.set(AFTER_WINDOW);
    tick(&r.pool, &r.rec, t(AFTER_WINDOW)).await.unwrap();
    let got = status(&r.pool, &row.id).await;
    assert_eq!(got.status, "completed");
    let played = play_all(&r, &row.id).await;
    assert!(played.starts_with(b"before the crash\ndata\n"));
    assert_eq!(got.bytes, Some(played.len() as i64));
}

#[tokio::test]
async fn a_part_the_journal_never_heard_of_is_never_overwritten() {
    // Killed between creating the part and the first journal write, or the
    // journal was lost: the directory decides the next part number.
    let hands = Hands::at(NOW);
    let r = rig_clock(WRITER, hands.clock(), &[]).await;
    let (row, dir) = in_flight(&r, &[(1, b"one\n"), (4, b"four\n")]).await;
    assert!(!dir.join(JOURNAL).exists());
    tick(&r.pool, &r.rec, t(NOW)).await.unwrap();
    r.ready().await;
    assert_eq!(
        r.stub.argv().last().map(String::as_str),
        dir.join("part-0005.ts").to_str()
    );
    hands.set(AFTER_WINDOW);
    tick(&r.pool, &r.rec, t(AFTER_WINDOW)).await.unwrap();
    assert_eq!(status(&r.pool, &row.id).await.status, "completed");
    assert!(
        play_all(&r, &row.id)
            .await
            .starts_with(b"one\nfour\ndata\n")
    );
}

#[tokio::test]
async fn a_recording_from_before_parts_whose_window_closed_is_complete_not_failed() {
    // In flight across the upgrade and over before any new part was started:
    // the old file is the whole recording.
    let r = rig(WRITER, AFTER_WINDOW, &[]).await;
    let row = sched(&r.pool, 7, S11, S13).await;
    let legacy = PathBuf::from(r.stub.rec_dir()).join(format!("{}.ts", row.id));
    std::fs::create_dir_all(legacy.parent().unwrap()).unwrap();
    std::fs::write(&legacy, b"all of the programme\n").unwrap();
    mark_status(&r.pool, &row.id, "recording", legacy.to_str(), None, t(NOW))
        .await
        .unwrap();
    tick(&r.pool, &r.rec, t(AFTER_WINDOW)).await.unwrap();
    let got = status(&r.pool, &row.id).await;
    assert_eq!(
        (got.status.as_str(), got.error.clone()),
        ("completed", None)
    );
    let dir = r.rec.file_path_for(&row.id);
    assert_eq!(got.file_path.as_deref(), dir.to_str());
    assert_eq!(got.bytes, Some(21));
    assert!(!legacy.exists());
    assert_eq!(&play_all(&r, &row.id).await[..], b"all of the programme\n");
    // Nothing was dialled for it.
    assert!(r.stub.try_pid().is_none());
}

#[tokio::test]
async fn a_tuner_channel_not_found_now_is_asked_for_again_and_a_removed_tuner_says_so() {
    let r = rig(UNTIL_TERM, NOW, &[]).await;
    // The device in slot 0 is set up; its lineup does not list the channel at
    // the moment. Nothing is set up in slot 1 (the tuner was removed).
    sqlx::query(
        "INSERT INTO tuner_devices (device_id, slot, base_url, lineup_url, last_seen)
         VALUES ('TESTDEV0', 0, 'http://127.0.0.1:9', 'http://127.0.0.1:9/lineup.json', ?)",
    )
    .bind(NOW)
    .execute(&r.pool)
    .await
    .unwrap();
    let base = crate::tuner::TUNER_ID_BASE;
    let unlisted = sched(&r.pool, base + 5_001, S11, S13).await;
    let removed = sched(&r.pool, base + crate::tuner::DEVICE_SPAN + 5_001, S11, S13).await;
    tick(&r.pool, &r.rec, t(NOW)).await.unwrap();
    // Not failed by a lookup that may work at the next tick.
    let got = status(&r.pool, &unlisted.id).await;
    assert_eq!((got.status.as_str(), got.error), ("scheduled", None));
    assert!(r.stub.try_pid().is_none());
    // The removed tuner's recording waits as a conflict that names the cause,
    // and its row says the same once the programme has passed.
    let items = pending(&r.pool).await.unwrap();
    let mut decided = plan::assign(&plan_items(&items, &HashMap::new()), &|g: &str| {
        r.rec.capacity(g)
    });
    name_removed(&items, &mut decided, |g| r.rec.capacity(g));
    assert!(matches!(
        decided.get(&removed.id),
        Some(Outcome::Lose { lost_to: None, reason }) if *reason == plan::TUNER_REMOVED
    ));
    tick(&r.pool, &r.rec, t(AFTER_WINDOW)).await.unwrap();
    let got = status(&r.pool, &removed.id).await;
    assert_eq!(
        (got.status.as_str(), got.error.as_deref()),
        ("missed", Some(TUNER_REMOVED_ERROR))
    );
}

#[tokio::test]
async fn a_recording_begun_before_parts_keeps_its_file_as_the_first_part() {
    // In flight across the upgrade: `<DVR_DIR>/<id>.ts`, the old layout.
    let hands = Hands::at(NOW);
    let r = rig_clock(WRITER, hands.clock(), &[]).await;
    let row = sched(&r.pool, 7, S11, S13).await;
    let legacy = PathBuf::from(r.stub.rec_dir()).join(format!("{}.ts", row.id));
    std::fs::create_dir_all(legacy.parent().unwrap()).unwrap();
    std::fs::write(&legacy, b"old layout\n").unwrap();
    mark_status(&r.pool, &row.id, "recording", legacy.to_str(), None, t(NOW))
        .await
        .unwrap();
    tick(&r.pool, &r.rec, t(NOW)).await.unwrap();
    let dir = r.rec.file_path_for(&row.id);
    wait_for(|| dir.join("part-0002.ts").exists()).await;
    assert!(!legacy.exists());
    assert_eq!(
        std::fs::read(dir.join("part-0001.ts")).unwrap(),
        b"old layout\n"
    );
    assert_eq!(
        status(&r.pool, &row.id).await.file_path.as_deref(),
        dir.to_str()
    );
    hands.set(AFTER_WINDOW);
    tick(&r.pool, &r.rec, t(AFTER_WINDOW)).await.unwrap();
    assert!(
        play_all(&r, &row.id)
            .await
            .starts_with(b"old layout\ndata\n")
    );
}

#[tokio::test]
async fn a_corrupt_or_torn_journal_costs_timing_not_the_recording() {
    for garbage in [
        &b"\x00\x00\xff\xfe not json at all"[..],
        b"{\"e\":\"start\",\"part\":1,\"at\":17",
        b"{\"e\":\"end\",\"part\":1}\n{\"e\":\"start\",\"part\":\"x\"}\n\n[1,2]\n",
        b"",
    ] {
        let hands = Hands::at(NOW);
        let r = rig_clock(WRITER, hands.clock(), &[]).await;
        let (row, dir) = in_flight(&r, &[(1, b"one\n"), (2, b"two\n")]).await;
        std::fs::write(dir.join(JOURNAL), garbage).unwrap();
        tick(&r.pool, &r.rec, t(NOW)).await.unwrap();
        wait_for(|| dir.join("part-0003.ts").exists()).await;
        hands.set(AFTER_WINDOW);
        tick(&r.pool, &r.rec, t(AFTER_WINDOW)).await.unwrap();
        let got = status(&r.pool, &row.id).await;
        assert_eq!(got.status, "completed", "{garbage:?}");
        assert!(play_all(&r, &row.id).await.starts_with(b"one\ntwo\ndata\n"));
        // Records written after the damage are intact lines of their own.
        let events = journal::read(&dir);
        assert!(
            events
                .iter()
                .any(|e| matches!(e, Event::Start { part: 3, .. }))
        );
        assert!(
            events
                .iter()
                .any(|e| matches!(e, Event::End { part: 3, .. }))
        );
        assert!(events.iter().any(|e| matches!(e, Event::Final { .. })));
        // The unjournalled parts still count, timed from their files.
        let cov: journal::Coverage =
            serde_json::from_str(got.coverage_json.as_deref().unwrap()).unwrap();
        assert_eq!(
            cov.parts.iter().map(|p| p.part).collect::<Vec<_>>(),
            [1, 2, 3]
        );
    }
}

#[tokio::test]
async fn a_window_that_closed_while_the_service_was_down_is_settled_from_disk() {
    let r = rig(WRITER, AFTER_WINDOW, &[]).await;
    let (row, dir) = in_flight(&r, &[(1, b"one\n"), (2, b"two\n")]).await;
    tick(&r.pool, &r.rec, t(AFTER_WINDOW)).await.unwrap();
    // Nothing was started for a window that is over.
    assert!(r.stub.argv().is_empty());
    let got = status(&r.pool, &row.id).await;
    assert_eq!((got.status.as_str(), got.bytes), ("completed", Some(8)));
    assert!(got.partial, "almost nothing of the two hours is there");
    assert!(dir.join(MANIFEST).exists());
    assert_eq!(&play_all(&r, &row.id).await[..], b"one\ntwo\n");

    // The same with nothing on disk: failed, not an empty "completed".
    let r = rig(WRITER, AFTER_WINDOW, &[]).await;
    let (row, _) = in_flight(&r, &[]).await;
    tick(&r.pool, &r.rec, t(AFTER_WINDOW)).await.unwrap();
    let got = status(&r.pool, &row.id).await;
    assert_eq!(got.status, "failed");
    assert_eq!(
        got.error.as_deref(),
        Some("no data captured: never started")
    );
}

#[tokio::test]
async fn a_crash_during_finalize_is_finished_by_the_next_tick() {
    let r = rig(WRITER, AFTER_WINDOW, &[]).await;
    let (row, dir) = in_flight(&r, &[(1, b"one\n")]).await;
    // Finalize got as far as a half-written manifest temp file and the
    // journal's final record; the row was never updated.
    std::fs::write(dir.join(format!("{MANIFEST}.tmp")), b"{\"id\": \"tor").unwrap();
    let mut j = journal::Journal::open(&dir).unwrap();
    j.append(&Event::Final { at: 1 }).unwrap();
    drop(j);
    assert_eq!(row.status, "recording");
    tick(&r.pool, &r.rec, t(AFTER_WINDOW)).await.unwrap();
    let got = status(&r.pool, &row.id).await;
    assert_eq!(got.status, "completed");
    let manifest: Value =
        serde_json::from_slice(&std::fs::read(dir.join(MANIFEST)).unwrap()).unwrap();
    assert_eq!(manifest["files"], json!(["part-0001.ts"]));
    assert!(!dir.join(format!("{MANIFEST}.tmp")).exists());
    assert_eq!(&play_all(&r, &row.id).await[..], b"one\n");
    // Finishing again (a crash right after the row update) changes nothing.
    r.rec.finish(&row.id).await;
    let again = status(&r.pool, &row.id).await;
    assert_eq!(
        (again.status, again.updated_at),
        (got.status, got.updated_at)
    );
    let finals = journal::read(&dir)
        .iter()
        .filter(|e| matches!(e, Event::Final { .. }))
        .count();
    assert_eq!(finals, 1);
}

#[tokio::test]
async fn a_capture_that_stops_growing_is_killed_and_redialled() {
    // Writes once, then holds the "socket" open in silence.
    let tuning = Tuning {
        provider_stall_after: Duration::from_millis(300),
        ..fast()
    };
    let r = rig_tuned(
        "echo x > \"$out\"\nexec sleep 30\n",
        Box::new(|| t(NOW)),
        &[],
        tuning,
    )
    .await;
    let row = r.started().await;
    let dir = r.rec.file_path_for(&row.id);
    let began = std::time::Instant::now();
    wait_for(|| !reasons(&dir, 1).is_empty()).await;
    assert!(reasons(&dir, 1)[0].starts_with("stall: no data for"));
    assert!(began.elapsed() < Duration::from_secs(3));
    wait_for(|| journal::list_parts(&dir).len() >= 2).await;
    assert_eq!(status(&r.pool, &row.id).await.status, "recording");
    assert!(r.rec.running().contains(&row.id));
    r.rec.stop(&row.id).await;
}

#[tokio::test]
async fn a_capture_that_never_delivers_a_byte_is_killed_and_redialled() {
    let tuning = Tuning {
        provider_first_byte_after: Duration::from_millis(300),
        ..fast()
    };
    let r = rig_tuned("exec sleep 30\n", Box::new(|| t(NOW)), &[], tuning).await;
    let row = r.started().await;
    let dir = r.rec.file_path_for(&row.id);
    wait_for(|| attempts(&dir) >= 3).await;
    assert!(reasons(&dir, 1)[0].starts_with("stall"));
    assert_eq!(status(&r.pool, &row.id).await.status, "recording");
    r.rec.stop(&row.id).await;
}

#[tokio::test]
async fn reconnects_back_off_and_a_failed_spawn_is_retried() {
    let hands = Hands::at(NOW);
    let r = rig_clock("exit 1\n", hands.clock(), &[]).await;
    let row = r.started().await;
    let dir = r.rec.file_path_for(&row.id);
    wait_for(|| attempts(&dir) >= 4).await;
    // ffmpeg disappears (a bad deploy): the supervisor keeps trying.
    let bin = r.stub.dir.path().join("ffmpeg");
    let moved = r.stub.dir.path().join("ffmpeg.gone");
    std::fs::rename(&bin, &moved).unwrap();
    wait_for(|| {
        journal::read(&dir).iter().any(
            |e| matches!(e, Event::End { part: 0, reason, .. } if reason.contains("spawn error")),
        )
    })
    .await;
    assert!(r.rec.running().contains(&row.id));
    let before = attempts(&dir);
    std::fs::rename(&moved, &bin).unwrap();
    wait_for(|| attempts(&dir) > before).await;
    r.rec.stop(&row.id).await;
}

// ---- playback over parts --------------------------------------------------------------

/// A completed recording whose parts hold `parts`.
async fn multi(a: &App, parts: &[&[u8]]) -> (String, PathBuf) {
    let r = schedule(&a.pool, &input(42.0, FUTURE_START, FUTURE_STOP), Utc::now())
        .await
        .unwrap();
    let dir = a.state.dvr.as_ref().unwrap().file_path_for(&r.id);
    std::fs::create_dir_all(&dir).unwrap();
    for (n, bytes) in parts.iter().enumerate() {
        std::fs::write(dir.join(journal::part_name(n as u32 + 1)), bytes).unwrap();
    }
    mark_status(&a.pool, &r.id, "completed", dir.to_str(), None, Utc::now())
        .await
        .unwrap();
    (r.id, dir)
}

#[tokio::test]
async fn play_serves_the_parts_as_one_ranged_resource() {
    let a = app().await;
    let (id, _) = multi(&a, &[b"0123", b"", b"456789", b"abcdef"]).await;
    let whole = b"0123456789abcdef";
    let res = a.play(&id, None).await;
    assert_eq!(res.status, StatusCode::OK);
    assert_eq!(res.header("content-length"), "16");
    assert_eq!(res.header("accept-ranges"), "bytes");
    assert_eq!(&res.body[..], whole);
    // Every range, including the ones across part boundaries.
    for start in 0..16usize {
        for end in start..16 {
            let res = a.play(&id, Some(&format!("bytes={start}-{end}"))).await;
            assert_eq!(res.status, StatusCode::PARTIAL_CONTENT);
            assert_eq!(
                res.header("content-range"),
                format!("bytes {start}-{end}/16")
            );
            assert_eq!(&res.body[..], &whole[start..=end], "{start}-{end}");
        }
    }
    assert_eq!(&a.play(&id, Some("bytes=-5")).await.body[..], b"bcdef");
    assert_eq!(&a.play(&id, Some("bytes=9-")).await.body[..], b"9abcdef");
    let res = a.play(&id, Some("bytes=16-")).await;
    assert_eq!(res.status, StatusCode::RANGE_NOT_SATISFIABLE);
    assert_eq!(res.header("content-range"), "bytes */16");
}

#[tokio::test]
async fn play_leaves_out_a_torn_ts_packet_at_the_end_of_a_killed_part() {
    let a = app().await;
    let packet = |fill: u8| {
        let mut p = vec![fill; 188];
        p[0] = 0x47;
        p
    };
    // Part 1 was killed mid-packet; part 2 starts on a packet boundary.
    let mut one = [packet(1), packet(2)].concat();
    one.extend_from_slice(&packet(3)[..100]);
    let two = packet(4);
    let (id, _) = multi(&a, &[&one, &two]).await;
    let res = a.play(&id, None).await;
    assert_eq!(res.body.len(), 188 * 3);
    assert!(
        res.body.chunks(188).all(|p| p[0] == 0x47),
        "packets stay aligned"
    );
    assert_eq!(res.body[188 * 2 + 1], 4);
}

#[tokio::test]
async fn play_404s_for_an_empty_or_missing_directory_and_grant_still_works() {
    let a = app().await;
    let (id, dir) = multi(&a, &[b"x"]).await;
    let grant = a
        .call(
            Method::POST,
            &format!("/api/dvr/recordings/{id}/grant"),
            Some(("plex:42", "user")),
            &[],
            "",
        )
        .await;
    assert_eq!(grant.status, StatusCode::OK);
    std::fs::remove_file(dir.join("part-0001.ts")).unwrap();
    assert_eq!(a.play(&id, None).await.json()["error"], "file_missing");
    std::fs::remove_dir_all(&dir).unwrap();
    assert_eq!(a.play(&id, None).await.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn deleting_a_recording_removes_its_own_directory_and_nothing_else() {
    let a = app().await;
    let (id, dir) = multi(&a, &[b"one", b"two"]).await;
    // A row whose file_path points at some other directory (a corrupt or
    // hand-edited row) must not take that directory with it.
    let (other, _) = multi(&a, &[b"x"]).await;
    let precious = a.dir.path().join("precious");
    std::fs::create_dir_all(&precious).unwrap();
    std::fs::write(precious.join("keep.txt"), b"keep").unwrap();
    sqlx::query("UPDATE dvr_recordings SET file_path = ? WHERE id = ?")
        .bind(precious.to_str())
        .bind(&other)
        .execute(&a.pool)
        .await
        .unwrap();
    for i in [&id, &other] {
        let del = a
            .admin(Method::DELETE, &format!("/api/dvr/recordings/{i}"), "")
            .await;
        assert_eq!(del.json()["status"], "deleted");
    }
    assert!(!dir.exists());
    assert!(precious.join("keep.txt").exists());
}
