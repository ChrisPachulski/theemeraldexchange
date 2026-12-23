use serde_json::{Value, json};

use super::*;
use crate::testutil::*;

struct T {
    dir: tempfile::TempDir,
    st: AppState,
    app: Router,
    rec: FakeRecommender,
}

const SCHEMA: &[&str] = &[
    "CREATE TABLE media_files (id INTEGER PRIMARY KEY, duration_secs INTEGER)",
    "CREATE TABLE movies (id INTEGER PRIMARY KEY, tmdb_id INTEGER UNIQUE, title TEXT NOT NULL, \
     year INTEGER, added_at TEXT NOT NULL, file_id INTEGER NOT NULL, poster_path TEXT, \
     content_rating TEXT)",
    "CREATE TABLE shows (id INTEGER PRIMARY KEY, tmdb_id INTEGER UNIQUE, title TEXT NOT NULL, \
     year INTEGER, added_at TEXT NOT NULL, poster_path TEXT, content_rating TEXT)",
    "CREATE TABLE episodes (id INTEGER PRIMARY KEY, show_id INTEGER NOT NULL, season INTEGER, \
     episode INTEGER, file_id INTEGER NOT NULL)",
    "CREATE TABLE media_watch_state (sub TEXT NOT NULL, media_kind TEXT NOT NULL, \
     media_id INTEGER NOT NULL, position_secs INTEGER NOT NULL DEFAULT 0, duration_secs INTEGER, \
     watched_at TEXT NOT NULL, completed INTEGER NOT NULL DEFAULT 0, \
     PRIMARY KEY (sub, media_kind, media_id))",
];

/// Three movies and one three-episode show (plus a special and an
/// unidentified home video, which never appear).
const LIBRARY: &[&str] = &[
    "INSERT INTO media_files VALUES (1, 6000), (2, 7200), (3, 5400), (4, 1500), (5, 1500), \
     (6, 1500), (7, 600), (8, 300)",
    "INSERT INTO movies VALUES \
       (1, 550, 'Heist', 1999, '2026-01-01T00:00:00Z', 1, '/heist.jpg', 'R'), \
       (2, 551, 'Meadow', 2020, '2026-03-01T00:00:00Z', 2, NULL, 'PG'), \
       (3, 552, 'Orbit', 2024, '2026-02-01T00:00:00Z', 3, NULL, NULL), \
       (4, NULL, 'Home video', NULL, '2026-04-01T00:00:00Z', 8, NULL, NULL)",
    "INSERT INTO shows VALUES (10, 1399, 'Harbour', 2022, '2026-02-15T00:00:00Z', '/h.jpg', 'TV-PG')",
    "INSERT INTO episodes VALUES (100, 10, 1, 1, 4), (101, 10, 1, 2, 5), (102, 10, 2, 1, 6), \
     (103, 10, 0, 1, 7)",
];

async fn exec(dir: &tempfile::TempDir, statements: &[&str]) {
    let path = dir.path().join("media.db");
    // One connection, so a BEGIN and its COMMIT share it.
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect(&format!("sqlite://{}?mode=rwc", path.display()))
        .await
        .unwrap();
    for sql in statements {
        sqlx::query(sqlx::AssertSqlSafe(sql.to_string()))
            .execute(&pool)
            .await
            .unwrap();
    }
    pool.close().await;
}

async fn setup(local: bool, watches: &[&str]) -> T {
    setup_with(local, watches, &[("TONIGHT_SHARED_PICKER", "1")]).await
}

async fn setup_with(local: bool, watches: &[&str], extra: &[(&str, &str)]) -> T {
    let rec = FakeRecommender::start().await;
    let dir = tempfile::tempdir().unwrap();
    exec(&dir, SCHEMA).await;
    exec(&dir, LIBRARY).await;
    exec(&dir, watches).await;
    let p = |name: &str| dir.path().join(name).to_str().unwrap().to_string();
    let (media, usage) = (p("media.db"), p("usage.jsonl"));
    let mut env = vec![
        ("RECOMMENDER_URL", rec.url.as_str()),
        ("RECOMMENDER_EVENT_SECRET", "rec-secret"),
        ("USE_MEDIA_CORE", "1"),
        ("MEDIA_DB_PATH", media.as_str()),
        ("USAGE_LOG_PATH", usage.as_str()),
    ];
    env.extend(extra);
    if local {
        env.push(("USE_LOCAL_RECOMMENDER", "1"));
    }
    let st = user_state(&dir, &env).await;
    let app = crate::router(st.clone());
    T { dir, st, app, rec }
}

