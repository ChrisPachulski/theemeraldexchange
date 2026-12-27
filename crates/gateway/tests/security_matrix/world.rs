//! One household on 127.0.0.1: the gateway's real router over a throwaway
//! server.db, the sidecars behind it (sidecars.rs), and one fake for every
//! third party. Nothing here can reach another machine.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Body;
use axum::extract::Request;
use axum::http::{Method, StatusCode};
use axum::response::{IntoResponse, Response};
use emerald_contracts::stream_token::{StreamClaims, StreamKind};
use serde_json::{Value, json};
use tower::ServiceExt;

use crate::inventory::{Route, Surface};
use crate::policy::Caller;
use crate::sidecars::{self, Sidecars, Verdict};

pub const SESSION: &str = "matrix-session-secret-0123456789abcdef0123";
pub const STREAM: &str = "matrix-stream-secret-0123456789abcdef01234";
const DEVICE: &str = "matrix-device-secret-0123456789abcdef01234";
const PRINCIPAL: &str = "matrix-principal-secret-0123456789abcdef01";

/// Nobody's: an ADMIN_SUBS entry, so the fixture's admin is not the last one.
const OWNER: &str = "local:01ARZ3NDEKTSV4RRFFQ69G5FA0";
/// The member the admin routes act on, and the maker of the shared fixtures.
pub const OTHER: &str = "google:5550001";
/// Written into everything that is only OTHER's; nobody else may be shown it.
const MARK: &str = "MATRIX-OTHERS-PRIVATE";
/// What the household's upstreams trust the gateway with.
const KEYS: [&str; 4] = [
    "matrix-sonarr-key-0123456789",
    "matrix-radarr-key-0123456789",
    "matrix-sab-key-0123456789",
    "matrix-tmdb-key-0123456789",
];

/// How a request proves who sends it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Proof {
    /// The caller's own current session or device.
    Own,
    /// Nothing but what is in the URL: a player.
    UrlOnly,
    /// The member's cookie from when they were an administrator.
    StaleAdminCookie,
    /// The caller's linked device: for a member, one since revoked.
    OldDevice,
    /// A bearer that does not verify, beside the caller's good cookie.
    BadBearer,
    /// The caller's cookie, sent by a page on another site.
    OtherSite,
    /// Another member, to whom every section is closed.
    NoSections,
    /// Another member, a kid's profile with no rating set: held to PG.
    Kid,
}

const NO_SECTIONS: &str = "google:5550006";
const KID: &str = "google:5550007";

pub fn sub(c: Caller) -> Option<&'static str> {
    match c {
        Caller::Anonymous => None,
        // The linked device was approved by the same member.
        Caller::Member | Caller::Device => Some("google:5550002"),
        Caller::Capped => Some("google:5550003"),
        Caller::Revoked => Some("google:5550004"),
        Caller::Admin => Some("local:01ARZ3NDEKTSV4RRFFQ69G5FA1"),
    }
}

/// The capped member's rating: PG. Titles as `kind/id`, and whether they are
/// above it. The certifications live in the Radarr and Sonarr fakes.
pub const TITLES: &[(&str, bool)] = &[
    ("movie/1", false),   // G
    ("movie/2", false),   // PG, the cap itself
    ("movie/3", true),    // R
    ("movie/4", true),    // no certification
    ("movie/99", true),   // not in the library
    ("episode/1", false), // TV-Y
    ("episode/2", true),  // TV-MA
    ("video/1", true),    // YouTube: never rated
    ("track/1", false),   // music: exempt
];

#[derive(Clone, Debug)]
pub struct Reached {
    pub route: String,
    pub sub: String,
    pub role: String,
    /// What the sidecar's handler answered.
    pub answered: u16,
}

type Climbed = Arc<Mutex<Vec<String>>>;

/// A value that climbs out of whatever path it is put into undecorated, and
/// ends at a path only it could have named.
pub fn climb() -> (String, String) {
    let name = uuid().replace("matrix-", "climbed-");
    (
        format!("zz{}{name}%3fx%3d", "%2f..".repeat(6) + "%2f"),
        name,
    )
}

/// Note a path that such a value reached by climbing.
fn note_climb(climbed: &Climbed, path: &str) {
    if let Some((before, name)) = path.rsplit_once('/')
        && name.starts_with("climbed-")
        && !before.contains("zz")
    {
        climbed.lock().unwrap().push(name.to_string());
    }
}

