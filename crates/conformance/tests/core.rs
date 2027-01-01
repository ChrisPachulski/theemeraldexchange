//! The proof: this repository's gateway and media-core, the real routers on
//! loopback, pass level Core. The checker runs as the program a stranger would
//! run, with a device token earned through the contract's own sign-in. Then
//! the same server with one thing broken fails the check that covers it.
//!
//! The fixture follows crates/gateway/tests/security_matrix (sidecars.rs,
//! world.rs): a throwaway server.db and media.db, and no other service.

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::{Arc, atomic::AtomicBool};

use auth::session::{COOKIE_NAME, Session, SessionKey};
use axum::Router;
use axum::body::Body;
use axum::extract::Request;
use axum::http::StatusCode;
use axum::middleware::{Next, from_fn};
use axum::response::Response;
use emerald_conformance::{Contract, Outcome, Report, Verdict, check_core};
use emerald_fetch::{InternalFetcher, Method};
use serde_json::{Value, json};

const SESSION: &str = "conformance-session-secret-0123456789abcdef";
const PRINCIPAL: &str = "conformance-principal-secret-0123456789abc";
const MEMBER: &str = "local:01ARZ3NDEKTSV4RRFFQ69G5FA2";
const OWNER: &str = "local:01ARZ3NDEKTSV4RRFFQ69G5FA0";

struct Server {
    base: String,
    token: String,
    http: InternalFetcher,
    _dir: tempfile::TempDir,
}

async fn listen(app: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    base
}

/// Two movies, and a show with two episodes, each with a file of its own.
async fn library(dir: &Path) -> Router {
    use media_core::config::{Config, PrincipalMode};
    let path = dir.join("media.db").to_str().unwrap().to_string();
    let db = media_core::db::Db::connect(&path).await.unwrap();
    let mut sql = vec![];
    for id in 1..=4 {
        let file = dir.join(format!("clip{id}.mp4"));
        std::fs::write(&file, vec![id; 5000]).unwrap();
        sql.push(format!(
            "INSERT INTO media_files (id, path, size_bytes, mtime, container, duration_secs, \
             video_codec, video_height, audio_tracks_json, subtitle_tracks_json, scanned_at) \
             VALUES ({id}, '{}', 5000, '0', 'mp4', 3600, 'h264', 1080, \
             '[{{\"index\":1,\"codec\":\"aac\",\"channels\":2,\"language\":\"eng\"}}]', \
             '[{{\"index\":2,\"codec\":\"subrip\",\"language\":\"eng\"}}]', '0')",
            file.display()
        ));
    }
    let more = [
        "INSERT INTO movies (id, title, year, added_at, file_id) \
         VALUES (1, 'First & Foremost', 2020, '2026-01-01', 1), (2, 'Second', 2021, '2026-01-02', 2)",
        "INSERT INTO shows (id, title, added_at) VALUES (1, 'A Show', '2026-01-01')",
        "INSERT INTO episodes (id, show_id, season, episode, title, file_id) \
         VALUES (1, 1, 1, 1, 'Pilot', 3), (2, 1, 1, 2, NULL, 4)",
    ];
    sql.extend(more.map(str::to_string));
    for s in sql {
        sqlx::query(sqlx::AssertSqlSafe(s))
            .execute(&db.pool)
            .await
            .unwrap();
    }
    let config = Config {
        db_path: path,
        library_roots: vec![],
        music_roots: vec![],
        photo_roots: vec![],
        audiobook_roots: vec![],
        youtube_roots: vec![],
        internal_principal_secret: Some(PRINCIPAL.into()),
        principal_mode: PrincipalMode::Enforce,
        tmdb_api_key: None,
        transcoder_url: None,
        opensubtitles_api_key: None,
        whisper_bin: None,
        subtitles_dir: dir.join("subtitles"),
        artwork_dir: dir.join("artwork"),
        images_dir: dir.join("images"),
        tmdb_image_base: "http://127.0.0.1:9".into(),
        ..Config::from_env().unwrap()
    };
    media_core::build_router(media_core::AppState {
        artwork: Arc::new(media_core::artwork::Store::open(
            config.images_dir.clone(),
            config.image_cache_bytes,
        )),
        db,
        config: Arc::new(config),
        tmdb: media_core::tmdb::TmdbClient::new(None),
        scanning: Arc::new(AtomicBool::new(false)),
        stream_semaphore: Arc::new(tokio::sync::Semaphore::new(8)),
        moments: None,
    })
}