async fn get(t: &T, path: &str, cookie: Option<&str>) -> (StatusCode, Value) {
    let r = send(&t.app, json_req("GET", path, cookie, None)).await;
    (
        r.status,
        serde_json::from_str(&r.body).unwrap_or(Value::Null),
    )
}

/// `/api/tonight` for these members, by handle.
fn row_of(t: &T, room: &[&str]) -> String {
    let ids: Vec<String> = room.iter().map(|sub| handle(&t.st, sub)).collect();
    format!("/api/tonight?members={}", ids.join(","))
}

fn titles(body: &Value) -> Vec<&str> {
    body["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["title"].as_str().unwrap())
        .collect()
}

fn watch(sub: &str, kind: &str, id: i64, pos: i64, dur: i64, at: &str, done: i64) -> String {
    format!(
        "INSERT INTO media_watch_state VALUES ('{sub}', '{kind}', {id}, {pos}, {dur}, '{at}', {done})"
    )
}

#[tokio::test]
async fn a_room_is_the_caller_plus_active_members() {
    let t = setup(false, &[]).await;
    let alice = member(&t.st, ALICE, "alice", "user").await;
    add_member(&t.st, BOB, "bob", "user").await;

    let (status, _) = get(&t, "/api/tonight", None).await;
    assert_eq!(status, 401);
    let (status, body) = get(&t, "/api/tonight", Some(&alice)).await;
    assert_eq!(status, 200);
    let (a, b) = (handle(&t.st, ALICE), handle(&t.st, BOB));
    assert_eq!(body["room"], json!([a]));
    assert_eq!(
        body["household"],
        json!([{ "id": a, "name": "alice" }, { "id": b, "name": "bob" }])
    );

    let (status, body) = get(&t, &row_of(&t, &[BOB, ALICE]), Some(&alice)).await;
    assert_eq!((status, &body["room"]), (StatusCode::OK, &json!([a, b])));

    let (status, body) = get(&t, &row_of(&t, &[BOB]), Some(&alice)).await;
    assert_eq!(
        (status, &body["error"]),
        (StatusCode::FORBIDDEN, &json!("room_without_caller"))
    );
    // A stranger's handle, and a member's sub in place of a handle.
    for other in [handle(&t.st, "plex:424242"), BOB.to_string()] {
        let path = format!("/api/tonight?members={a},{other}");
        let (status, body) = get(&t, &path, Some(&alice)).await;
        assert_eq!(
            (status, &body["error"]),
            (StatusCode::FORBIDDEN, &json!("unknown_member"))
        );
    }

    sqlx::query("UPDATE members SET revoked_at = '2026-01-01T00:00:00Z' WHERE sub = ?")
        .bind(BOB)
        .execute(&t.st.auth.pool)
        .await
        .unwrap();
    let (status, _) = get(&t, &row_of(&t, &[ALICE, BOB]), Some(&alice)).await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "a revoked member is not in the household"
    );
}