/// Shared by every world: the listeners, the template database, the callers'
/// credentials.
pub struct Fixture {
    dir: tempfile::TempDir,
    urls: HashMap<&'static str, String>,
    reached: Arc<Mutex<HashMap<String, Vec<Reached>>>>,
    /// Paths the gateway itself was steered to (see [`climb`]).
    climbed: Climbed,
    devices: HashMap<Caller, (String, String)>,
    /// A device the member linked and an administrator then revoked.
    lost: String,
    invite: String,
}

/// One gateway over its own copy of server.db.
pub struct World {
    pub router: Router,
    fx: Arc<Fixture>,
    _dir: tempfile::TempDir,
}

pub struct Reply {
    pub status: u16,
    /// Secrets or another member's private data in the answer.
    pub leaked: Vec<&'static str>,
    pub reached: Vec<Reached>,
}

impl Fixture {
    pub async fn start(routes: Vec<Route>) -> Arc<Fixture> {
        let dir = tempfile::tempdir().expect("tempdir");
        let media_db = dir.path().join("media.db").to_str().unwrap().to_string();
        seed_media(&media_db).await;
        let side = Arc::new(Sidecars::start(dir.path(), &media_db, PRINCIPAL, STREAM).await);
        for c in [
            Caller::Member,
            Caller::Capped,
            Caller::Revoked,
            Caller::Admin,
        ] {
            sidecars::file_playlist_token(dir.path(), &playlist_jti(c), sub(c).unwrap()).await;
        }
        let reached: Arc<Mutex<HashMap<String, Vec<Reached>>>> = Arc::default();
        let climbed = Climbed::default();
        let routes = Arc::new(routes);
        let mut urls = HashMap::new();
        for (name, surface) in [
            ("media-core", Surface::MediaCore),
            ("transcoder", Surface::Transcoder),
            ("iptv", Surface::Iptv),
        ] {
            let (side, reached, routes) = (side.clone(), reached.clone(), routes.clone());
            let climbed = climbed.clone();
            let app = Router::new().fallback(move |req: Request| {
                note_climb(&climbed, req.uri().path());
                let (side, reached, routes) = (side.clone(), reached.clone(), routes.clone());
                async move { sidecar(surface, &side, &routes, &reached, req).await }
            });
            urls.insert(name, listen(app).await);
        }
        urls.insert("third-party", {
            let climbed = climbed.clone();
            let app = Router::new().fallback(move |req: Request| {
                note_climb(&climbed, req.uri().path());
                third_party(req)
            });
            listen(app).await
        });
        let mut fx = Fixture {
            dir,
            urls,
            reached,
            climbed,
            devices: HashMap::new(),
            lost: String::new(),
            invite: String::new(),
        };
        fx.template().await;
        Arc::new(fx)
    }

