//! The store, the routes and the worker. ffmpeg is the DVR tests' shell stub
//! here; `real_ffmpeg` (feature `requires-ffmpeg`) runs the real one over
//! synthetic broadcasts.

use super::breaks::{Break, CutKind, Evidence};
use super::*;
use crate::catalog::tests::pool;
use crate::dvr::tests::{App, Stub, app, app_with, wait_for};
use axum::http::Method;

fn brk(start_secs: f64, end_secs: f64, confidence: f64) -> Break {
    Break {
        start_secs,
        end_secs,
        confidence,
        evidence: Evidence {
            spots: 4,
            spot_share: 1.0,
            logo_off: Some(1.0),
            logo_on: Some(0.0),
            library_repeat: 0.0,
            self_repeat: 0.0,
            cuts_per_min: 20.0,
            programme_cuts_per_min: 8.0,
            louder_db: 0.0,
            aspect_differs: 0.0,
            start_kind: CutKind::BlackSilence,
            end_kind: CutKind::BlackSilence,
            pieces: 4,
            signs: vec!["spot lengths"],
            score: 4.0,
            refused: None,
        },
        inner: Vec::new(),
    }
}

fn found(breaks: Vec<Break>) -> Result<Analysis, String> {
    Ok(Analysis {
        detection: Detection {
            quiet_reason: breaks.is_empty().then_some("no ad break structure"),
            breaks,
            ..Detection::default()
        },
        stats: DecodeStats {
            cpu_secs: 41.5,
            wall_secs: 60.25,
            child_peak_kb: 0,
        },
        duration_secs: 3600.0,
        new_prints: Vec::new(),
        matched_prints: Vec::new(),
        feature_bytes: 0,
        timeline: None,
    })
}

fn print(recording: &str, word: u32) -> Print {
    Print {
        id: 0,
        recording_id: recording.into(),
        words: vec![word; 200],
    }
}

/// A completed recording row over a file that does not exist.
async fn completed(pool: &SqlitePool, id: &str, stop: &str) {
    completed_over(pool, id, stop, &format!("/nowhere/{id}.ts")).await;
}

/// A completed recording row over `file`, in one statement (the worker may
/// pick it up at once).
async fn completed_over(pool: &SqlitePool, id: &str, stop: &str, file: &str) {
    sqlx::query(
        "INSERT INTO dvr_recordings
           (id, channel_stream_id, channel_name, title, start_utc, stop_utc, status, file_path, created_at, updated_at)
         VALUES (?, 42, 'BBC One', 'News', '2026-06-17T12:00:00.000Z', ?, 'completed', ?, 't', 't')",
    )
    .bind(id)
    .bind(stop)
    .bind(file)
    .execute(pool)
    .await
    .unwrap();
}

async fn marker_rows(pool: &SqlitePool, id: &str) -> Vec<(i64, i64, String, i64)> {
    sqlx::query_as(
        "SELECT start_ms, end_ms, source, suppressed FROM recording_markers
          WHERE recording_id = ? ORDER BY start_ms, id",
    )
    .bind(id)
    .fetch_all(pool)
    .await
    .unwrap()
}

async fn state_row(pool: &SqlitePool, id: &str) -> Option<(String, Option<String>, i64, i64)> {
    sqlx::query_as(
        "SELECT status, reason, rule_version, markers FROM recording_ad_state WHERE recording_id = ?",
    )
    .bind(id)
    .fetch_optional(pool)
    .await
    .unwrap()
}

async fn store(pool: &SqlitePool, id: &str, outcome: &Result<Analysis, String>) {
    save(pool, id, 42, outcome, &Library::default(), Utc::now())
        .await
        .unwrap();
}

// ---- migration and store -------------------------------------------------------------