#[tokio::test]
async fn members_do_not_see_each_other_until_the_owner_says_so() {
    let t = setup_with(false, &[], &[]).await;
    let alice = member(&t.st, ALICE, "alice", "user").await;
    let admin = member(&t.st, ADMIN, "admin", "admin").await;
    add_member(&t.st, BOB, "bob", "user").await;
    let names = |body: &Value| -> Vec<String> {
        let people = body["household"].as_array().unwrap();
        people
            .iter()
            .map(|p| p["name"].as_str().unwrap().to_string())
            .collect()
    };

    let (status, body) = get(&t, "/api/tonight", Some(&alice)).await;
    assert_eq!(
        (status, names(&body)),
        (StatusCode::OK, vec!["alice".into()])
    );
    // Knowing a handle is not enough, for the row or for its event.
    let (status, body) = get(&t, &row_of(&t, &[ALICE, BOB]), Some(&alice)).await;
    assert_eq!(
        (status, &body["error"]),
        (StatusCode::FORBIDDEN, &json!("unknown_member"))
    );
    let play = json!({ "kind": "movie", "mediaKind": "movie", "tmdbId": 550, "mediaId": 1,
        "room": [handle(&t.st, ALICE), handle(&t.st, BOB)] });
    let r = send(
        &t.app,
        json_req("POST", "/api/tonight/event", Some(&alice), Some(&play)),
    )
    .await;
    assert_eq!(r.status, 403);

    // The owner still plans for the room.
    let (status, body) = get(&t, &row_of(&t, &[ADMIN, BOB]), Some(&admin)).await;
    assert_eq!(status, 200);
    assert_eq!(names(&body), ["admin", "alice", "bob"]);
}

#[tokio::test]
async fn the_browser_never_sees_another_members_sub() {
    let t = setup(false, &[]).await;
    let alice = member(&t.st, ALICE, "alice", "user").await;
    add_member(&t.st, BOB, "bob", "user").await;
    for path in ["/api/tonight".to_string(), row_of(&t, &[ALICE, BOB])] {
        let r = send(&t.app, json_req("GET", &path, Some(&alice), None)).await;
        assert_eq!(r.status, 200);
        let id = BOB.split(':').next_back().unwrap();
        assert!(!r.body.contains(BOB) && !r.body.contains(id), "{}", r.body);
        assert!(!r.body.contains(ALICE), "{}", r.body);
    }
    // Stable on one server, different per member, and keyed by its secret.
    assert_eq!(handle(&t.st, BOB), handle(&t.st, BOB));
    assert_ne!(handle(&t.st, BOB), handle(&t.st, ALICE));
    assert_eq!(handle(&t.st, BOB).len(), 22);
    let mut other = t.st.clone();
    let mut config = (*other.config).clone();
    config.auth.session_secret = "another-server-secret-placeholder-xxxxxxxxxx".into();
    other.config = config.into();
    assert_ne!(handle(&other, BOB), handle(&t.st, BOB));
}

#[tokio::test]
async fn without_the_recommender_the_row_is_recently_added_and_unwatched() {
    let done = "2026-05-01T20:00:00Z";
    let t = setup(
        false,
        &[
            // Alice finished Meadow and the first Harbour episode, and is
            // 40 minutes into Heist.
            &watch(ALICE, "movie", 2, 7200, 7200, done, 1),
            &watch(ALICE, "episode", 100, 1500, 1500, done, 1),
            &watch(ALICE, "movie", 1, 2400, 6000, done, 0),
        ],
    )
    .await;
    let alice = member(&t.st, ALICE, "alice", "user").await;
    capture_logs();
    let (status, body) = get(&t, "/api/tonight", Some(&alice)).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["source"], "recent");
    // Newest add first; the finished movie and the unidentified one are out.
    assert_eq!(titles(&body), vec!["Harbour", "Orbit", "Heist"]);
    let show = &body["items"][0];
    assert_eq!(show["reason"], "recently added");
    assert_eq!(
        show["play"],
        json!({ "mediaKind": "episode", "mediaId": 101, "season": 1, "episode": 2,
                "positionSecs": 0, "durationSecs": 1500 })
    );
    let heist = &body["items"][2];
    assert_eq!(heist["play"]["positionSecs"], 2400);
    assert_eq!(
        (&heist["resume"], &heist["posterPath"]),
        (&json!(true), &json!("/heist.jpg"))
    );
    assert!(logs().contains("recommender_disabled"), "{}", logs());
    assert!(
        t.rec.settle().await.is_empty(),
        "the sidecar is never called"
    );
}