    fn config(&self, db: &std::path::Path, media_core: bool) -> gateway::config::Config {
        let dir = db.parent().unwrap();
        let p = |n: &str| dir.join(n).to_str().unwrap().to_string();
        let third = &self.urls["third-party"];
        let mut c = gateway::config::Config::from_lookup(|k| {
            Some(match k {
                "SESSION_SECRET" => SESSION.into(),
                "STREAM_TOKEN_SECRET" => STREAM.into(),
                "DEVICE_TOKEN_SECRET" => DEVICE.into(),
                "INTERNAL_PRINCIPAL_SECRET" => PRINCIPAL.into(),
                "SERVE_SPA" => "0".into(),
                "ALLOWED_ORIGINS" => "http://gw.test".into(),
                "ADMIN_SUBS" => OWNER.into(),
                "SERVER_DB_PATH" => db.to_str().unwrap().into(),
                "USER_FEEDBACK_PATH" => p("feedback.json"),
                "REJECTIONS_PATH" => p("rejections.json"),
                "USER_WATCHLIST_PATH" => p("watchlist.json"),
                "USER_POLICIES_PATH" => p("policies.json"),
                "USAGE_LOG_PATH" => p("usage.jsonl"),
                "GRAB_LOG_PATH" => p("grabs.jsonl"),
                "RECOMMENDER_DB_PATH" => p("exchange.db"),
                "MEDIA_DB_PATH" => self.dir.path().join("media.db").to_str().unwrap().into(),
                "USE_MEDIA_CORE" => if media_core { "1" } else { "0" }.into(),
                "MEDIA_CORE_URL" => self.urls["media-core"].clone(),
                "MEDIA_TRANSCODER_URL" => self.urls["transcoder"].clone(),
                "IPTV_SERVICE_URL" => self.urls["iptv"].clone(),
                "DVR_ENABLED" | "USE_LOCAL_RECOMMENDER" | "ROOM_CORRECTION_ENABLED" => "1".into(),
                "RECOMMENDER_URL" => format!("{third}/rec"),
                "RECOMMENDER_EVENT_SECRET" => "matrix-recommender-secret-0123456789".into(),
                "SONARR_URL" => format!("{third}/sonarr"),
                "RADARR_URL" => format!("{third}/radarr"),
                "SAB_URL" => format!("{third}/sab"),
                "SONARR_API_KEY" => KEYS[0].into(),
                "RADARR_API_KEY" => KEYS[1].into(),
                "SAB_API_KEY" => KEYS[2].into(),
                "TMDB_API_KEY" => KEYS[3].into(),
                "DEFAULT_ROOT_FOLDER_PATH" => "/lib".into(),
                "DEFAULT_PROFILE_NAME" => "any".into(),
                // No refusal here may be a rate limit's.
                "ARR_MUTATE_RATE_CAPACITY" => "1000000".into(),
                "EEX_TELEMETRY_DSN" => third.replace("http://", "http://fixture@") + "/1",
                "APPLE_CLIENT_ID" | "GOOGLE_CLIENT_ID" | "WORKOS_CLIENT_ID" | "WORKOS_API_KEY"
                | "PLEX_CLIENT_ID" => "fixture".into(),
                "PLEX_SERVER_URL" => "http://127.0.0.1:9".into(),
                "WORKOS_REDIRECT_URI" => "http://gw.test/api/auth/workos/callback".into(),
                _ => return None,
            })
        })
        .expect("gateway config");
        c.ext.tmdb_base = format!("{third}/tmdb");
        c.ext.omdb_base = format!("{third}/omdb/");
        c.ext.wikidata_sparql = format!("{third}/wikidata");
        c.ext.rt_base = format!("{third}/rt/");
        c.ext.anthropic_base = format!("{third}/anthropic");
        // Typed, so it still builds on a commit that has none of them.
        let bins: Vec<&mut String> = vec![
            &mut c.ext.ytresolve_bin,
            &mut c.ext.ytdlp_bin,
            &mut c.ext.ffmpeg_bin,
            &mut c.ext.ffprobe_bin,
        ];
        for bin in bins {
            *bin = format!("/nonexistent/eex-test/{bin}");
        }
        c.ext.mux_dir = self.dir.path().join("mux");
        c
    }