#[tokio::test]
async fn the_tables_take_many_markers_per_recording_refuse_bad_rows_and_go_with_the_recording() {
    let (pool, _dir) = pool().await;
    completed(&pool, "r1", "2026-06-17T13:00:00.000Z").await;
    let insert = |kind: &'static str, start: i64, end: i64, source: &'static str| {
        let pool = pool.clone();
        async move {
            sqlx::query(
                "INSERT INTO recording_markers (recording_id, marker_type, start_ms, end_ms, source, updated_at)
                 VALUES ('r1', ?, ?, ?, ?, 't')",
            )
            .bind(kind)
            .bind(start)
            .bind(end)
            .bind(source)
            .execute(&pool)
            .await
        }
    };
    insert("ad", 300_000, 420_000, "detected").await.unwrap();
    insert("ad", 900_000, 1_080_000, "detected").await.unwrap();
    for kind in ["intro", "credits", "recap"] {
        insert(kind, 0, 30_000, "manual").await.unwrap();
    }
    assert!(insert("promo", 0, 1, "manual").await.is_err());
    assert!(insert("ad", 0, 1, "guessed").await.is_err());
    assert!(insert("ad", 5000, 5000, "manual").await.is_err());
    assert!(insert("ad", -1, 5000, "manual").await.is_err());
    // The default source is the detector's, at full confidence.
    sqlx::query(
        "INSERT INTO recording_markers (recording_id, marker_type, start_ms, end_ms, updated_at)
         VALUES ('r1', 'ad', 1, 2, 't')",
    )
    .execute(&pool)
    .await
    .unwrap();
    let (source, confidence): (String, f64) =
        sqlx::query_as("SELECT source, confidence FROM recording_markers WHERE start_ms = 1")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!((source.as_str(), confidence), ("detected", 1.0));
    // A marker or a state row needs its recording, and goes with it.
    assert!(
        sqlx::query(
            "INSERT INTO recording_markers (recording_id, marker_type, start_ms, end_ms, updated_at)
             VALUES ('ghost', 'ad', 1, 2, 't')"
        )
        .execute(&pool)
        .await
        .is_err()
    );
    store(&pool, "r1", &found(vec![])).await;
    assert!(
        sqlx::query("UPDATE recording_ad_state SET status = 'maybe'")
            .execute(&pool)
            .await
            .is_err()
    );
    sqlx::query("DELETE FROM dvr_recordings WHERE id = 'r1'")
        .execute(&pool)
        .await
        .unwrap();
    assert!(marker_rows(&pool, "r1").await.is_empty());
    assert_eq!(state_row(&pool, "r1").await, None);
}

#[tokio::test]
async fn save_writes_one_marker_per_break_and_the_state_and_replaces_them_next_time() {
    let (pool, _dir) = pool().await;
    completed(&pool, "r1", "2026-06-17T13:00:00.000Z").await;
    store(
        &pool,
        "r1",
        &found(vec![brk(300.2, 420.4, 0.97), brk(900.0, 1080.0, 0.85)]),
    )
    .await;
    assert_eq!(
        marker_rows(&pool, "r1").await,
        vec![
            (300_200, 420_400, "detected".into(), 0),
            (900_000, 1_080_000, "detected".into(), 0)
        ]
    );
    assert_eq!(
        state_row(&pool, "r1").await,
        Some(("done".into(), None, RULE_VERSION, 2))
    );
    let (cpu, wall, duration, detail): (f64, f64, i64, String) =
        sqlx::query_as("SELECT cpu_secs, wall_secs, duration_ms, detail FROM recording_ad_state")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!((cpu, wall, duration), (41.5, 60.25, 3_600_000));
    let detail: Value = serde_json::from_str(&detail).unwrap();
    assert_eq!(detail["breaks"][0]["evidence"]["spots"], 4);

    // Analysed again: the earlier detected markers are replaced.
    store(&pool, "r1", &found(vec![brk(301.0, 420.0, 0.9)])).await;
    assert_eq!(
        marker_rows(&pool, "r1").await,
        vec![(301_000, 420_000, "detected".into(), 0)]
    );
    // Nothing found: quiet, with the reason.
    store(&pool, "r1", &found(vec![])).await;
    assert!(marker_rows(&pool, "r1").await.is_empty());
    assert_eq!(
        state_row(&pool, "r1").await,
        Some((
            "quiet".into(),
            Some("no ad break structure".into()),
            RULE_VERSION,
            0
        ))
    );
    // Could not analyse: error, with the message.
    store(&pool, "r1", &Err("ffmpeg failed: nope".into())).await;
    assert_eq!(
        state_row(&pool, "r1").await,
        Some((
            "error".into(),
            Some("ffmpeg failed: nope".into()),
            RULE_VERSION,
            0
        ))
    );
    // A recording deleted while it was analysed is a no-op.
    store(&pool, "gone", &found(vec![brk(1.0, 60.0, 0.9)])).await;
    assert_eq!(state_row(&pool, "gone").await, None);
}