impl Server {
    /// `alter` wraps the gateway's router, to break something in it.
    async fn start(alter: impl FnOnce(Router) -> Router) -> Server {
        let dir = tempfile::tempdir().unwrap();
        let media_core = listen(library(dir.path()).await).await;
        let p = |name: &str| dir.path().join(name).to_str().unwrap().to_string();
        let config = gateway::config::Config::from_lookup(|k| {
            Some(match k {
                "SESSION_SECRET" => SESSION.into(),
                "STREAM_TOKEN_SECRET" => "conformance-stream-secret-0123456789abcdef".into(),
                "DEVICE_TOKEN_SECRET" => "conformance-device-secret-0123456789abcdef".into(),
                "INTERNAL_PRINCIPAL_SECRET" => PRINCIPAL.into(),
                "SERVE_SPA" => "0".into(),
                "ALLOWED_ORIGINS" => "http://gw.test".into(),
                "ADMIN_SUBS" => OWNER.into(),
                "SERVER_DB_PATH" => p("server.db"),
                "USER_FEEDBACK_PATH" => p("feedback.json"),
                "REJECTIONS_PATH" => p("rejections.json"),
                "USER_WATCHLIST_PATH" => p("watchlist.json"),
                "USER_POLICIES_PATH" => p("policies.json"),
                "USAGE_LOG_PATH" => p("usage.jsonl"),
                "GRAB_LOG_PATH" => p("grabs.jsonl"),
                "RECOMMENDER_DB_PATH" => p("exchange.db"),
                "MEDIA_DB_PATH" => p("media.db"),
                "USE_MEDIA_CORE" | "IPTV_DISABLED" => "1".into(),
                "MEDIA_CORE_URL" => media_core.clone(),
                _ => return None,
            })
        })
        .unwrap();
        let pool = auth::db::open(&config.auth.server_db_path).await.unwrap();
        sqlx::query(
            "INSERT INTO members (sub, display_name, role, auth_mode, joined_at) \
             VALUES (?, 'Robin', 'user', 'local', '2026-01-01T00:00:00.000Z')",
        )
        .bind(MEMBER)
        .execute(&pool)
        .await
        .unwrap();
        let app = gateway::router(gateway::AppState::new(pool, config));
        let base = listen(alter(app)).await;
        let http = InternalFetcher::builder().origin(&base).build().unwrap();
        let mut server = Server {
            base,
            token: String::new(),
            http,
            _dir: dir,
        };
        server.token = server.sign_in().await;
        server
    }

    /// One request; the answer must have `status` and fit the contract.
    async fn ask(
        &self,
        method: &str,
        template: &str,
        path: &str,
        body: Option<Value>,
        cookie: Option<&str>,
    ) -> Value {
        let method_ = Method::from_bytes(method.as_bytes()).unwrap();
        let mut request = self.http.request(method_, format!("{}{path}", self.base));
        request = match cookie {
            Some(c) => request.header("Cookie", c).header("Origin", &self.base),
            None if !self.token.is_empty() => request.bearer_auth(&self.token),
            None => request,
        };
        if let Some(body) = body {
            request = request.json(&body);
        }
        let response = request.send().await.unwrap();
        let status = response.status().as_u16();
        let text = response.text().await.unwrap();
        assert_eq!(status, 200, "{method} {path}: {text}");
        let body: Value = serde_json::from_str(&text).unwrap();
        let contract = Contract::load().unwrap();
        let schema = contract.answer(method, template, status).unwrap().unwrap();
        contract
            .validate(schema, &body)
            .unwrap_or_else(|e| panic!("{method} {path}: {e}: {body}"));
        body
    }

    async fn get(&self, template: &str, path: &str) -> Value {
        self.ask("GET", template, path, None, None).await
    }

    async fn post(&self, path: &str, body: Value, cookie: Option<&str>) -> Value {
        self.ask("POST", path, path, Some(body), cookie).await
    }

    /// Section 5.3 from both sides: the TV asks, a member approves in a
    /// browser, the TV's next poll gets its token.
    async fn sign_in(&self) -> String {
        let session = Session {
            sub: MEMBER.into(),
            username: "Robin".into(),
            role: auth::Role::User,
            auth_mode: auth::AuthMode::Local,
            plex_auth_token: None,
        };
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let value = auth::session::mint(&SessionKey::from_secret(SESSION), &session, now as i64);
        let cookie = Some(format!("{COOKIE_NAME}={value}"));
        let link = "/api/auth/device/link";
        let tv = json!({"device_id": "tv-1", "device_name": "TV", "device_platform": "tvos"});
        let code = self.post(&format!("{link}/start"), tv, None).await["code"].clone();
        let seen = self
            .post(
                &format!("{link}/inspect"),
                json!({"code": code}),
                cookie.as_deref(),
            )
            .await;
        assert_eq!(seen["device_name"], "TV");
        let approve = json!({"code": code, "typed": true, "allow_admin": false});
        self.post(&format!("{link}/claim"), approve, cookie.as_deref())
            .await;
        let poll = json!({"code": code, "device_id": "tv-1"});
        let got = self.post(&format!("{link}/poll"), poll, None).await;
        assert_eq!(got["status"], "authorized");
        got["token"].as_str().unwrap().to_string()
    }