    /// The database every world starts from: the members, a linked device per
    /// member (through the real link flow), and an invite.
    async fn template(&mut self) {
        let dir = self.dir.path().join("template");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::create_dir_all(self.dir.path().join("mux")).unwrap();
        std::fs::write(self.dir.path().join("mux/abcdefghijk.mp4"), b"mp4").unwrap();
        let db = dir.join("server.db");
        let config = self.config(&db, true);
        let pool = auth::db::open(&config.auth.server_db_path).await.unwrap();
        for (sub, role) in [
            (sub(Caller::Member).unwrap(), "user"),
            (sub(Caller::Capped).unwrap(), "user"),
            (sub(Caller::Revoked).unwrap(), "user"),
            (sub(Caller::Admin).unwrap(), "admin"),
            (OTHER, "user"),
            (NO_SECTIONS, "user"),
            (KID, "user"),
        ] {
            sqlx::query(
                "INSERT INTO members (sub, display_name, role, auth_mode, joined_at) \
                 VALUES (?, 'fixture', ?, ?, '2026-01-01T00:00:00.000Z')",
            )
            .bind(sub)
            .bind(role)
            .bind(sub.split(':').next().unwrap())
            .execute(&pool)
            .await
            .unwrap();
        }
        std::fs::write(
            dir.join("policies.json"),
            json!({
                sub(Caller::Capped).unwrap(): { "maxContentRating": "PG" },
                NO_SECTIONS: { "allowedSections": { "live": false, "downloads": false, "arr": false } },
                KID: { "kid": true },
            })
            .to_string(),
        )
        .unwrap();
        let router = gateway::router(gateway::AppState::new(pool.clone(), config));
        let call = async |m: &str, path: &str, c: Caller, body: Value| -> Value {
            let mut req = plain(m, path, Some(&body));
            sign_in(&mut req, c, None);
            let res = router.clone().oneshot(req).await.unwrap();
            assert!(
                res.status().is_success(),
                "fixture {m} {path}: {}",
                res.status()
            );
            body_json(res).await
        };
        // Each device goes through the real link flow. The device caller's
        // approver is the member; so is the lost device's.
        let link = async |by: Caller, id: &str| -> (String, String) {
            let start = json!({"device_id": id, "device_name": "TV", "device_platform": "tvos"});
            let path = "/api/auth/device/link/start";
            let code = call("POST", path, Caller::Anonymous, start).await["code"].clone();
            let path = "/api/auth/device/link/claim";
            call("POST", path, by, json!({"code": code, "typed": true})).await;
            let poll = json!({"code": code, "device_id": id});
            let path = "/api/auth/device/link/poll";
            let got = call("POST", path, Caller::Anonymous, poll).await;
            let token = find_token(&got).unwrap_or_else(|| panic!("no device token in {got}"));
            let jti: String =
                sqlx::query_scalar("SELECT jti FROM device_tokens WHERE device_id = ?")
                    .bind(id)
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            (token, jti)
        };
        for (c, by) in [
            (Caller::Device, Caller::Member),
            (Caller::Capped, Caller::Capped),
            (Caller::Revoked, Caller::Revoked),
            (Caller::Admin, Caller::Admin),
        ] {
            self.devices
                .insert(c, link(by, &format!("tv-{}", c.name())).await);
        }
        let (token, jti) = link(Caller::Member, "tv-lost").await;
        self.lost = token;
        let path = format!("/api/admin/devices/{jti}");
        call("DELETE", &path, Caller::Admin, json!({})).await;
        // What is only OTHER's, by the routes that store it.
        for (method, path, body) in [
            ("PUT", "/api/watchlist/movie/77", json!({ "title": MARK })),
            (
                "POST",
                "/api/feedback",
                json!({"type": "movie", "tmdbId": 77, "signal": "like", "title": MARK}),
            ),
        ] {
            let mut req = plain(method, path, Some(&body));
            sign_in_as(&mut req, OTHER, "user");
            let status = router.clone().oneshot(req).await.unwrap().status();
            // (An older commit may not store such a thing at all.)
            let absent = crate::report() && status == StatusCode::NOT_FOUND;
            assert!(
                status.is_success() || absent,
                "fixture {method} {path}: {status}"
            );
        }
        sqlx::query(
            "INSERT INTO device_tokens (jti, sub, device_id, device_name, platform, server_id, \
             kid, issued_at, expires_at) SELECT 'matrix-other', ?, 'tv-other', ?, platform, \
             server_id, kid, issued_at, expires_at FROM device_tokens LIMIT 1",
        )
        .bind(OTHER)
        .bind(MARK)
        .execute(&pool)
        .await
        .unwrap();
        call("POST", "/api/admin/invites", Caller::Admin, json!({})).await;
        let hash: String = sqlx::query_scalar("SELECT code_hash FROM invites")
            .fetch_one(&pool)
            .await
            .unwrap();
        self.invite = hash[..12].to_string();
        // Revoked after the device was linked: both credentials outlive it.
        sqlx::query("UPDATE members SET revoked_at = '2026-02-01T00:00:00.000Z' WHERE sub = ?")
            .bind(sub(Caller::Revoked).unwrap())
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("PRAGMA wal_checkpoint(TRUNCATE)")
            .execute(&pool)
            .await
            .unwrap();
        pool.close().await;
    }

    pub async fn world(self: &Arc<Self>, media_core: bool, external_ranking: bool) -> World {
        let dir = tempfile::tempdir_in(self.dir.path()).unwrap();
        let from = self.dir.path().join("template");
        for f in ["server.db", "policies.json"] {
            std::fs::copy(from.join(f), dir.path().join(f)).unwrap();
        }
        for f in ["watchlist.json", "feedback.json"] {
            // Kept beside server.db, or in it, depending on the commit.
            let _ = std::fs::copy(from.join(f), dir.path().join(f));
        }
        let mut config = self.config(&dir.path().join("server.db"), media_core);
        if external_ranking {
            config.use_local_recommender = false;
            config.allow_external_ranking = true;
        }
        let pool = auth::db::open(&config.auth.server_db_path).await.unwrap();
        World {
            router: gateway::router(gateway::AppState::new(pool, config)),
            fx: self.clone(),
            _dir: dir,
        }
    }