#[tokio::test]
async fn the_recommender_orders_the_row_and_sees_the_rooms_watch_state() {
    let done = "2026-05-01T20:00:00Z";
    let t = setup(
        true,
        &[
            &watch(ALICE, "episode", 100, 1500, 1500, done, 1),
            &watch(BOB, "movie", 2, 7200, 7200, done, 1),
            &watch(ALICE, "movie", 1, 2400, 6000, done, 0),
        ],
    )
    .await;
    let alice = member(&t.st, ALICE, "alice", "user").await;
    add_member(&t.st, BOB, "bob", "user").await;
    let ranked = json!({ "items": [
        { "tmdb_id": 1399, "kind": "tv", "score": 0.9, "reason": "next up · S1 E1",
          "resume": true, "season": 1, "episode": 1 },
        { "tmdb_id": 550, "kind": "movie", "score": 0.5, "reason": "resume · 60 min left",
          "resume": true },
        { "tmdb_id": 999999, "kind": "movie", "score": 0.1, "reason": "not ours" },
    ] });
    t.rec.fail("/tonight", 200, &ranked.to_string());
    capture_logs();
    // 20:30 on Tuesday 2026-12-22 for a client five hours behind UTC.
    let path = format!("{}&n=5&tz=300", row_of(&t, &[ALICE, BOB]));
    let (status, body) = get(&t, &path, Some(&alice)).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["source"], "recommender");
    assert_eq!(
        titles(&body),
        vec!["Harbour", "Heist"],
        "an unknown id is dropped"
    );
    // The room's episode (Bob has not started) is S1 E1, not Alice's S1 E2.
    assert_eq!(body["items"][0]["play"]["mediaId"], 100);
    assert_eq!(body["items"][0]["reason"], "next up · S1 E1");
    assert_eq!(body["items"][1]["play"]["positionSecs"], 2400);
    assert!(logs().contains("path=\"recommender\""), "{}", logs());

    let calls = t.rec.settle().await;
    let call = calls.iter().find(|c| c.path == "/tonight").unwrap();
    assert_eq!(call.secret.as_deref(), Some("rec-secret"));
    assert!(call.bearer.is_some(), "the caller's principal rides along");
    let sent = &call.body;
    assert_eq!(sent["members"], json!([ALICE, BOB]));
    assert_eq!(sent["n"], 5);
    assert!(sent["local_hour"].as_u64().unwrap() < 24 && sent["weekday"].as_u64().unwrap() < 7);
    let cand = |id: i64| {
        sent["candidates"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["tmdb_id"] == id)
            .unwrap()
            .clone()
    };
    assert_eq!(sent["candidates"].as_array().unwrap().len(), 4);
    let heist = cand(550);
    assert_eq!(heist["runtime_min"], 100.0);
    assert_eq!(heist["added_at"], 1_767_225_600);
    assert_eq!(heist["members"][ALICE]["progress"], 0.4);
    assert_eq!(heist["members"][ALICE]["watched"], false);
    assert!(heist["members"].get(BOB).is_none(), "untouched by Bob");
    assert_eq!(cand(551)["members"][BOB]["watched"], true);
    let show = cand(1399);
    assert_eq!(
        (
            &show["members"][ALICE]["season"],
            &show["members"][ALICE]["episode"]
        ),
        (&json!(1), &json!(2))
    );
    assert_eq!(show["members"][ALICE]["started"], true);
    assert_eq!(show["members"][BOB]["episode"], 1);
    assert_eq!(show["members"][BOB]["started"], false);
    assert_eq!(show["runtime_min"], 25.0);

    // The body is the contract with the recommender, whose own tests post
    // this same file to its /tonight. Only the clock varies.
    let mut contract = sent.clone();
    for key in ["now", "local_hour", "local_minute", "weekday"] {
        contract[key] = json!(0);
    }
    let want: Value = serde_json::from_str(include_str!(
        "../../../recommender/tests/fixtures/tonight-request.json"
    ))
    .unwrap();
    assert_eq!(contract, want, "the fixture should read: {contract}");
}