#[tokio::test]
async fn the_detector_never_touches_a_manual_marker_or_a_stretch_an_admin_removed() {
    let (pool, _dir) = pool().await;
    completed(&pool, "r1", "2026-06-17T13:00:00.000Z").await;
    sqlx::query(
        "INSERT INTO recording_markers (recording_id, marker_type, start_ms, end_ms, source, suppressed, updated_at)
         VALUES ('r1', 'ad', 299000, 421500, 'manual', 0, 't'),
                ('r1', 'ad', 1500000, 1560000, 'manual', 1, 't'),
                ('r1', 'intro', 880000, 910000, 'manual', 0, 't')",
    )
    .execute(&pool)
    .await
    .unwrap();
    let breaks = vec![
        // Overlaps the manual marker: the manual one stands alone.
        brk(300.2, 420.4, 0.97),
        // Overlaps only a manual intro marker: a different thing, written.
        brk(900.0, 1080.0, 0.9),
        // Overlaps a stretch an admin removed: not marked again.
        brk(1500.5, 1559.0, 0.95),
    ];
    store(&pool, "r1", &found(breaks.clone())).await;
    store(&pool, "r1", &found(breaks)).await;
    assert_eq!(
        marker_rows(&pool, "r1").await,
        vec![
            (299_000, 421_500, "manual".into(), 0),
            (880_000, 910_000, "manual".into(), 0),
            (900_000, 1_080_000, "detected".into(), 0),
            (1_500_000, 1_560_000, "manual".into(), 1),
        ]
    );
    assert_eq!(state_row(&pool, "r1").await.unwrap().3, 1);
}

#[tokio::test]
async fn pending_is_the_oldest_completed_recording_without_a_state_row_at_this_rule_version() {
    let (pool, _dir) = pool().await;
    assert_eq!(next_pending(&pool).await.unwrap(), None);
    completed(&pool, "late", "2026-06-17T15:00:00.000Z").await;
    completed(&pool, "early", "2026-06-17T13:00:00.000Z").await;
    completed(&pool, "failed", "2026-06-17T12:30:00.000Z").await;
    completed(&pool, "nofile", "2026-06-17T12:10:00.000Z").await;
    sqlx::query("UPDATE dvr_recordings SET status = 'failed' WHERE id = 'failed'")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("UPDATE dvr_recordings SET file_path = NULL WHERE id = 'nofile'")
        .execute(&pool)
        .await
        .unwrap();
    let next = || async { next_pending(&pool).await.unwrap().map(|r| r.0) };
    assert_eq!(
        next_pending(&pool).await.unwrap(),
        Some(("early".into(), "/nowhere/early.ts".into(), 42))
    );
    store(&pool, "early", &found(vec![])).await;
    assert_eq!(next().await.as_deref(), Some("late"));
    // An error is not retried at the same rule version...
    store(&pool, "late", &Err("boom".into())).await;
    assert_eq!(next().await, None);
    // ...but everything is analysed again after a rule change.
    sqlx::query("UPDATE recording_ad_state SET rule_version = rule_version - 1")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(next().await.as_deref(), Some("early"));
}