    pub fn device(&self, c: Caller) -> Option<&(String, String)> {
        let key = if c == Caller::Member {
            Caller::Device
        } else {
            c
        };
        self.devices.get(&key)
    }
}

impl World {
    /// Fill the placeholders of a path or body, making what they name.
    pub async fn fill(&self, text: &str, c: Caller) -> String {
        let mut out = text.to_string();
        let none = ("-".to_string(), "NONE".to_string());
        let own = &self.fx.device(c).unwrap_or(&none).1;
        out = out.replace("{own_jti}", own);
        out = out.replace("{member_jti}", &self.fx.device(Caller::Device).unwrap().1);
        out = out.replace("{invite}", &self.fx.invite);
        out = out.replace("{other_sub}", OTHER);
        if out.contains("{code}") {
            let body =
                json!({"device_id": "tv-new", "device_name": "TV", "device_platform": "tvos"});
            let path = "/api/auth/device/link/start";
            let got = self.setup("POST", path, Caller::Anonymous, body).await;
            out = out.replace("{code}", got["code"].as_str().unwrap());
        }
        if out.contains("{group}") {
            // The caller's own group; a signed-out caller aims at a member's.
            let by = if sub(c).is_none() || c == Caller::Revoked {
                Caller::Member
            } else {
                c
            };
            let body = json!({"media_kind": "movie", "media_id": 1});
            let got = self.setup("POST", "/api/syncplay/groups", by, body).await;
            out = out.replace("{group}", got["id"].as_str().unwrap());
        }
        if out.contains("{envelope}") {
            let dsn = self.fx.urls["third-party"].replace("http://", "http://fixture@") + "/1";
            out = format!("{}\n{{}}\n", json!({ "dsn": dsn }));
        }
        out
    }

    async fn setup(&self, method: &str, path: &str, c: Caller, body: Value) -> Value {
        let mut req = plain(method, path, Some(&body));
        sign_in(
            &mut req,
            c,
            self.fx.device(Caller::Device).map(|d| d.0.as_str()),
        );
        let res = self.router.clone().oneshot(req).await.unwrap();
        assert!(
            res.status().is_success(),
            "setup {method} {path}: {}",
            res.status()
        );
        body_json(res).await
    }

    /// Whether a request of the gateway's own went where `name` climbed to.
    pub fn climbed(&self, name: &str) -> bool {
        self.fx.climbed.lock().unwrap().iter().any(|n| n == name)
    }

    /// Send as `c`, proven by `proof`, and report the status and what ran
    /// behind the proxies.
    pub async fn send(
        &self,
        method: &str,
        path: &str,
        c: Caller,
        proof: Proof,
        body: Option<&str>,
    ) -> Option<Reply> {
        let id = uuid();
        let mut req = Request::builder()
            .method(Method::from_bytes(method.as_bytes()).unwrap())
            .uri(path)
            .header("host", "gw.test")
            .header("x-request-id", &id);
        let expected = match proof {
            Proof::NoSections => Some(NO_SECTIONS),
            Proof::Kid => Some(KID),
            _ => sub(c),
        };
        if let Some(sub) = expected {
            req = req.header("x-eex-expected-sub", sub);
        }
        if body.is_some() {
            req = req.header("content-type", "application/json");
        }
        // A path the HTTP parser itself refuses never becomes a request.
        let mut req = req
            .body(Body::from(body.unwrap_or_default().to_string()))
            .ok()?;
        let bearer = |t: &str| format!("Bearer {t}").parse().unwrap();
        let old = match c {
            Caller::Member => Some(self.fx.lost.as_str()),
            _ => self.fx.device(c).map(|d| d.0.as_str()),
        };
        match (proof, sub(c)) {
            (Proof::UrlOnly, _) => {}
            (Proof::NoSections, _) => sign_in_as(&mut req, NO_SECTIONS, "user"),
            (Proof::Kid, _) => sign_in_as(&mut req, KID, "user"),
            (Proof::StaleAdminCookie, Some(sub)) => sign_in_as(&mut req, sub, "admin"),
            (Proof::OldDevice, _) => {
                let t = old.expect("a linked device");
                req.headers_mut().insert("authorization", bearer(t));
            }
            _ => {
                let device = self.fx.device(Caller::Device).map(|d| d.0.as_str());
                sign_in(&mut req, c, device);
                if proof == Proof::BadBearer {
                    req.headers_mut()
                        .insert("authorization", bearer("a.b.c.d.e"));
                }
                if proof == Proof::OtherSite {
                    let evil = "https://evil.example".parse().unwrap();
                    req.headers_mut().insert("origin", evil);
                }
            }
        }
        let res = self.router.clone().oneshot(req).await.unwrap();
        let status = res.status().as_u16();
        let mut text = format!("{:?}\n", res.headers());
        // The whole body, so a streamed forward has finished.
        let bytes = axum::body::to_bytes(res.into_body(), 32 << 20)
            .await
            .unwrap_or_default();
        text.push_str(&String::from_utf8_lossy(&bytes));
        let mut leaked = vec![];
        if [SESSION, STREAM, DEVICE, PRINCIPAL]
            .iter()
            .chain(&KEYS)
            .any(|k| text.contains(k))
        {
            leaked.push("a server secret");
        }
        if c != Caller::Admin && text.contains(MARK) {
            leaked.push("another member's private data");
        }
        let reached = self.fx.reached.lock().unwrap().remove(&id);
        Some(Reply {
            leaked,
            status,
            reached: reached.unwrap_or_default(),
        })
    }
}

