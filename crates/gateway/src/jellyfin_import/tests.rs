use std::sync::{Arc, Mutex};

use axum::extract::Query;
use axum::http::HeaderMap;
use axum::routing::get;

use super::*;
use crate::testutil::{ADMIN, ALICE, BOB, json_req, member, send, user_state};

macro_rules! fixture {
    ($name:literal) => {
        include_str!(concat!(
            "../../../media-core/tests/fixtures/jellyfin/",
            $name
        ))
    };
}

const KEY: &str = "0123456789abcdef0123456789abcdef";
const PATH: &str = "/api/admin/import/jellyfin";

type Asked = Arc<Mutex<Vec<Vec<(String, String)>>>>;

/// A stand-in for Jellyfin on loopback, under a path, that hands out at most
/// two items a page and everything to every user.
async fn fake() -> (String, Asked) {
    let asked = Asked::default();
    let log = asked.clone();
    let signed_in = |h: &HeaderMap| {
        h.get("authorization")
            .is_some_and(|v| v == format!("MediaBrowser Token=\"{KEY}\"").as_str())
    };
    let users = move |h: HeaderMap| async move {
        match signed_in(&h) {
            true => {
                Json(serde_json::from_str::<Value>(fixture!("users.json")).unwrap()).into_response()
            }
            false => StatusCode::UNAUTHORIZED.into_response(),
        }
    };
    let items = move |h: HeaderMap, Query(q): Query<Vec<(String, String)>>| async move {
        if !signed_in(&h) {
            return StatusCode::UNAUTHORIZED.into_response();
        }
        let has = |k: &str, v: &str| q.iter().any(|(a, b)| a == k && b == v);
        let text = if has("includeItemTypes", "Series") {
            fixture!("series.json")
        } else if has("isPlayed", "true") {
            fixture!("played.json")
        } else if has("filters", "IsResumable") {
            fixture!("resumable.json")
        } else if has("isFavorite", "true") {
            fixture!("favorites.json")
        } else {
            return StatusCode::BAD_REQUEST.into_response();
        };
        let start: usize = q
            .iter()
            .find(|(k, _)| k == "startIndex")
            .and_then(|(_, v)| v.parse().ok())
            .unwrap();
        let mut page: Value = serde_json::from_str(text).unwrap();
        let all = page["Items"].as_array().unwrap().clone();
        page["Items"] = all.into_iter().skip(start).take(2).collect();
        page["StartIndex"] = start.into();
        log.lock().unwrap().push(q);
        Json(page).into_response()
    };
    let app = Router::new()
        .route("/jellyfin/Users", get(users))
        .route("/jellyfin/Items", get(items));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/jellyfin/", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (base, asked)
}

struct House {
    dir: tempfile::TempDir,
    st: AppState,
    app: Router,
    admin: String,
    media: sqlx::SqlitePool,
}

async fn house() -> House {
    house_with(&[]).await
}

async fn house_with(extra: &[(&str, &str)]) -> House {
    let dir = tempfile::tempdir().unwrap();
    let path = |n: &str| dir.path().join(n).to_str().unwrap().to_string();
    let (db, backups) = (path("media.db"), path("backups"));
    let media = media_core::db::Db::connect(&db).await.unwrap().pool;
    sqlx::raw_sql(fixture!("library.sql"))
        .execute(&media)
        .await
        .unwrap();
    let env = [
        ("MEDIA_DB_PATH", db.as_str()),
        ("DB_BACKUP_DIR", backups.as_str()),
    ];
    let st = user_state(&dir, &[&env, extra].concat()).await;
    let admin = member(&st, ADMIN, "robin", "admin").await;
    House {
        app: crate::router(st.clone()),
        dir,
        st,
        admin,
        media,
    }
}