#[tokio::test]
async fn the_library_keeps_new_prints_counts_the_heard_ones_and_skips_a_recordings_own() {
    let (pool, _dir) = pool().await;
    completed(&pool, "r1", "2026-06-17T13:00:00.000Z").await;
    completed(&pool, "r2", "2026-06-17T14:00:00.000Z").await;
    let mut first = found(vec![brk(300.0, 360.0, 0.9)]).unwrap();
    first.new_prints = vec![(300.0, print("r1", 7)), (330.0, print("r1", 9))];
    store(&pool, "r1", &Ok(first)).await;

    // r2 is matched against r1's prints, not its own.
    assert!(load_library(&pool, "r1").await.unwrap().is_empty());
    let lib = load_library(&pool, "r2").await.unwrap();
    assert_eq!(lib.len(), 2);
    let heard = lib.prints().iter().position(|p| p.words[0] == 9).unwrap();
    assert!(lib.prints()[heard].id > 0);
    assert_eq!(lib.prints()[heard].words, vec![9; 200]);

    let mut second = found(vec![brk(100.0, 160.0, 0.9)]).unwrap();
    second.new_prints = vec![(100.0, print("r2", 11))];
    second.matched_prints = vec![heard];
    save(&pool, "r2", 42, &Ok(second), &lib, Utc::now())
        .await
        .unwrap();
    let rows: Vec<(String, i64, i64, i64)> = sqlx::query_as(
        "SELECT recording_id, start_ms, duration_ms, seen_count FROM ad_audio_prints ORDER BY id",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        rows,
        vec![
            ("r1".into(), 300_000, 18_578, 0),
            ("r1".into(), 330_000, 18_578, 1),
            ("r2".into(), 100_000, 18_578, 0),
        ]
    );
    // Analysed again, r1's prints are replaced, not doubled. The prints
    // outlive their recording: the audio is still an ad.
    let mut again = found(vec![brk(300.0, 360.0, 0.9)]).unwrap();
    again.new_prints = vec![(300.0, print("r1", 7))];
    store(&pool, "r1", &Ok(again)).await;
    sqlx::query("DELETE FROM dvr_recordings WHERE id = 'r1'")
        .execute(&pool)
        .await
        .unwrap();
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM ad_audio_prints")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(count, 2);
}

// ---- routes --------------------------------------------------------------------------

fn markers_uri(id: &str) -> String {
    format!("/api/dvr/recordings/{id}/markers")
}

impl App {
    async fn put(&self, id: &str, body: Value) -> crate::dvr::tests::Res {
        self.admin(Method::PUT, &markers_uri(id), &body.to_string())
            .await
    }

    async fn items(&self, id: &str) -> Vec<Value> {
        let res = self.get(&markers_uri(id)).await;
        assert_eq!(res.status, StatusCode::OK);
        res.json()["items"].as_array().unwrap().clone()
    }
}