/// A stream token for `c`, minted while they were a member.
pub fn token(c: Caller, kind: StreamKind, rid: &str) -> Option<String> {
    token_with(c, kind, rid, now(), STREAM)
}

/// The same, issued at `now` and signed with `secret`.
pub fn token_with(
    c: Caller,
    kind: StreamKind,
    rid: &str,
    now: i64,
    secret: &str,
) -> Option<String> {
    let claims = StreamClaims {
        exp: now + 3600,
        iat: now,
        jti: if kind == StreamKind::Playlist {
            playlist_jti(c)
        } else {
            uuid()
        },
        k: kind,
        nbf: now,
        rid: rid.into(),
        sub: sub(c)?.into(),
        v: 1,
    };
    Some(emerald_contracts::stream_token::sign(
        secret.as_bytes(),
        &claims,
    ))
}

fn playlist_jti(c: Caller) -> String {
    let c = if c == Caller::Device {
        Caller::Member
    } else {
        c
    };
    format!("playlist-{}", c.name())
}

pub fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}

fn uuid() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(1);
    format!("matrix-{}", N.fetch_add(1, Ordering::Relaxed))
}

fn plain(method: &str, path: &str, body: Option<&Value>) -> Request {
    Request::builder()
        .method(Method::from_bytes(method.as_bytes()).unwrap())
        .uri(path)
        .header("host", "gw.test")
        .header("content-type", "application/json")
        .body(Body::from(body.map(Value::to_string).unwrap_or_default()))
        .unwrap()
}

/// A browser's cookie and Origin, or the device's bearer.
fn sign_in(req: &mut Request, c: Caller, device: Option<&str>) {
    let h = req.headers_mut();
    if c == Caller::Device {
        let bearer = format!("Bearer {}", device.expect("a linked device"));
        h.insert("authorization", bearer.parse().unwrap());
        return;
    }
    h.insert("origin", "http://gw.test".parse().unwrap());
    if let Some(sub) = sub(c) {
        // The cookie's role is never trusted; the members row decides.
        sign_in_as(req, sub, "user");
    }
}

/// The session cookie, by its wire format (HKDF, `eex/session/v1`, A256GCM)
/// rather than by the auth crate's types, whose fields come and go.
fn sign_in_as(req: &mut Request, sub: &str, role: &str) {
    let claims = json!({
        "sub": sub, "username": "fixture", "role": role,
        "auth_mode": sub.split(':').next().unwrap(), "iat": now(), "exp": now() + 3600,
    });
    let key =
        emerald_contracts::derive_key(SESSION.as_bytes(), emerald_contracts::hkdf::INFO_SESSION);
    let jwe = emerald_contracts::jwe::encrypt(&key, "session-v1", claims.to_string().as_bytes());
    let h = req.headers_mut();
    h.insert("origin", "http://gw.test".parse().unwrap());
    h.insert("cookie", format!("eex.session={jwe}").parse().unwrap());
}

async fn body_json(res: Response) -> Value {
    let bytes = axum::body::to_bytes(res.into_body(), 32 << 20)
        .await
        .unwrap_or_default();
    serde_json::from_slice(&bytes).unwrap_or(Value::Null)
}