impl House {
    async fn ask(&self, body: Value) -> (u16, Value) {
        let req = json_req("POST", PATH, Some(&self.admin), Some(&body));
        let res = send(&self.app, req).await;
        assert!(!res.body.contains(KEY), "{}", res.body);
        (
            res.status.as_u16(),
            serde_json::from_str(&res.body).unwrap(),
        )
    }

    async fn watched(&self) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM media_watch_state")
            .fetch_one(&self.media)
            .await
            .unwrap()
    }
}

/// Every test takes its turn: the route allows one import at a time.
static TURN: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[tokio::test]
async fn it_reports_until_told_to_apply_and_then_adds_once() {
    let _turn = TURN.lock().await;
    let h = house().await;
    let (base, asked) = fake().await;

    // With nobody named: who is there, on both sides.
    let (status, body) = h.ask(json!({"base_url": base, "api_key": KEY})).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["jellyfin_users"][1]["name"], "Kim");
    assert_eq!(body["jellyfin_users"][1]["member"], Value::Null);
    assert_eq!(body["members"][0], json!({"sub": ADMIN, "name": "robin"}));
    assert_eq!(body["results"], json!([]));
    assert!(asked.lock().unwrap().is_empty());

    // old_positions: the fixture's dates are fixed and the clock is not.
    let mut ask = json!({
        "base_url": base, "api_key": KEY, "old_positions": true,
        "users": [{"jellyfin": "robin", "member": ADMIN}],
    });
    let (status, dry) = h.ask(ask.clone()).await;
    assert_eq!(status, 200, "{dry}");
    assert_eq!(
        (&dry["applied"], &dry["backup"]),
        (&json!(false), &Value::Null)
    );
    assert_eq!(dry["jellyfin_users"][0]["member"], ADMIN);
    let result = &dry["results"][0];
    assert_eq!(
        result["watch"],
        json!({
            "titles": 11, "matched": 5, "mark_watched": 4, "resume": 2,
            "already_imported": 0, "kept_newer_here": 0, "old_positions_left_out": 0,
        })
    );
    assert_eq!(
        result["watchlist"],
        json!({
            "add": [
                {"kind": "tv", "id": 371980, "title": "Severance"},
                {"kind": "movie", "id": 949, "title": "Heat"},
            ],
            "already_there": 0,
        })
    );
    assert_eq!(result["unmatched"].as_array().unwrap().len(), 9);
    assert_eq!(
        result["unmatched"][0],
        json!({
            "what": "watch", "kind": "Episode", "title": "Elsewhere", "year": null,
            "season": 1, "episode": 1, "reason": "not_here",
            "detail": "no title here has its TMDB, TheTVDB or IMDb id (or it is not scanned yet)",
        })
    );
    assert_eq!(h.watched().await, 0);
    assert!(
        h.st.stores
            .watchlist
            .user(ADMIN)
            .await
            .unwrap()
            .tv
            .is_empty()
    );
    assert!(!h.dir.path().join("backups").exists());

    // For the named user only, and page by page.
    let asked = std::mem::take(&mut *asked.lock().unwrap());
    let all = |k: &str| -> Vec<&str> {
        asked
            .iter()
            .flatten()
            .filter(|(a, _)| a == k)
            .map(|(_, v)| v.as_str())
            .collect()
    };
    assert!(all("userId").iter().all(|u| u.ends_with("a1")));
    assert_eq!(
        all("startIndex"),
        ["0", "2", "0", "2", "4", "6", "8", "0", "0", "2"]
    );

    ask["apply"] = json!(true);
    let (status, done) = h.ask(ask.clone()).await;
    assert_eq!(status, 200, "{done}");
    assert_eq!(done["applied"], true);
    assert_eq!(done["results"], dry["results"]);
    assert!(Path::new(done["backup"].as_str().unwrap()).is_file());
    assert_eq!(h.watched().await, 6);
    let list = h.st.stores.watchlist.user(ADMIN).await.unwrap();
    assert_eq!((list.tv[0].id, list.movie[0].id), (371980, 949));
    assert_eq!(list.movie[0].poster_path.as_deref(), Some("/heat.jpg"));

    let (_, again) = h.ask(ask).await;
    let watch = &again["results"][0]["watch"];
    assert_eq!(
        (
            &watch["mark_watched"],
            &watch["resume"],
            &watch["already_imported"]
        ),
        (&json!(0), &json!(0), &json!(6))
    );
    assert_eq!(
        again["results"][0]["watchlist"],
        json!({"add": [], "already_there": 2})
    );
}