#[tokio::test]
async fn get_returns_the_markers_in_the_media_marker_shape_to_any_member() {
    let app = app().await;
    let (id, _file) = app.completed(10).await;
    // Not analysed yet: no items, no analysis.
    let res = app.get(&markers_uri(&id)).await;
    assert_eq!(res.status, StatusCode::OK);
    assert_eq!(res.json(), json!({ "items": [], "analysis": null }));

    store(
        &app.pool,
        &id,
        &found(vec![brk(900.0, 1080.0, 0.85), brk(300.2, 420.6, 0.97)]),
    )
    .await;
    let body = app.get(&markers_uri(&id)).await.json();
    let items = body["items"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    let first = items[0].as_object().unwrap();
    let mut keys: Vec<&str> = first.keys().map(String::as_str).collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        [
            "confidence",
            "end_ms",
            "end_secs",
            "id",
            "marker_type",
            "source",
            "start_ms",
            "start_secs",
            "updated_at"
        ]
    );
    assert_eq!(first["marker_type"], "ad");
    assert_eq!(first["source"], "detected");
    assert_eq!(
        (&first["start_ms"], &first["end_ms"]),
        (&json!(300_200), &json!(420_600))
    );
    // Whole seconds for the shared client type: rounded.
    assert_eq!(
        (&first["start_secs"], &first["end_secs"]),
        (&json!(300), &json!(421))
    );
    assert_eq!(first["confidence"], 0.97);
    assert!(first["updated_at"].as_str().unwrap().ends_with('Z'));
    assert_eq!(items[1]["start_ms"], 900_000);
    assert_eq!(body["analysis"]["status"], "done");
    assert_eq!(body["analysis"]["rule_version"], RULE_VERSION);
    assert_eq!(body["analysis"]["reason"], Value::Null);

    let missing = app.get(&markers_uri("nope")).await;
    assert_eq!(missing.status, StatusCode::NOT_FOUND);
    assert_eq!(missing.json(), json!({ "error": "not_found" }));
    // No principal: the layer's 401, as for every dvr route.
    let anon = app
        .call(Method::GET, &markers_uri(&id), None, &[], "")
        .await;
    assert_eq!(anon.status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn the_marker_routes_exist_only_with_dvr_enabled() {
    let off = app_with("enforce", "0").await;
    // axum's own 404 (no route), not the handler's `not_found`.
    let res = off.get(&markers_uri("x")).await;
    assert_eq!(res.status, StatusCode::NOT_FOUND);
    let res = off.admin(Method::PUT, &markers_uri("x"), "{}").await;
    assert_eq!(res.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn put_adds_and_corrects_manual_markers_for_admins_only() {
    let app = app().await;
    let (id, _file) = app.completed(10).await;
    let body = json!({ "start_secs": 12.5, "end_secs": 95 });
    let member = app
        .call(
            Method::PUT,
            &markers_uri(&id),
            Some(("plex:7", "user")),
            &[],
            &body.to_string(),
        )
        .await;
    assert_eq!(member.status, StatusCode::FORBIDDEN);
    assert!(app.items(&id).await.is_empty());

    let res = app.put(&id, body).await;
    assert_eq!(res.status, StatusCode::OK);
    let item = &res.json()["item"];
    assert_eq!(item["marker_type"], "ad");
    assert_eq!(item["source"], "manual");
    assert_eq!(
        (&item["start_ms"], &item["end_ms"]),
        (&json!(12_500), &json!(95_000))
    );
    assert_eq!(item["confidence"], 1.0);
    // Milliseconds win over seconds; any marker type the table takes.
    let res = app
        .put(
            &id,
            json!({ "marker_type": "credits", "start_ms": 3_000_250, "end_ms": 3_060_000, "start_secs": 1 }),
        )
        .await;
    assert_eq!(res.json()["item"]["start_ms"], 3_000_250);
    assert_eq!(res.json()["item"]["marker_type"], "credits");

    // Correcting a detected marker makes it manual, in place.
    store(&app.pool, &id, &found(vec![brk(300.0, 420.0, 0.9)])).await;
    let detected = app.items(&id).await[1]["id"].as_i64().unwrap();
    let res = app
        .put(
            &id,
            json!({ "id": detected, "start_ms": 301_000, "end_ms": 419_000 }),
        )
        .await;
    assert_eq!(res.status, StatusCode::OK);
    assert_eq!(res.json()["item"]["id"], detected);
    assert_eq!(res.json()["item"]["source"], "manual");
    // The next analysis leaves all three alone and adds nothing over them.
    store(&app.pool, &id, &found(vec![brk(300.0, 420.0, 0.9)])).await;
    let items = app.items(&id).await;
    assert_eq!(items.len(), 3);
    assert!(items.iter().all(|i| i["source"] == "manual"));
    assert_eq!(items[1]["start_ms"], 301_000);

    for (bad_body, code) in [
        ("{", "invalid_json"),
        (r#"{"start_secs":10,"end_secs":10}"#, "invalid_range"),
        (r#"{"start_secs":-1,"end_secs":10}"#, "invalid_range"),
        (r#"{"start_secs":"x","end_secs":10}"#, "invalid_range"),
        (r#"{"end_secs":10}"#, "invalid_range"),
        (
            r#"{"marker_type":"promo","start_secs":1,"end_secs":10}"#,
            "invalid_marker_type",
        ),
        (r#"{"id":"7","start_secs":1,"end_secs":10}"#, "invalid_id"),
    ] {
        let res = app.admin(Method::PUT, &markers_uri(&id), bad_body).await;
        assert_eq!(res.status, StatusCode::BAD_REQUEST, "{bad_body}");
        assert_eq!(res.json(), json!({ "error": code }), "{bad_body}");
    }
    let unknown_marker = app
        .put(
            &id,
            json!({ "id": 999_999, "start_secs": 1, "end_secs": 2 }),
        )
        .await;
    assert_eq!(unknown_marker.status, StatusCode::NOT_FOUND);
    let unknown_recording = app
        .put("nope", json!({ "start_secs": 1, "end_secs": 2 }))
        .await;
    assert_eq!(unknown_recording.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn delete_removes_a_manual_marker_and_keeps_a_detected_one_from_coming_back() {
    let app = app().await;
    let (id, _file) = app.completed(10).await;
    store(&app.pool, &id, &found(vec![brk(300.0, 420.0, 0.9)])).await;
    app.put(&id, json!({ "start_secs": 900, "end_secs": 960 }))
        .await;
    let items = app.items(&id).await;
    let (detected, manual) = (
        items[0]["id"].as_i64().unwrap(),
        items[1]["id"].as_i64().unwrap(),
    );
    let uri = |marker: i64| format!("{}/{marker}", markers_uri(&id));

    let member = app
        .call(
            Method::DELETE,
            &uri(detected),
            Some(("plex:7", "user")),
            &[],
            "",
        )
        .await;
    assert_eq!(member.status, StatusCode::FORBIDDEN);
    assert_eq!(app.items(&id).await.len(), 2);

    for marker in [detected, manual] {
        let res = app.admin(Method::DELETE, &uri(marker), "").await;
        assert_eq!(res.status, StatusCode::OK);
        assert_eq!(res.json(), json!({ "ok": true, "deleted": 1 }));
    }
    assert!(app.items(&id).await.is_empty());
    // Gone twice is a 404, as is another recording's marker.
    let again = app.admin(Method::DELETE, &uri(detected), "").await;
    assert_eq!(again.status, StatusCode::NOT_FOUND);
    let (other, _file) = app.completed(10).await;
    store(&app.pool, &other, &found(vec![brk(10.0, 70.0, 0.9)])).await;
    let theirs = app.items(&other).await[0]["id"].as_i64().unwrap();
    assert_eq!(
        app.admin(Method::DELETE, &uri(theirs), "").await.status,
        StatusCode::NOT_FOUND
    );
    // The same break detected again stays removed; the manual one is gone
    // for good, so its stretch may be marked.
    store(
        &app.pool,
        &id,
        &found(vec![brk(300.4, 419.8, 0.95), brk(900.0, 960.0, 0.9)]),
    )
    .await;
    let items = app.items(&id).await;
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["start_ms"], 900_000);
    assert_eq!(items[0]["source"], "detected");
}

// ---- worker (stub ffmpeg) ------------------------------------------------------------

/// 125 s of black frames on stdout and of silence on fd 3, at the stub's
/// own niceness written to `$c/nice`.
const BLACK_AND_SILENT: &str = "nice > \"$c/nice\"\n\
    head -c $((320*180*5*125)) /dev/zero\n\
    head -c $((5512*2*125)) /dev/zero >&3\n";

struct Detector {
    pool: SqlitePool,
    stub: Stub,
    busy: Arc<AtomicBool>,
    wake: Arc<Notify>,
    worker: Worker,
    dir: tempfile::TempDir,
}

/// A worker on a stub ffmpeg, busy until told otherwise.
async fn detector(run: &str, busy: bool) -> Detector {
    let stub = Stub::new(run);
    let (pool, dir) = pool().await;
    let busy = Arc::new(AtomicBool::new(busy));
    let wake = Arc::new(Notify::new());
    let flag = busy.clone();
    let worker = spawn_worker(
        pool.clone(),
        stub.bin(),
        Duration::from_secs(30),
        Params::default(),
        Arc::new(move || flag.load(Ordering::Relaxed)),
        wake.clone(),
    );
    Detector {
        pool,
        stub,
        busy,
        wake,
        worker,
        dir,
    }
}

impl Detector {
    /// A completed recording over a real (empty) file.
    async fn recording(&self, id: &str) {
        let file = self.dir.path().join(format!("{id}.ts"));
        std::fs::write(&file, b"").unwrap();
        let stop = "2026-06-17T13:00:00.000Z";
        completed_over(&self.pool, id, stop, file.to_str().unwrap()).await;
    }

    async fn analysed(&self, id: &str) -> (String, Option<String>, i64, i64) {
        for _ in 0..1500 {
            if let Some(row) = state_row(&self.pool, id).await {
                return row;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("{id} not analysed in 30 s");
    }
}

#[tokio::test]
async fn the_worker_decodes_a_finished_recording_at_nice_19_and_records_a_quiet_outcome() {
    let d = detector(BLACK_AND_SILENT, false).await;
    d.recording("r1").await;
    d.wake.notify_one();
    let (status, reason, version, markers) = d.analysed("r1").await;
    assert_eq!(reason.as_deref(), Some("no ad break structure"));
    assert_eq!(
        (status.as_str(), version, markers),
        ("quiet", RULE_VERSION, 0)
    );
    assert_eq!(reason.as_deref(), Some("no ad break structure"));
    let (duration, cpu, wall): (i64, f64, f64) =
        sqlx::query_as("SELECT duration_ms, cpu_secs, wall_secs FROM recording_ad_state")
            .fetch_one(&d.pool)
            .await
            .unwrap();
    assert_eq!(duration, 125_000);
    assert!(cpu > 0.0 && wall > 0.0);
    // The child ran niced, on the recording, reading it only.
    let argv = d.stub.argv();
    assert!(argv.contains(&format!("file:{}", d.dir.path().join("r1.ts").display())));
    assert_eq!(argv.last().unwrap(), "pipe:3");
    assert!(!argv.iter().any(|a| a == "-y"));
    assert_eq!(d.stub.read("nice").trim(), "19");
    d.worker.stop().await;
}

#[tokio::test]
async fn the_boot_pass_catches_up_and_a_failed_analysis_is_recorded_not_retried() {
    // Recordings that finished before the worker existed.
    let stub = Stub::new("echo 'r1.ts: Invalid data found' >&2\nexit 1\n");
    let (pool, dir) = pool().await;
    for id in ["r1", "r2"] {
        let file = dir.path().join(format!("{id}.ts"));
        std::fs::write(&file, b"").unwrap();
        let stop = "2026-06-17T13:00:00.000Z";
        completed_over(&pool, id, stop, file.to_str().unwrap()).await;
    }
    // r2's file is gone.
    std::fs::remove_file(dir.path().join("r2.ts")).unwrap();
    let worker = spawn_worker(
        pool.clone(),
        stub.bin(),
        Duration::from_secs(30),
        Params::default(),
        Arc::new(|| false),
        Arc::new(Notify::new()),
    );
    wait_for(|| stub.argv().len() > 3).await;
    for _ in 0..500 {
        if state_row(&pool, "r2").await.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let (status, reason, ..) = state_row(&pool, "r1").await.unwrap();
    assert_eq!(status, "error");
    let reason = reason.unwrap();
    assert!(reason.starts_with("ffmpeg failed"), "{reason}");
    assert!(reason.contains("Invalid data found"), "{reason}");
    let (status, reason, ..) = state_row(&pool, "r2").await.unwrap();
    assert_eq!(
        (status.as_str(), reason.as_deref()),
        ("error", Some("recording file is missing"))
    );
    assert_eq!(next_pending(&pool).await.unwrap(), None);
    worker.stop().await;
}

#[tokio::test]
async fn the_worker_waits_while_a_recording_or_live_stream_runs() {
    let d = detector(BLACK_AND_SILENT, true).await;
    d.recording("r1").await;
    d.wake.notify_one();
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(state_row(&d.pool, "r1").await, None);
    assert!(d.stub.argv().is_empty(), "ffmpeg started while busy");
    d.busy.store(false, Ordering::Relaxed);
    assert_eq!(d.analysed("r1").await.0, "quiet");
    d.worker.stop().await;
}

#[tokio::test]
async fn a_decode_past_its_time_limit_is_killed_and_recorded_as_an_error() {
    let stub = Stub::new("exec sleep 30\n");
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("r.ts");
    std::fs::write(&file, b"").unwrap();
    let opts = DecodeOpts::new(stub.bin(), Duration::from_millis(300));
    let started = std::time::Instant::now();
    let err = tokio::task::spawn_blocking(move || {
        analyse(&file, &opts, &Library::default(), "r", &Params::default())
    })
    .await
    .unwrap()
    .unwrap_err();
    assert_eq!(err, "timed out after 0 s");
    assert!(started.elapsed() < Duration::from_secs(5));
}

#[tokio::test]
async fn a_paused_decode_is_stopped_and_its_pause_does_not_count_against_the_limit() {
    // The stub proves it ran to the end by exiting 0 after its output.
    let stub = Stub::new(BLACK_AND_SILENT);
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("r.ts");
    std::fs::write(&file, b"").unwrap();
    let opts = DecodeOpts::new(stub.bin(), Duration::from_secs(20));
    opts.pause.store(true, Ordering::Relaxed);
    let (pause, cancel) = (opts.pause.clone(), opts.cancel.clone());
    let task = tokio::task::spawn_blocking(move || {
        analyse(&file, &opts, &Library::default(), "r", &Params::default())
    });
    // Stopped: it cannot finish however long we wait.
    tokio::time::sleep(Duration::from_millis(1200)).await;
    assert!(!task.is_finished());
    pause.store(false, Ordering::Relaxed);
    let a = task.await.unwrap().unwrap();
    assert_eq!(a.duration_secs, 125.0);
    assert_eq!(a.detection.quiet_reason, Some("no ad break structure"));
    assert!(a.feature_bytes > 0);

    // And a cancelled decode is killed.
    let stub = Stub::new("exec sleep 30\n");
    let file = dir.path().join("r.ts");
    let opts = DecodeOpts::new(stub.bin(), Duration::from_secs(20));
    cancel.store(false, Ordering::Relaxed);
    let cancel = opts.cancel.clone();
    let task = tokio::task::spawn_blocking(move || {
        analyse(&file, &opts, &Library::default(), "r", &Params::default())
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    cancel.store(true, Ordering::Relaxed);
    assert_eq!(task.await.unwrap().unwrap_err(), "cancelled");
}

#[tokio::test]
async fn finishing_a_recording_wakes_the_detector() {
    // The recorder's own signal: a clean ffmpeg exit completes the row and
    // notifies.
    use crate::dvr::Recorder;
    let app = app().await;
    let recorder = app.state.dvr.clone().unwrap();
    let signal = recorder.finished();
    let waiter = tokio::spawn(async move { signal.notified().await });
    tokio::task::yield_now().await;
    std::fs::write(
        app.stub.dir_path().join("ctl/run"),
        ": > \"$out\"\nexit 0\n",
    )
    .unwrap();
    let rec = crate::dvr::schedule(
        &app.pool,
        &crate::dvr::NewRecording {
            channel_stream_id: 42.0,
            channel_name: "BBC One".into(),
            title: "News".into(),
            start_utc: "2020-01-01T10:00:00.000Z".into(),
            stop_utc: "2099-01-01T11:00:00.000Z".into(),
        },
        Utc::now(),
    )
    .await
    .unwrap();
    assert!(recorder.start(&rec).unwrap().is_some());
    tokio::time::timeout(Duration::from_secs(10), waiter)
        .await
        .expect("notified on completion")
        .unwrap();
    let row = crate::dvr::get_recording(&app.pool, &rec.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.status, "completed");
    let _ = &app.dir;
}

#[test]
fn the_env_switch_limit_and_threshold_are_read_with_safe_defaults() {
    use crate::config::{Config, test_config};
    let c = test_config(&[]);
    assert!(!c.ad_detect);
    assert_eq!(c.ad_detect_timeout_secs, 7200);
    assert_eq!(c.ad_detect_min_confidence, 0.8);
    let c = test_config(&[
        ("AD_DETECT", "1"),
        ("AD_DETECT_TIMEOUT_SECS", "600"),
        ("AD_DETECT_MIN_CONFIDENCE", "0.9"),
    ]);
    assert!(c.ad_detect);
    assert_eq!(
        (c.ad_detect_timeout_secs, c.ad_detect_min_confidence),
        (600, 0.9)
    );
    for bad in ["0.2", "1.5", "high"] {
        let lookup = |k: &str| match k {
            "STREAM_TOKEN_SECRET" => Some("s".repeat(40)),
            "AD_DETECT_MIN_CONFIDENCE" => Some(bad.to_string()),
            _ => None,
        };
        assert!(Config::from_lookup(lookup).is_err(), "{bad}");
    }
}

#[tokio::test]
async fn the_service_starts_a_detector_only_when_asked_to_and_with_dvr_on() {
    let opted_in = |state: &crate::api::AppState| {
        let mut state = state.clone();
        let mut config = (*state.config).clone();
        config.ad_detect = true;
        state.config = std::sync::Arc::new(config);
        state
    };
    let off = app_with("enforce", "0").await;
    assert!(spawn(&opted_in(&off.state)).is_none(), "no DVR");
    let on = app().await;
    assert!(spawn(&on.state).is_none(), "off unless AD_DETECT=1");
    let worker = spawn(&opted_in(&on.state)).expect("detector with DVR on");
    worker.stop().await;
}

#[cfg(feature = "requires-ffmpeg")]
mod real_ffmpeg;