/// The bearer in a link poll's answer, whatever its field is called.
fn find_token(v: &Value) -> Option<String> {
    match v {
        Value::String(s) if s.split('.').count() == 5 => Some(s.clone()),
        Value::Object(m) => m.values().find_map(find_token),
        _ => None,
    }
}

async fn listen(app: Router) -> String {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", l.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    url
}

/// Which of the sidecar's routes a raw path lands on: axum matches literals
/// against the undecoded path and prefers them over parameters.
fn route_of<'a>(routes: &'a [Route], s: Surface, method: &str, path: &str) -> Option<&'a Route> {
    let segs: Vec<&str> = path.split('/').collect();
    routes
        .iter()
        .filter(|r| r.surface == s && r.method == method)
        .filter(|r| {
            let pat: Vec<&str> = r.path.split('/').collect();
            pat.len() == segs.len()
                && pat
                    .iter()
                    .zip(&segs)
                    .all(|(p, s)| p == s || p.starts_with('{'))
        })
        .min_by_key(|r| r.path.matches('{').count())
}

async fn sidecar(
    surface: Surface,
    side: &Sidecars,
    routes: &[Route],
    reached: &Mutex<HashMap<String, Vec<Reached>>>,
    req: Request,
) -> Response {
    let (mut parts, body) = req.into_parts();
    let hit = route_of(routes, surface, parts.method.as_str(), parts.uri.path()).cloned();
    let claims = parts
        .headers
        .get("authorization")
        .and_then(|v| v.to_str().ok()?.strip_prefix("Bearer "))
        .and_then(|t| media_core::auth::verify_principal(PRINCIPAL, t, now()).ok());
    // reqwest sends an absolute form nowhere; the router wants the path.
    parts.headers.remove("host");
    let bytes = axum::body::to_bytes(body, 8 << 20)
        .await
        .unwrap_or_default();
    let req = Request::from_parts(parts, Body::from(bytes));
    let (answered, ran) = match side.serve(surface, req).await {
        Verdict::Refused(status) => return status.into_response(),
        Verdict::Empty(status) => match &hit {
            None => return status.into_response(),
            Some(_) => (status, None),
        },
        Verdict::Ran(status, body) => (status, body),
    };
    let route = hit.map_or_else(|| format!("{} UNKNOWN ROUTE", surface.name()), |r| r.key());
    if let Some(c) = claims {
        let r = Reached {
            route,
            sub: c.sub,
            role: c.role,
            answered: answered.as_u16(),
        };
        reached.lock().unwrap().entry(c.req_id).or_default().push(r);
    }
    let body = ran.unwrap_or_else(|| {
        // Enough for the playback grant to carry on to a direct-play URL, and
        // for a subtitle list to be read as an empty one.
        json!({"directPlay": true, "file": {"duration_secs": 60}, "subtitles": []})
            .to_string()
            .into()
    });
    ([("content-type", "application/json")], body).into_response()
}

/// Sonarr, Radarr, SABnzbd, TMDB, the recommender and crash reporting: a
/// plausible success for everything.
async fn third_party(req: Request) -> Response {
    let path = req.uri().path().to_string();
    let method = req.method().clone();
    let movies: Vec<Value> = [(1, "G"), (2, "PG"), (3, "R"), (4, "")]
        .iter()
        .map(|(id, cert)| {
            let mut m = json!({"id": id, "title": format!("m{id}"), "tmdbId": id, "year": 2000, "rootFolderPath": "/lib"});
            if !cert.is_empty() {
                m["certification"] = json!(cert);
            }
            m
        })
        .collect();
    let series: Vec<Value> = [(1, "TV-Y"), (2, "TV-MA")]
        .iter()
        .map(|(id, cert)| {
            json!({"id": id, "title": format!("s{id}"), "tvdbId": id, "certification": cert,
                "rootFolderPath": "/lib", "seasons": [{"seasonNumber": 1, "monitored": false}]})
        })
        .collect();
    let release = json!([{"guid": "g1", "indexerId": 1, "title": "r", "size": 1000,
        "seasonNumber": 1, "downloadAllowed": true, "rejected": false}]);
    let mut status = StatusCode::OK;
    let body = match path.as_str() {
        "/radarr/api/v3/movie" if method == Method::GET => json!(movies),
        "/sonarr/api/v3/series" if method == Method::GET => json!(series),
        "/radarr/api/v3/movie" | "/sonarr/api/v3/series" => {
            status = StatusCode::CREATED;
            json!({"id": 9, "title": "x"})
        }
        p if p.ends_with("/rootfolder") => {
            json!([{"id": 1, "path": "/lib", "accessible": true, "freeSpace": 9_000_000_000_000_i64}])
        }
        p if p.ends_with("/qualityprofile") => json!([{"id": 1, "name": "Any"}]),
        p if p.ends_with("/release") && method == Method::GET => release,
        p if p.contains("/api/v3/queue") => json!({"records": [], "totalRecords": 0}),
        p if p.contains("/api/v3/movie/") => movies[0].clone(),
        p if p.contains("/api/v3/series/") => series[0].clone(),
        p if p.contains("/api/v3/") => json!([]),
        p if p.starts_with("/tmdb/find/") => json!({"tv_results": [{"id": 5}]}),
        p if p.starts_with("/tmdb/") => {
            json!({"id": 5, "cast": [], "crew": [], "results": [], "episodes": []})
        }
        _ => json!({}),
    };
    (status, axum::Json(body)).into_response()
}