#[tokio::test]
async fn only_an_admin_may_and_nobody_is_guessed() {
    let _turn = TURN.lock().await;
    let h = house().await;
    let (base, _) = fake().await;
    let alice = member(&h.st, ALICE, "alice", "user").await;
    for (cookie, want) in [(None, 401), (Some(alice.as_str()), 403)] {
        let body = json!({"base_url": base, "api_key": KEY});
        let res = send(&h.app, json_req("POST", PATH, cookie, Some(&body))).await;
        assert_eq!(res.status, want);
    }
    sqlx::query("UPDATE members SET revoked_at = 't' WHERE sub = ?")
        .bind(ALICE)
        .execute(&h.st.auth.pool)
        .await
        .unwrap();
    member(&h.st, BOB, "bob", "user").await;
    let pair = |a: &str, b: &str| json!({"jellyfin": a, "member": b});
    for (users, want) in [
        (json!([]), "users_required"),
        (json!([pair("nobody", ADMIN)]), "unknown_jellyfin_user"),
        // A member's name is not enough, and a revoked one gets nothing.
        (json!([pair("Kim", "bob")]), "unknown_member"),
        (json!([pair("Kim", ALICE)]), "unknown_member"),
        (
            json!([pair("Kim", BOB), pair("Robin", BOB)]),
            "member_named_twice",
        ),
        (
            json!([pair("Kim", BOB), pair("KIM", ADMIN)]),
            "jellyfin_user_named_twice",
        ),
    ] {
        let ask = json!({"base_url": base, "api_key": KEY, "users": users, "apply": true});
        assert_eq!(h.ask(ask).await, (400, json!({"error": want})));
    }
    assert_eq!(h.watched().await, 0);
}

#[tokio::test]
async fn a_bad_address_key_or_server_says_which() {
    let _turn = TURN.lock().await;
    let h = house().await;
    let (base, _) = fake().await;
    let root = base.trim_end_matches("jellyfin/").to_string();
    for (base, key, want) in [
        ("ftp://jf", KEY, (400, "invalid_base_url")),
        ("http://a:b@jf", KEY, (400, "invalid_base_url")),
        (&base, "a\"b", (400, "invalid_api_key")),
        (&base, "wrong", (502, "jellyfin_auth_failed")),
        (&root, KEY, (502, "jellyfin_error")),
        ("http://127.0.0.1:9", KEY, (502, "jellyfin_unreachable")),
    ] {
        let (status, body) = h.ask(json!({"base_url": base, "api_key": key})).await;
        assert_eq!((status, body["error"].as_str().unwrap()), want);
    }
    let (status, body) = h.ask(json!({"api_key": KEY})).await;
    assert_eq!((status, body), (400, json!({"error": "invalid_body"})));
}

/// From here on nothing opens media.db for writing. Connections that are
/// already open, media-core's, still do. False as root, who writes anyway.
#[cfg(unix)]
fn read_only(h: &House) -> bool {
    use std::os::unix::fs::PermissionsExt;
    let db = h.dir.path().join("media.db");
    std::fs::set_permissions(&db, std::fs::Permissions::from_mode(0o444)).unwrap();
    std::fs::OpenOptions::new().append(true).open(&db).is_err()
}