#[tokio::test]
async fn a_failing_recommender_falls_back_and_says_so() {
    let t = setup(true, &[]).await;
    let alice = member(&t.st, ALICE, "alice", "user").await;
    t.rec.fail("/tonight", 500, "boom");
    capture_logs();
    let (status, body) = get(&t, "/api/tonight?n=2", Some(&alice)).await;
    assert_eq!(status, 200);
    assert_eq!(body["source"], "recent");
    assert_eq!(titles(&body), vec!["Meadow", "Harbour"]);
    assert!(logs().contains("recommender_error"), "{}", logs());

    // An answer that is not the contract is an error too, not an empty row.
    t.rec.fail("/tonight", 200, "{\"items\": 7}");
    let (_, body) = get(&t, "/api/tonight", Some(&alice)).await;
    assert_eq!(body["source"], "recent");
    assert_eq!(titles(&body).len(), 4);
}

#[tokio::test]
async fn a_capped_member_in_the_room_caps_the_row() {
    let t = setup(false, &[]).await;
    let alice = member(&t.st, ALICE, "alice", "user").await;
    add_member(&t.st, BOB, "bob", "user").await;
    let policy = crate::stores::Policy {
        max_content_rating: Some("PG".into()),
        ..Default::default()
    };
    t.st.stores.policies.set(BOB, policy).await.unwrap();
    let (_, body) = get(&t, "/api/tonight", Some(&alice)).await;
    assert_eq!(titles(&body).len(), 4, "Alice alone has no cap");
    let (_, body) = get(&t, &row_of(&t, &[ALICE, BOB]), Some(&alice)).await;
    // R is over the cap and an unrated title fails closed.
    assert_eq!(titles(&body), vec!["Meadow", "Harbour"]);
}