/// media.db with a title on each side of the cap, and a collection and a
/// podcast that belong to someone else. Deletes of those two are ignored, so
/// one caller's delete cannot decide another's status.
async fn seed_media(path: &str) {
    let db = media_core::db::Db::connect(path).await.expect("media.db");
    let mut sql = vec![];
    let file: PathBuf = PathBuf::from(path).with_file_name("clip.mp4");
    for id in 1..=6 {
        std::fs::write(file.with_file_name(format!("clip{id}.mp4")), b"clip").unwrap();
        sql.push(format!(
            "INSERT INTO media_files (id, path, size_bytes, mtime, container, duration_secs, \
             video_codec, video_height, audio_tracks_json, subtitle_tracks_json, scanned_at) \
             VALUES ({id}, '{}', 4, '0', 'mp4', 60, 'h264', 1080, '[]', '[]', '0')",
            file.with_file_name(format!("clip{id}.mp4")).display()
        ));
    }
    for id in 1..=4 {
        sql.push(format!(
            "INSERT INTO movies (id, tmdb_id, title, added_at, file_id) VALUES ({id}, {id}, 'm{id}', '0', {id})"
        ));
    }
    for id in 1..=2 {
        sql.push(format!(
            "INSERT INTO shows (id, tmdb_id, tvdb_id, title, added_at) VALUES ({id}, {id}, {id}, 's{id}', '0')"
        ));
        sql.push(format!(
            "INSERT INTO episodes (id, show_id, season, episode, file_id) VALUES ({id}, {id}, 1, 1, {})",
            id + 4
        ));
    }
    sql.push(format!(
        "INSERT INTO collections (id, sub, name, created_at, updated_at) VALUES (1, '{OTHER}', 'theirs', '0', '0')"
    ));
    sql.push(format!(
        "INSERT INTO podcasts (id, feed_url, title, added_at, owner_sub) \
         VALUES (1, 'http://127.0.0.1:9/feed', 'theirs', '0', '{OTHER}')"
    ));
    // Made far in the future, so that the day a session lives never ends.
    sql.push(format!(
        "INSERT INTO room_sessions (id, sub, name, layout, created_at) \
         VALUES (1, '{OTHER}', 'theirs', '2.0', 4102444800)"
    ));
    sql.push(format!(
        "INSERT INTO room_profiles (id, sub, name, layout, created_at, corrects, report_json, \
         taps, latency_samples, pairs_json) VALUES (1, '{OTHER}', 'theirs', '2.0', '0', 0, \
         '{{\"seats\":[],\"curve\":{{\"hz\":[],\"before_db\":[],\"predicted_after_db\":[]}}}}', \
         1, 0, '[]')"
    ));
    for t in ["collections", "podcasts", "room_sessions", "room_profiles"] {
        sql.push(format!(
            "CREATE TRIGGER keep_{t} BEFORE DELETE ON {t} BEGIN SELECT RAISE(IGNORE); END"
        ));
    }
    for s in sql {
        sqlx::query(sqlx::AssertSqlSafe(s.clone()))
            .execute(&db.pool)
            .await
            .unwrap_or_else(|e| panic!("seed: {e}: {s}"));
    }
    db.pool.close().await;
}