    async fn check(&self) -> Report {
        check_core(&self.base, &self.token).await.unwrap()
    }
}

fn failed(report: &Report) -> Vec<&'static str> {
    let failed = |o: &Outcome| matches!(o, Outcome::Fail(_));
    let checks = report.checks.iter().filter(|c| failed(&c.outcome));
    checks.map(|c| c.id).collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn this_repositorys_server_speaks_emerald_core() {
    let server = Server::start(|app| app).await;
    let out = tokio::process::Command::new(env!("CARGO_BIN_EXE_emerald-conformance"))
        .args(["--base", &server.base, "--level", "core"])
        .env("EMERALD_TOKEN", &server.token)
        .output()
        .await
        .unwrap();
    let text = String::from_utf8(out.stdout).unwrap();
    println!("{text}");
    assert_eq!(out.status.code(), Some(0), "{text}");
    assert!(
        text.contains(" 0 failed, 0 not tried, 0 not offered"),
        "{text}"
    );
    assert!(!text.contains(&server.token));
    // It left the member's history as it was.
    let history = server.get("/api/media/watch", "/api/media/watch").await;
    assert_eq!(history, json!({"items": []}));
    // Every check names a section SPEC.md has.
    let spec = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../spec/SPEC.md");
    let Ok(spec) = std::fs::read_to_string(spec) else {
        eprintln!("SKIP: no spec/SPEC.md");
        return;
    };
    for check in server.check().await.checks {
        let heading = format!("\n### {} ", check.section);
        assert!(
            spec.contains(&heading),
            "SPEC.md has no section {}",
            check.section
        );
    }
}