async fn events(t: &T) -> Vec<Value> {
    let path = t.dir.path().join("tonight-events.jsonl");
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

#[tokio::test]
async fn a_play_from_the_row_is_stored_with_its_room() {
    let t = setup(false, &[]).await;
    let alice = member(&t.st, ALICE, "alice", "user").await;
    add_member(&t.st, BOB, "bob", "user").await;
    let post = |body: Value, cookie: Option<String>| {
        let app = t.app.clone();
        async move {
            let req = json_req("POST", "/api/tonight/event", cookie.as_deref(), Some(&body));
            send(&app, req).await.status
        }
    };
    let (a, b) = (handle(&t.st, ALICE), handle(&t.st, BOB));
    let play = json!({ "kind": "tv", "tmdbId": 1399, "mediaKind": "episode", "mediaId": 101,
                       "room": [a, b], "rank": 0, "source": "recommender", "tz": 300 });
    assert_eq!(post(play.clone(), None).await, 401);
    assert_eq!(post(play.clone(), Some(alice.clone())).await, 200);
    for bad in [
        json!({ "kind": "music", "tmdbId": 1, "mediaKind": "movie", "mediaId": 1 }),
        json!({ "kind": "movie", "tmdbId": 0, "mediaKind": "movie", "mediaId": 1 }),
        json!({ "kind": "movie", "tmdbId": 1, "mediaKind": "track", "mediaId": 1 }),
    ] {
        assert_eq!(post(bad, Some(alice.clone())).await, 400);
    }
    let mut without_me = play.clone();
    without_me["room"] = json!([b]);
    assert_eq!(post(without_me, Some(alice.clone())).await, 403);
    let mut by_sub = play.clone();
    by_sub["room"] = json!([ALICE, BOB]);
    assert_eq!(post(by_sub, Some(alice.clone())).await, 403);

    // Any playback grant lands in the same log, as the denominator.
    playback_started(&t.st, ALICE, "episode", "101");
    playback_started(&t.st, ALICE, "track", "5");
    tokio::time::sleep(Duration::from_millis(100)).await;

    let lines = events(&t).await;
    assert_eq!(lines.len(), 2, "{lines:?}");
    let row = &lines[0];
    assert_eq!(row["event"], "row_play");
    assert_eq!(row["sub"], ALICE);
    assert_eq!(row["room"], json!([ALICE, BOB]));
    assert_eq!(
        (&row["kind"], &row["tmdb_id"], &row["media_id"]),
        (&json!("tv"), &json!(1399), &json!(101))
    );
    assert_eq!(
        (&row["rank"], &row["source"]),
        (&json!(0), &json!("recommender"))
    );
    assert!(row["evening"].as_str().unwrap().len() == 10 && row["ts"].is_string());
    assert_eq!(
        (
            &lines[1]["event"],
            &lines[1]["media_kind"],
            &lines[1]["media_id"]
        ),
        (&json!("playback_start"), &json!("episode"), &json!(101))
    );
}

#[test]
fn the_evening_and_the_clock_follow_the_clients_zone() {
    let at = |s: &str| chrono::DateTime::parse_from_rfc3339(s).unwrap().to_utc();
    let day = |now, tz| evening(now, tz).to_string();
    // 01:30 UTC on Wednesday is 20:30 on Tuesday five hours west.
    let c = Clock::at(at("2026-12-23T01:30:00Z"), Some(300));
    assert_eq!((c.hour, c.minute, c.weekday), (20, 30, 1));
    assert_eq!(day(at("2026-12-23T01:30:00Z"), Some(300)), "2026-12-22");
    // Half past midnight still belongs to the evening before.
    assert_eq!(day(at("2026-12-23T05:30:00Z"), Some(300)), "2026-12-22");
    assert_eq!(day(at("2026-12-23T23:00:00Z"), Some(300)), "2026-12-23");
    // A nonsense offset is ignored.
    assert_eq!(
        Clock::at(at("2026-12-23T01:30:00Z"), Some(99_999)).now,
        c.now
    );
}

fn start(sub: &str, ts: &str, id: i64) -> String {
    json!({ "ts": ts, "event": "playback_start", "sub": sub, "media_kind": "movie",
            "media_id": id })
    .to_string()
}

fn row_play(sub: &str, ts: &str, id: i64) -> String {
    json!({ "ts": ts, "event": "row_play", "sub": sub, "room": [sub], "kind": "movie",
            "tmdb_id": 550, "media_kind": "movie", "media_id": id, "rank": 0 })
    .to_string()
}

#[test]
fn an_evening_counts_once_and_by_how_it_started() {
    let now = chrono::DateTime::parse_from_rfc3339("2026-12-23T12:00:00Z")
        .unwrap()
        .to_utc();
    // A client five hours behind UTC: its evenings run 22:00Z to 10:00Z.
    let share = |lines: &[String]| share_of(lines, now, Some(300), 30);
    let empty = share(&[]);
    assert_eq!(
        (empty.evening_sessions, empty.share, empty.lo),
        (0, None, None)
    );

    let lines = [
        // Alice, 20 Dec: from the row, then something else past midnight.
        row_play(ALICE, "2026-12-21T01:00:00Z", 1),
        start(ALICE, "2026-12-21T01:00:09Z", 1),
        start(ALICE, "2026-12-21T06:00:00Z", 2),
        // Alice, 21 Dec: the row only as her second pick.
        start(ALICE, "2026-12-22T00:00:00Z", 3),
        row_play(ALICE, "2026-12-22T02:00:00Z", 1),
        start(ALICE, "2026-12-22T02:00:05Z", 1),
        // Bob, 20 Dec: Alice's row play of the same movie is not his.
        start(BOB, "2026-12-21T01:00:30Z", 1),
        // Bob, 21 Dec: he pressed play in the row, but on another title, and
        // on this one long before.
        row_play(BOB, "2026-12-22T01:00:00Z", 2),
        row_play(BOB, "2026-12-22T00:30:00Z", 1),
        start(BOB, "2026-12-22T01:00:10Z", 1),
        // Bob, 22 Dec: the grant's line can come first.
        start(BOB, "2026-12-23T01:00:00Z", 2),
        row_play(BOB, "2026-12-23T01:00:02Z", 2),
        // Not evenings: 16:59 local; a row play whose grant never came; an
        // evening before the window; junk.
        start(ALICE, "2026-12-19T21:59:00Z", 1),
        row_play(ALICE, "2026-12-19T01:00:00Z", 1),
        start(ALICE, "2026-11-21T01:00:00Z", 1),
        "not json".into(),
    ];
    let s = share(&lines);
    assert_eq!((s.evening_sessions, s.started_from_row), (5, 2));
    assert_eq!(s.share, Some(0.4));
    // The textbook Wilson interval for 2 of 5.
    assert!((s.lo.unwrap() - 0.1176).abs() < 1e-3 && (s.hi.unwrap() - 0.7693).abs() < 1e-3);
    // The log is read newest first; the order does not matter.
    let mut reversed = lines.to_vec();
    reversed.reverse();
    assert_eq!(share(&reversed), s);
}

#[tokio::test]
async fn the_admin_metrics_carry_the_live_share() {
    let t = setup(true, &[]).await;
    let admin = member(&t.st, ADMIN, "admin", "admin").await;
    // Just after 20:00 on the clock the request names, whatever the time is.
    let now = chrono::Utc::now();
    let tz = {
        use chrono::Timelike;
        let minutes = i64::from(now.hour() * 60 + now.minute()) - 20 * 60;
        if minutes < -14 * 60 {
            minutes + 24 * 60
        } else {
            minutes
        }
    };
    let ts = now.to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    for line in [
        row_play(ADMIN, &ts, 1),
        start(ADMIN, &ts, 1),
        start(BOB, &ts, 2),
    ] {
        t.st.tonight.events.append(&line).await.unwrap();
    }
    let path = format!("/api/recommender/metrics?windowDays=7&tz={tz}");
    let (status, body) = get(&t, &path, Some(&admin)).await;
    assert_eq!(status, 200);
    assert_eq!(body["window_days"], 7);
    let live = &body["tonight"];
    assert_eq!(
        (
            &live["evening_sessions"],
            &live["started_from_row"],
            &live["share"]
        ),
        (&json!(2), &json!(1), &json!(0.5)),
        "{live}"
    );
    assert!(!body.to_string().contains(ADMIN) && !body.to_string().contains(BOB));
}

#[tokio::test]
async fn watch_history_reaches_the_recommender_once() {
    let t = setup(
        true,
        &[
            &watch(ALICE, "movie", 1, 6000, 6000, "2026-01-05T21:00:00Z", 1),
            // 10% of a movie is not a watch; half an episode is.
            &watch(ALICE, "movie", 2, 720, 7200, "2026-01-06T21:00:00Z", 0),
            &watch(
                ALICE,
                "episode",
                100,
                750,
                1500,
                "2026-01-07T21:00:00+00:00",
                0,
            ),
            &watch(
                ALICE,
                "episode",
                101,
                1500,
                1500,
                "2026-01-08T21:00:00.123Z",
                1,
            ),
            &watch(BOB, "movie", 3, 5400, 5400, "2026-01-09T21:00:00Z", 1),
            // Someone who is not (or no longer) a member.
            &watch(
                "plex:424242",
                "movie",
                1,
                6000,
                6000,
                "2026-01-10T21:00:00Z",
                1,
            ),
        ],
    )
    .await;
    add_member(&t.st, ALICE, "alice", "user").await;
    add_member(&t.st, BOB, "bob", "user").await;
    let mut cursor = Cursor::default();

    // A recommender that is down leaves the cursor where it was.
    t.rec.fail("/tonight/watched", 503, "down");
    assert!(reconcile_once(&t.st, &mut cursor).await.is_err());
    assert_eq!(cursor, Cursor::default());
    t.rec.settle().await;

    t.rec
        .fail("/tonight/watched", 200, "{\"ok\":true,\"inserted\":1}");
    let pass = reconcile_once(&t.st, &mut cursor).await.unwrap();
    assert_eq!(
        pass,
        Pass {
            sent: 3,
            skipped: 1,
            full: false
        }
    );
    let calls = t.rec.settle().await;
    assert_eq!(calls.len(), 2, "one batch per member");
    let alice = calls.iter().find(|c| c.body["sub"] == ALICE).unwrap();
    assert_eq!(alice.path, "/tonight/watched");
    assert_eq!(
        alice.body["items"],
        json!([
            { "kind": "movie", "tmdb_id": 550, "ts": "2026-01-05T21:00:00Z" },
            { "kind": "tv", "tmdb_id": 1399, "ts": "2026-01-08T21:00:00Z" },
        ])
    );
    // Each batch is signed as the member it belongs to.
    let secret =
        t.st.config
            .auth
            .internal_principal_secret
            .as_deref()
            .unwrap();
    let key = emerald_contracts::hkdf::derive_key(
        secret.as_bytes(),
        emerald_contracts::hkdf::INFO_INTERNAL_PRINCIPAL,
    );
    let keys = HashMap::from([(
        emerald_contracts::internal_principal::DEFAULT_KID.to_string(),
        key,
    )]);
    for call in &calls {
        let claims =
            emerald_contracts::internal_principal::decrypt(&keys, call.bearer.as_deref().unwrap())
                .unwrap();
        assert_eq!(json!(claims.sub), call.body["sub"]);
    }
    let bob = calls.iter().find(|c| c.body["sub"] == BOB).unwrap();
    assert_eq!(bob.body["items"][0]["tmdb_id"], 552);

    // Nothing new: nothing sent.
    let pass = reconcile_once(&t.st, &mut cursor).await.unwrap();
    assert_eq!(pass, Pass::default());
    assert!(t.rec.settle().await.is_empty());

    // A later play is picked up by the next pass.
    exec(
        &t.dir,
        &[&watch(
            BOB,
            "movie",
            2,
            7200,
            7200,
            "2026-02-01T21:00:00Z",
            1,
        )],
    )
    .await;
    let pass = reconcile_once(&t.st, &mut cursor).await.unwrap();
    assert_eq!((pass.sent, pass.full), (1, false));
}

#[tokio::test]
async fn a_long_history_drains_a_page_at_a_time() {
    let t = setup(true, &[]).await;
    add_member(&t.st, ALICE, "alice", "user").await;
    // 620 finished movies, all imported in the same second (a Plex import).
    let mut sql = vec!["BEGIN".to_string()];
    for i in 0..620 {
        let id = 1000 + i;
        sql.push(format!("INSERT INTO media_files VALUES ({id}, 6000)"));
        sql.push(format!(
            "INSERT INTO movies VALUES ({id}, {id}, 'm{i}', 2000, '2026-01-01T00:00:00Z', {id}, NULL, NULL)"
        ));
        sql.push(watch(
            ALICE,
            "movie",
            id,
            6000,
            6000,
            "2026-01-05T21:00:00Z",
            1,
        ));
    }
    sql.push("COMMIT".into());
    let refs: Vec<&str> = sql.iter().map(String::as_str).collect();
    exec(&t.dir, &refs).await;
    t.rec.fail("/tonight/watched", 200, "{\"ok\":true}");
    let mut cursor = Cursor::default();
    let first = reconcile_once(&t.st, &mut cursor).await.unwrap();
    assert_eq!((first.sent, first.full), (500, true));
    let second = reconcile_once(&t.st, &mut cursor).await.unwrap();
    assert_eq!((second.sent, second.full), (120, false));
    let calls = t.rec.settle().await;
    let sent: HashSet<i64> = calls
        .iter()
        .flat_map(|c| c.body["items"].as_array().unwrap().clone())
        .map(|i| i["tmdb_id"].as_i64().unwrap())
        .collect();
    assert_eq!(sent.len(), 620, "every title exactly once across the pages");
    assert!(
        calls
            .iter()
            .all(|c| c.body["items"].as_array().unwrap().len() <= 500)
    );
}

#[tokio::test]
async fn the_reconcile_only_runs_with_both_services() {
    let t = setup(false, &[]).await;
    assert!(spawn_reconcile(t.st.clone()).is_none());
    let t = setup(true, &[]).await;
    let task = spawn_reconcile(t.st.clone()).expect("library and recommender are on");
    task.abort();
}