/// The five-container install: this process may read media.db, and media-core,
/// across the internal channel, writes it.
#[cfg(unix)]
#[tokio::test]
async fn media_core_writes_what_this_process_may_only_read() {
    use crate::proxy::room_test::{listen, serve_media_core_over};
    let _turn = TURN.lock().await;
    let (listener, url) = listen().await;
    let h = house_with(&[("USE_MEDIA_CORE", "1"), ("MEDIA_CORE_URL", &url)]).await;
    let pool = h.media.clone();
    let db = h.dir.path().join("media.db");
    let db = db.to_str().unwrap();
    serve_media_core_over(
        listener,
        h.dir.path(),
        None,
        media_core::db::Db { pool },
        db,
    );
    if !read_only(&h) {
        return;
    }
    let (base, _) = fake().await;
    let mut ask = json!({
        "base_url": base, "api_key": KEY, "old_positions": true,
        "users": [{"jellyfin": "Robin", "member": ADMIN}],
    });
    let (status, dry) = h.ask(ask.clone()).await;
    assert_eq!(status, 200, "{dry}");
    assert_eq!(h.watched().await, 0);

    ask["apply"] = json!(true);
    let (status, done) = h.ask(ask.clone()).await;
    assert_eq!(status, 200, "{done}");
    assert_eq!(done["results"], dry["results"]);
    assert_eq!(h.watched().await, 6);
    let list = h.st.stores.watchlist.user(ADMIN).await.unwrap();
    assert_eq!((list.tv[0].id, list.movie[0].id), (371980, 949));

    // The copy was made first: it holds the library and none of the history.
    let backup = done["backup"].as_str().unwrap();
    let mut copy = SqliteConnectOptions::new()
        .filename(backup)
        .read_only(true)
        .connect()
        .await
        .unwrap();
    let (films, watched): (i64, i64) = sqlx::query_as(
        "SELECT (SELECT COUNT(*) FROM movies), (SELECT COUNT(*) FROM media_watch_state)",
    )
    .fetch_one(&mut copy)
    .await
    .unwrap();
    assert!(films > 0);
    assert_eq!(watched, 0);

    let (_, again) = h.ask(ask).await;
    let watch = &again["results"][0]["watch"];
    assert_eq!(
        (&watch["mark_watched"], &watch["already_imported"]),
        (&json!(0), &json!(6))
    );
    assert_eq!(h.watched().await, 6);
}

#[cfg(unix)]
#[tokio::test]
async fn nothing_is_written_when_media_core_makes_no_backup() {
    let _turn = TURN.lock().await;
    let h = house_with(&[
        ("USE_MEDIA_CORE", "1"),
        ("MEDIA_CORE_URL", "http://127.0.0.1:9"),
    ])
    .await;
    if !read_only(&h) {
        return;
    }
    let (base, _) = fake().await;
    let ask = json!({
        "base_url": base, "api_key": KEY, "apply": true,
        "users": [{"jellyfin": "Robin", "member": ADMIN}],
    });
    let want = (500, json!({"error": "backup_failed"}));
    assert_eq!(h.ask(ask).await, want);
    assert_eq!(h.watched().await, 0);
    let list = h.st.stores.watchlist.user(ADMIN).await.unwrap();
    assert!(list.tv.is_empty() && list.movie.is_empty());
}

/// Read-only, and no media-core to ask.
#[cfg(unix)]
#[tokio::test]
async fn a_media_db_it_cannot_write_is_left_alone() {
    let _turn = TURN.lock().await;
    let h = house().await;
    let (base, _) = fake().await;
    if !read_only(&h) {
        return;
    }
    let mut ask = json!({
        "base_url": base, "api_key": KEY, "users": [{"jellyfin": "Robin", "member": ADMIN}],
    });
    assert_eq!(h.ask(ask.clone()).await.0, 200);
    ask["apply"] = json!(true);
    let want = (409, json!({"error": "media_db_not_writable"}));
    assert_eq!(h.ask(ask).await, want);
    assert!(
        h.st.stores
            .watchlist
            .user(ADMIN)
            .await
            .unwrap()
            .tv
            .is_empty()
    );
}