/// Answer requests that `hit` with what `change` makes of the real answer.
fn broken(
    app: Router,
    hit: fn(&Method, &str) -> bool,
    change: fn(StatusCode, Value) -> (StatusCode, Value),
) -> Router {
    app.layer(from_fn(move |req: Request, next: Next| async move {
        let hit = hit(req.method(), req.uri().path());
        let res = next.run(req).await;
        if !hit {
            return res;
        }
        let status = res.status();
        let bytes = axum::body::to_bytes(res.into_body(), 1 << 20)
            .await
            .unwrap();
        let body = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        let (status, body) = change(status, body);
        Response::builder()
            .status(status)
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap()
    }))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_server_that_breaks_one_promise_fails_that_check() {
    // No flag for the library.
    let server = Server::start(|app| {
        broken(
            app,
            |_, p| p == "/api/limits",
            |s, mut b| {
                b.as_object_mut().unwrap().remove("mediaEnabled");
                (s, b)
            },
        )
    })
    .await;
    let report = server.check().await;
    assert_eq!(failed(&report), ["limits"], "{report}");
    assert_eq!(report.verdict(), Verdict::Fails);

    // An older sample is reported as saved.
    let server = Server::start(|app| {
        broken(
            app,
            |m, p| m == Method::POST && p == "/api/media/watch",
            |s, b| {
                if s == StatusCode::ACCEPTED {
                    return (StatusCode::OK, json!({"ok": true, "watched_at": "now"}));
                }
                (s, b)
            },
        )
    })
    .await;
    let report = server.check().await;
    assert_eq!(failed(&report), ["progress-order"], "{report}");

    // Anyone may poll a code.
    let server = Server::start(|app| {
        broken(
            app,
            |_, p| p == "/api/auth/device/link/poll",
            |s, b| {
                if b["status"] == "denied" {
                    return (s, json!({"status": "pending"}));
                }
                (s, b)
            },
        )
    })
    .await;
    let report = server.check().await;
    assert_eq!(failed(&report), ["link-private"], "{report}");

    // A stream that opens without a good token.
    let server = Server::start(|app| {
        broken(
            app,
            |_, p| p.starts_with("/api/media/stream/"),
            |_, _| (StatusCode::OK, json!({})),
        )
    })
    .await;
    let report = server.check().await;
    assert_eq!(failed(&report), ["bytes"], "{report}");
}

#[tokio::test]
async fn something_else_entirely_fails_and_an_empty_address_does_too() {
    let base = listen(Router::new().fallback(|| async { axum::Json(json!({})) })).await;
    let report = check_core(&base, "T").await.unwrap();
    assert_eq!(report.count(|o| *o == Outcome::Pass), 0, "{report}");
    assert_eq!(report.verdict(), Verdict::Fails);
    let report = check_core("http://127.0.0.1:9", "T").await.unwrap();
    assert_eq!(report.verdict(), Verdict::Fails);
}

/// The fields of `body` and of its schema, as paths: (sent, documented).
fn fields(
    c: &Contract,
    schema: &Value,
    body: &Value,
    at: &str,
    sent: &mut BTreeSet<String>,
    documented: &mut BTreeSet<String>,
) {
    let schema = c.resolve(schema).unwrap();
    for part in schema["allOf"].as_array().into_iter().flatten() {
        fields(c, part, body, at, sent, documented);
    }
    for (name, s) in schema["properties"].as_object().into_iter().flatten() {
        let at = format!("{at}.{name}");
        documented.insert(at.clone());
        if let Some(v) = body.get(name) {
            fields(c, s, v, &at, sent, documented);
        }
    }
    // An object the schema says nothing about the inside of is open.
    if schema.get("properties").is_some() {
        sent.extend(
            body.as_object()
                .into_iter()
                .flatten()
                .map(|(k, _)| format!("{at}.{k}")),
        );
    }
    for v in body.as_array().into_iter().flatten() {
        fields(c, &schema["items"], v, at, sent, documented);
    }
}

/// The contract lists what the server sends, and the server sends what the
/// contract lists.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_schemas_and_the_servers_answers_have_the_same_fields() {
    let server = Server::start(|app| app).await;
    for (kind, id) in [("movie", 1), ("episode", 1)] {
        let done = json!({"media_kind": kind, "media_id": id, "position_secs": 3600,
            "duration_secs": 3600, "completed": true});
        server.post("/api/media/watch", done, None).await;
    }
    let play = "/api/media/playback/{kind}/{id}";
    let caps = json!({"ordered_progress": true});
    let grant = server
        .ask(
            "POST",
            play,
            "/api/media/playback/movie/2",
            Some(caps),
            None,
        )
        .await;
    assert_eq!(grant["delivery"], "progressive");

    // What no answer here can hold: options that are off on this server.
    let off = [
        "Limits.originalDecoders",
        "Limits.roomCorrection",
        "ProgressiveGrant.subtitles.key",
    ];
    // What the contract leaves out on purpose: SPEC.md, section 9.
    let left_out = |f: &str| {
        let integration = ["sonarr", "radarr", "sab"];
        let name = f.to_lowercase();
        f.starts_with("Limits.")
            && (integration.iter().any(|i| name.contains(i))
                || [
                    "Limits.minFreeGb",
                    "Limits.maxMovieGb",
                    "Limits.maxTvGbPerEpisode",
                    "Limits.useLocalRecommender",
                    "Limits.defaultProfileName",
                ]
                .contains(&f))
    };
    let contract = Contract::load().unwrap();
    let get = async |path: &'static str| server.get(path, path).await;
    for (name, body) in [
        ("Version", get("/api/version").await),
        ("Limits", get("/api/limits").await),
        ("Me", get("/api/me").await),
        ("Devices", get("/api/devices/self").await),
        ("MoviePage", get("/api/media/movies").await),
        ("ShowPage", get("/api/media/shows").await),
        ("EpisodePage", get("/api/media/episodes").await),
        (
            "ShowEpisodes",
            server
                .get(
                    "/api/media/shows/{id}/episodes",
                    "/api/media/shows/1/episodes",
                )
                .await,
        ),
        ("ProgressiveGrant", grant),
        ("WatchList", get("/api/media/watch").await),
        ("WatchList", get("/api/media/watch/next-up").await),
    ] {
        let (mut sent, mut documented) = (BTreeSet::new(), BTreeSet::new());
        let schema = contract.schema(name).unwrap();
        fields(&contract, schema, &body, name, &mut sent, &mut documented);
        sent.retain(|f| !left_out(f));
        let extra: Vec<_> = sent.difference(&documented).collect();
        assert!(extra.is_empty(), "sent but not in the contract: {extra:?}");
        let mut missing: Vec<_> = documented.difference(&sent).cloned().collect();
        missing.retain(|f| !off.contains(&f.as_str()));
        if name == "WatchList" {
            // Next Up lists episodes only.
            missing.retain(|f| f != "WatchList.items.movie_tmdb_id");
        }
        assert!(
            missing.is_empty(),
            "in the contract but not sent: {missing:?}"
        );
    }
}
