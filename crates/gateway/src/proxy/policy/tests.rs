//! Every (route, caller, method) against a second statement of who may do
//! what, written out by path; the forwarder's wiring over HTTP against a
//! fake; and the source rules that keep a route from going around the tables.

use std::collections::BTreeSet;

use axum::extract::RawPathParams;
use axum::routing::MethodFilter;
use serde_json::json;

use super::super::fake::{Call, Fake, Route as FakeRoute};
use super::super::path::{Unroutable, resolve};
use super::*;
use crate::AppState;
use crate::testutil::{ADMIN, ALICE, BOB, Reply, json_req, member, send, state_in};

const METHODS: [Method; 9] = [
    Method::GET,
    Method::HEAD,
    Method::POST,
    Method::PUT,
    Method::DELETE,
    Method::PATCH,
    Method::OPTIONS,
    Method::TRACE,
    Method::CONNECT,
];

/// What a route is for, as the expected answers.
#[derive(Clone, Copy, Debug)]
enum For {
    Servers,
    Members,
    Admins,
    /// Members, a rated title.
    RatedTitle,
    /// The same, or the title's token.
    RatedTitleOrToken,
    /// Members; hidden by any cap.
    UnratedCatalog,
    /// A transcoder session: its token, or the owner signed in.
    OwnSession,
    LiveBrowse,
    LivePlay,
    LivePlayOrToken,
    TokenOnly,
    /// A playlist token's member, judged as signed in for live playback.
    Playlist,
}

const CALLERS: [CallerKind; 7] = [
    CallerKind::Anonymous,
    CallerKind::Revoked,
    CallerKind::Member,
    CallerKind::CappedMember,
    CallerKind::LinkedDevice,
    CallerKind::Admin,
    CallerKind::TokenHolder,
];
const RATINGS: [Rating; 3] = [Rating::Within, Rating::Above, Rating::Unknown];

fn expected(what: For, caller: CallerKind, live: bool, title: Rating) -> u16 {
    use CallerKind::*;
    let within = title == Rating::Within;
    match (what, caller) {
        (_, Anonymous | Revoked) => 401,
        (For::Servers, _) => 404,

        (
            For::RatedTitleOrToken | For::OwnSession | For::LivePlayOrToken | For::TokenOnly,
            TokenHolder,
        ) => 200,
        (_, TokenHolder) | (For::TokenOnly, _) => 401,

        (_, Admin) => 200,
        (For::Admins, _) => 403,
        (For::Members | For::OwnSession, _) => 200,
        (For::LiveBrowse, _) => {
            if live {
                200
            } else {
                403
            }
        }
        (For::RatedTitle | For::RatedTitleOrToken, CappedMember) => {
            if within {
                200
            } else {
                403
            }
        }
        (For::RatedTitle | For::RatedTitleOrToken, _) => 200,
        (For::UnratedCatalog, CappedMember) => 403,
        (For::UnratedCatalog, _) => 200,
        (For::LivePlay | For::LivePlayOrToken | For::Playlist, CappedMember) => 403,
        (For::LivePlay | For::LivePlayOrToken | For::Playlist, _) => {
            if live {
                200
            } else {
                403
            }
        }
    }
}

fn status(d: Deny) -> u16 {
    super::super::gate::deny(d).status().as_u16()
}

const MEDIA: &[(&str, &str, For)] = &[
    ("GET", "/health", For::Servers),
    ("GET", "/version", For::Servers),
    ("GET", "/api/media/movies", For::Members),
    ("GET", "/api/media/movies/{id}", For::Members),
    ("GET", "/api/media/shows", For::Members),
    ("GET", "/api/media/shows/{id}", For::Members),
    ("GET", "/api/media/shows/{id}/episodes", For::Members),
    ("GET", "/api/media/episodes", For::Members),
    ("GET", "/api/media/episodes/{id}", For::Members),
    ("GET", "/api/media/music/artists", For::Members),
    ("GET", "/api/media/music/albums", For::Members),
    ("GET", "/api/media/music/tracks", For::Members),
    ("POST", "/api/media/play/{kind}/{id}/grant", For::RatedTitle),
    ("GET", "/api/media/watch", For::Members),
    ("POST", "/api/media/watch", For::Members),
    ("DELETE", "/api/media/watch", For::Members),
    ("GET", "/api/media/watch/next-up", For::Members),
    ("POST", "/api/media/watch/bulk", For::Members),
    ("DELETE", "/api/media/watch/{kind}/{id}", For::Members),
    ("GET", "/api/media/playlists", For::Members),
    ("POST", "/api/media/playlists", For::Members),
    ("GET", "/api/media/playlists/{id}", For::Members),
    ("PUT", "/api/media/playlists/{id}", For::Members),
    ("DELETE", "/api/media/playlists/{id}", For::Members),
    ("POST", "/api/media/playlists/{id}/items", For::Members),
    ("PUT", "/api/media/playlists/{id}/items", For::Members),
    ("DELETE", "/api/media/playlists/{id}/items", For::Members),
    ("GET", "/api/media/collections", For::Members),
    ("POST", "/api/media/collections", For::Members),
    ("GET", "/api/media/collections/{id}", For::Members),
    ("PUT", "/api/media/collections/{id}", For::Members),
    ("DELETE", "/api/media/collections/{id}", For::Members),
    ("POST", "/api/media/collections/{id}/items", For::Members),
    ("DELETE", "/api/media/collections/{id}/items", For::Members),
    ("GET", "/api/media/photos", For::Members),
    ("GET", "/api/media/photos/{id}/file", For::Members),
    ("GET", "/api/media/images/{kind}/{id}", For::Members),
    ("GET", "/api/media/theme/show/{id}", For::Members),
    ("GET", "/api/media/audiobooks", For::Members),
    ("GET", "/api/media/audiobooks/{id}", For::Members),
    ("GET", "/api/media/youtube/channels", For::UnratedCatalog),
    ("GET", "/api/media/youtube/channel-art", For::UnratedCatalog),
    ("GET", "/api/media/youtube/videos", For::UnratedCatalog),
    (
        "GET",
        "/api/media/youtube/videos/{id}/thumb",
        For::UnratedCatalog,
    ),
    ("GET", "/api/media/podcasts", For::Members),
    ("POST", "/api/media/podcasts", For::Members),
    ("DELETE", "/api/media/podcasts/{id}", For::Members),
    ("POST", "/api/media/podcasts/{id}/refresh", For::Members),
    ("GET", "/api/media/podcasts/{id}/episodes", For::Members),
    ("GET", "/api/media/subtitles/status", For::Members),
    ("GET", "/api/media/subtitles/coverage", For::Admins),
    ("GET", "/api/media/subtitles/schedule", For::Admins),
    ("PUT", "/api/media/subtitles/schedule", For::Admins),
    (
        "GET",
        "/api/media/stream/{kind}/{id}/subtitles",
        For::RatedTitleOrToken,
    ),
    (
        "GET",
        "/api/media/stream/{kind}/{id}/subs/{file}",
        For::RatedTitleOrToken,
    ),
    ("GET", "/api/media/subtitles/{kind}/{id}", For::RatedTitle),
    (
        "GET",
        "/api/media/subtitles/{kind}/{id}/file",
        For::RatedTitle,
    ),
    (
        "POST",
        "/api/media/subtitles/{kind}/{id}/download",
        For::Admins,
    ),
    (
        "POST",
        "/api/media/subtitles/{kind}/{id}/transcribe",
        For::Admins,
    ),
    (
        "POST",
        "/api/media/subtitles/{kind}/{id}/prepare-picture",
        For::RatedTitle,
    ),
    ("GET", "/api/media/markers", For::Members),
    ("PUT", "/api/media/markers", For::Admins),
    ("DELETE", "/api/media/markers", For::Admins),
    ("GET", "/api/media/markers/coverage", For::Admins),
    (
        "GET",
        "/api/media/content-marks/{kind}/{id}",
        For::RatedTitle,
    ),
    ("PUT", "/api/media/content-marks", For::Admins),
    ("POST", "/api/media/content-marks/manual", For::Admins),
    ("GET", "/api/media/content-marks/review", For::Admins),
    (
        "GET",
        "/api/media/content-marks/review/{kind}/{id}",
        For::Admins,
    ),
    ("PUT", "/api/media/content-marks/{id}", For::Admins),
    ("POST", "/api/media/content-marks/reviewed", For::Admins),
    ("DELETE", "/api/media/content-marks/{id}", For::Admins),
    ("GET", "/api/media/content-reports", For::Admins),
    ("POST", "/api/media/content-reports", For::Members),
    ("GET", "/api/media/chapters/{kind}/{id}", For::RatedTitle),
    ("GET", "/api/media/moments", For::Admins),
    ("POST", "/api/media/moments/search", For::Servers),
    ("POST", "/api/media/import/backup", For::Servers),
    ("POST", "/api/media/import/watch", For::Servers),
    ("POST", "/api/media/scan", For::Admins),
    ("GET", "/api/media/scan/status", For::Admins),
    ("POST", "/api/media/refresh/{kind}/{id}", For::Admins),
    (
        "GET",
        "/api/media/match/{kind}/{id}/candidates",
        For::Admins,
    ),
    ("POST", "/api/media/match/{kind}/{id}", For::Admins),
    ("GET", "/api/media/duplicates", For::Admins),
    ("GET", "/api/media/language-checks", For::Admins),
    ("GET", "/api/media/second-reading", For::Admins),
    (
        "GET",
        "/api/media/stream/{kind}/{id}",
        For::RatedTitleOrToken,
    ),
    ("GET", "/api/media/room/sessions", For::Members),
    ("POST", "/api/media/room/sessions", For::Members),
    ("DELETE", "/api/media/room/sessions/{id}", For::Members),
    (
        "GET",
        "/api/media/room/sessions/{id}/signal.m4a",
        For::Members,
    ),
    (
        "POST",
        "/api/media/room/sessions/{id}/captures",
        For::Members,
    ),
    ("POST", "/api/media/room/sessions/{id}/solve", For::Members),
    ("GET", "/api/media/room/profiles", For::Members),
    ("DELETE", "/api/media/room/profiles/{id}", For::Members),
];

const TRANSCODE: &[(&str, &str, For)] = &[
    ("GET", "/health", For::Servers),
    ("GET", "/version", For::Servers),
    ("POST", "/api/transcode/grant", For::Servers),
    ("POST", "/api/transcode/warm", For::Servers),
    ("POST", "/api/transcode/langid", For::Servers),
    ("POST", "/api/transcode/subtext", For::Servers),
    ("POST", "/api/transcode/subtitles/prepare", For::Servers),
    ("POST", "/api/transcode/subtitles/tracks", For::Servers),
    ("POST", "/api/transcode/subtitles/track", For::Servers),
    (
        "GET",
        "/api/transcode/session/{id}/subtitles",
        For::OwnSession,
    ),
    (
        "GET",
        "/api/transcode/session/{id}/subs/{file}",
        For::OwnSession,
    ),
    (
        "GET",
        "/api/transcode/session/{id}/index.m3u8",
        For::OwnSession,
    ),
    (
        "GET",
        "/api/transcode/session/{id}/{segment}",
        For::OwnSession,
    ),
    (
        "POST",
        "/api/transcode/session/{id}/heartbeat",
        For::OwnSession,
    ),
    ("POST", "/api/transcode/session/{id}/seek", For::OwnSession),
    ("POST", "/api/transcode/session/{id}/stop", For::OwnSession),
    ("GET", "/api/transcode/sessions", For::Members),
];

const IPTV: &[(&str, &str, For)] = &[
    ("GET", "/healthz", For::Servers),
    (
        "POST",
        "/internal/members/{sub}/revoke-playlist-tokens",
        For::Servers,
    ),
    ("DELETE", "/internal/members/{sub}", For::Servers),
    ("POST", "/internal/availability", For::Servers),
    ("GET", "/internal/activity", For::Servers),
    ("GET", "/api/iptv/categories", For::LiveBrowse),
    ("GET", "/api/iptv/live", For::LiveBrowse),
    ("GET", "/api/iptv/vod", For::LiveBrowse),
    ("GET", "/api/iptv/vod/{id}", For::LiveBrowse),
    ("GET", "/api/iptv/series", For::LiveBrowse),
    ("GET", "/api/iptv/series/{id}", For::LiveBrowse),
    ("GET", "/api/iptv/epg/now", For::LiveBrowse),
    ("GET", "/api/iptv/epg/channel/{id}", For::LiveBrowse),
    ("GET", "/api/iptv/epg/grid", For::LiveBrowse),
    ("GET", "/api/iptv/epg/search", For::LiveBrowse),
    ("GET", "/api/iptv/favorites", For::LiveBrowse),
    ("POST", "/api/iptv/favorites", For::LiveBrowse),
    (
        "DELETE",
        "/api/iptv/favorites/{kind}/{item_id}",
        For::LiveBrowse,
    ),
    ("GET", "/api/iptv/history", For::LiveBrowse),
    ("POST", "/api/iptv/history", For::LiveBrowse),
    ("POST", "/api/iptv/playlist/token", For::LivePlay),
    ("GET", "/api/iptv/playlist/tokens", For::Members),
    ("DELETE", "/api/iptv/playlist/tokens/{jti}", For::Members),
    ("GET", "/api/iptv/playlist.m3u", For::Playlist),
    ("GET", "/api/iptv/sessions", For::Members),
    ("DELETE", "/api/iptv/sessions/{id}", For::Members),
    ("POST", "/api/iptv/stream/live/{id}/grant", For::LivePlay),
    ("POST", "/api/iptv/stream/catchup/{id}/grant", For::LivePlay),
    ("POST", "/api/iptv/stream/vod/{id}/grant", For::LivePlay),
    ("POST", "/api/iptv/stream/series/{id}/grant", For::LivePlay),
    ("GET", "/api/iptv/stream/live/{file}", For::TokenOnly),
    (
        "GET",
        "/api/iptv/stream/live/{id}/remux/index.m3u8",
        For::TokenOnly,
    ),
    (
        "GET",
        "/api/iptv/stream/live/{id}/remux/seg",
        For::TokenOnly,
    ),
    (
        "GET",
        "/api/iptv/stream/catchup/{id}/{start}/{file}",
        For::TokenOnly,
    ),
    ("GET", "/api/iptv/stream/vod/{id}/{ext}", For::TokenOnly),
    ("GET", "/api/iptv/stream/series/{id}/{ext}", For::TokenOnly),
    ("GET", "/api/iptv/stream/segment", For::TokenOnly),
    ("GET", "/api/dvr/recordings", For::LiveBrowse),
    ("POST", "/api/dvr/recordings", For::Admins),
    ("GET", "/api/dvr/recordings/{id}", For::LiveBrowse),
    ("DELETE", "/api/dvr/recordings/{id}", For::Admins),
    ("POST", "/api/dvr/recordings/{id}/grant", For::LivePlay),
    ("GET", "/api/dvr/recordings/{id}/play", For::LivePlayOrToken),
    (
        "GET",
        "/api/dvr/recordings/{id}/hls/{file}",
        For::LivePlayOrToken,
    ),
    ("GET", "/api/iptv/tuners", For::Admins),
    ("POST", "/api/iptv/tuners", For::Admins),
    ("POST", "/api/iptv/tuners/discover", For::Admins),
    ("GET", "/api/iptv/tuners/{device}/scan", For::Admins),
    ("POST", "/api/iptv/tuners/{device}/scan", For::Admins),
    ("GET", "/api/iptv/tuners/{device}/lineup", For::Admins),
    ("POST", "/api/iptv/tuners/{device}/lineup", For::Admins),
    (
        "PUT",
        "/api/iptv/tuners/{device}/channels/{stream_id}",
        For::Admins,
    ),
    ("DELETE", "/api/iptv/tuners/{device}", For::Admins),
    ("PATCH", "/api/dvr/recordings/{id}", For::Admins),
    ("GET", "/api/dvr/conflicts", For::LiveBrowse),
    ("GET", "/api/dvr/rules", For::LiveBrowse),
    ("POST", "/api/dvr/rules", For::Admins),
    ("POST", "/api/dvr/rules/preview", For::Admins),
    ("POST", "/api/dvr/rules/from-programme", For::Admins),
    ("GET", "/api/dvr/rules/{id}", For::LiveBrowse),
    ("PATCH", "/api/dvr/rules/{id}", For::Admins),
    ("DELETE", "/api/dvr/rules/{id}", For::Admins),
    ("GET", "/api/dvr/rules/{id}/upcoming", For::LiveBrowse),
    ("GET", "/api/dvr/recordings/{id}/markers", For::LiveBrowse),
    ("PUT", "/api/dvr/recordings/{id}/markers", For::Admins),
    (
        "DELETE",
        "/api/dvr/recordings/{id}/markers/{marker_id}",
        For::Admins,
    ),
];

/// A path of the pattern: each capture filled with its name.
fn sample(pattern: &str) -> String {
    pattern.replace(['{', '}'], "")
}

fn check<Id: Guarded>(spec: &[(&str, &str, For)]) {
    // The same routes, once each: a new one needs a line here as well.
    let mut listed: Vec<(&str, &str)> = spec.iter().map(|(m, p, _)| (*m, *p)).collect();
    let mut served: Vec<(&str, &str)> = Id::TABLE
        .iter()
        .map(|r| (r.method.as_str(), r.path))
        .collect();
    listed.sort_unstable();
    served.sort_unstable();
    assert_eq!(listed, served);

    let paths: BTreeSet<&str> = spec.iter().map(|(_, p, _)| *p).collect();
    for path in paths {
        for method in &METHODS {
            let ask = if *method == Method::HEAD {
                "GET"
            } else {
                method.as_str()
            };
            let row = spec.iter().find(|(m, p, _)| *p == path && *m == ask);
            let cell = format!("{method} {path}");
            match (resolve::<Id>(method, &sample(path)), row) {
                (Err(e), None) => assert_eq!(e, Unroutable::NoRoute, "{cell}"),
                (Ok(t), Some((_, _, what))) => {
                    assert_eq!((t.id().route_path(), t.path()), (path, &*sample(path)));
                    for caller in CALLERS {
                        for live in [true, false] {
                            for title in RATINGS {
                                let got = decide(t.id().policy(), caller, live, title)
                                    .map_or_else(status, |()| 200);
                                assert_eq!(
                                    got,
                                    expected(*what, caller, live, title),
                                    "{cell} as {caller:?}, live {live}, title {title:?}"
                                );
                            }
                        }
                    }
                }
                (got, want) => panic!("{cell}: {got:?}, listed {want:?}"),
            }
        }
    }
}

trait RoutePath: Guarded {
    fn route_path(self) -> &'static str {
        Self::TABLE.iter().find(|r| r.id == self).unwrap().path
    }
}
impl<Id: Guarded> RoutePath for Id {}

#[test]
fn every_route_caller_and_method_gets_its_answer() {
    check::<MediaRoute>(MEDIA);
    check::<TranscodeRoute>(TRANSCODE);
    check::<IptvRoute>(IPTV);
    check::<PlaybackRoute>(&[("POST", "/api/media/playback/{kind}/{id}", For::RatedTitle)]);
}

#[test]
fn only_an_allowed_decision_clears_a_request() {
    let target = resolve::<TranscodeRoute>(&Method::POST, "/api/transcode/warm").unwrap();
    let actor = || Actor::from_sub(ADMIN.into(), auth::Role::Admin);
    let denied = clear(&target, actor(), CallerKind::Admin, true, Rating::Within);
    assert_eq!(denied.unwrap_err(), Deny::NotFound);
    let target = resolve::<MediaRoute>(&Method::GET, "/api/media/movies/%37").unwrap();
    let c = clear(&target, actor(), CallerKind::Admin, true, Rating::Unknown).unwrap();
    assert_eq!(c.path(), "/api/media/movies/7");
    assert_eq!(
        (c.service(), c.method()),
        (Service::MediaCore, &Method::GET)
    );
}

// --- the services read the forwarded path as the gate did -------------------------------

/// An axum router serving `Id`'s table, built as the services build theirs,
/// that answers which route it chose and the captures it decoded.
fn echo<Id: Guarded + Send + Sync>() -> axum::Router {
    media_core::route_table::mount(Id::TABLE, |id: Id, m: MethodFilter| {
        axum::routing::on(m, move |params: RawPathParams| async move {
            let caps: Vec<(String, String)> = params
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect();
            axum::Json(json!({ "id": format!("{id:?}"), "caps": caps }))
        })
    })
}

async fn services_agree<Id: Guarded + Send + Sync>() {
    let app = echo::<Id>();
    let odd = [
        "7",
        "%37",
        "a%20b",
        "a+b",
        "x%3Fy%23z",
        "%25",
        "100%25",
        "%E2%82%AC",
        "~'()*!",
        "a:b@c;d=e,f&g",
        "grant",
        "%67rant",
        "index.m3u8",
        "status",
        "x%2Fy",
        "%2e%2e",
        "%2561",
        "",
    ];
    let mut agreed = 0;
    for r in Id::TABLE {
        for fill in odd {
            // The first capture odd and the rest plain, then all of them odd.
            let first = r.path.split('/').map(String::from);
            for all in [false, true] {
                let mut filled = false;
                let raw: Vec<String> = first
                    .clone()
                    .map(|s| match s.starts_with('{') {
                        true if all || !filled => {
                            filled = true;
                            fill.to_string()
                        }
                        true => "9".into(),
                        false => s,
                    })
                    .collect();
                let raw = raw.join("/");
                let method: Method = r.method.as_str().parse().unwrap();
                let Ok(t) = resolve::<Id>(&method, &raw) else {
                    continue;
                };
                let got = send(&app, json_req(method.as_str(), t.path(), None, None)).await;
                assert_eq!(got.status, 200, "{method} {raw} -> {}", t.path());
                let got: serde_json::Value = serde_json::from_str(&got.body).unwrap();
                assert_eq!(got["id"], format!("{:?}", t.id()), "{raw}");
                for cap in got["caps"].as_array().unwrap() {
                    let name = cap[0].as_str().unwrap();
                    assert_eq!(cap[1], t.capture(name), "{raw} {name}");
                }
                agreed += 1;
            }
        }
    }
    assert!(agreed >= Id::TABLE.len(), "{agreed}");
}

#[tokio::test]
async fn axum_reads_the_forwarded_path_as_the_gate_did() {
    services_agree::<MediaRoute>().await;
    services_agree::<TranscodeRoute>().await;
    services_agree::<IptvRoute>().await;
}

// --- over HTTP -----------------------------------------------------------------------

const SECRET: &str = "gateway-test-internal-secret-0123456789ab";

struct Env {
    app: axum::Router,
    fake: Fake,
    admin: String,
    alice: String,
    /// A kid profile: capped at PG.
    bob: String,
    _dir: tempfile::TempDir,
}

async fn env() -> Env {
    let fake = Fake::start(SECRET).await;
    let dir = tempfile::tempdir().unwrap();
    let p = |n: &str| dir.path().join(n).to_str().unwrap().to_string();
    std::fs::write(
        p("policies.json"),
        json!({ BOB: { "kid": true } }).to_string(),
    )
    .unwrap();
    let st: AppState = state_in(
        &dir,
        &[
            ("USE_MEDIA_CORE", "1"),
            ("DVR_ENABLED", "1"),
            ("ROOM_CORRECTION_ENABLED", "1"),
            ("MEDIA_CORE_URL", &format!("{}/mc", fake.url)),
            ("MEDIA_TRANSCODER_URL", &format!("{}/tc", fake.url)),
            ("IPTV_SERVICE_URL", &format!("{}/iptv", fake.url)),
            ("RADARR_URL", &format!("{}/radarr", fake.url)),
            ("MEDIA_DB_PATH", &p("media.db")),
            ("USER_POLICIES_PATH", &p("policies.json")),
        ],
    )
    .await;
    Env {
        admin: member(&st, ADMIN, "admin", "admin").await,
        alice: member(&st, ALICE, "alice", "user").await,
        bob: member(&st, BOB, "bob", "user").await,
        app: crate::router(st),
        fake,
        _dir: dir,
    }
}

impl Env {
    async fn ask(&self, method: &str, path: &str, cookie: Option<&str>) -> (Reply, Vec<Call>) {
        let r = send(&self.app, json_req(method, path, cookie, None)).await;
        (r, self.fake.settle().await)
    }
}

/// Every table row as an admin: the server-only ones and the ones that take
/// only a token send nothing; the rest arrive once, on their own path, with
/// the admin's principal.
#[tokio::test]
async fn an_admin_reaches_every_edge_route_and_no_server_route() {
    let e = env().await;
    let services = [
        ("/mc", MEDIA, "/api/media"),
        ("/tc", TRANSCODE, "/api/transcode"),
        ("/iptv", IPTV, "/api/"),
    ];
    for (prefix, spec, edge) in services {
        for (method, pattern, what) in spec {
            let path = sample(pattern);
            let (r, calls) = e.ask(method, &path, Some(&e.admin)).await;
            let cell = format!("{prefix} {method} {path}");
            match what {
                // Below the edge prefixes there is no proxy at all.
                For::Servers => {
                    assert_eq!(r.status, 404, "{cell}");
                    assert_eq!(calls.len(), 0, "{cell}");
                }
                For::TokenOnly | For::Playlist => {
                    assert_eq!(r.status, 401, "{cell}");
                    assert_eq!(calls.len(), 0, "{cell}");
                }
                _ => {
                    assert!(path.starts_with(edge), "{cell}");
                    assert_eq!(calls.len(), 1, "{cell}: {}", r.body);
                    assert_eq!(calls[0].path, format!("{prefix}{path}"));
                    assert_eq!(calls[0].principal["role"], "admin", "{cell}");
                }
            }
        }
    }
}

/// Outside the tables nothing is sent, whoever asks and however it is spelled.
#[tokio::test]
async fn a_path_outside_the_tables_is_a_404_that_sends_nothing() {
    let e = env().await;
    for (method, path) in [
        ("GET", "/api/media"),
        ("GET", "/api/media/"),
        ("GET", "/api/media/new-route"),
        ("GET", "/api/media/movies/"),
        ("GET", "/api/media//movies"),
        ("GET", "/api/media/movies/7%2Ffile"),
        ("GET", "/api/media/movies/%252e%252e"),
        ("PATCH", "/api/media/movies"),
        ("GET", "/api/media/scan"),
        ("GET", "/api/media/room"),
        ("GET", "/api/media/room/sessions/1"),
        ("GET", "/api/media/room/sessions/1/captures"),
        ("POST", "/api/media/room/sessions/1/captures/2"),
        ("GET", "/api/media/room/sessions/1/signal.wav"),
        ("GET", "/api/media/room/profiles/1"),
        ("GET", "/api/transcode"),
        ("GET", "/api/transcode/health"),
        ("POST", "/api/transcode/sessions"),
        ("POST", "/api/transcode/langid"),
        ("POST", "/api/transcode/%6cangid"),
        ("GET", "/api/iptv"),
        ("GET", "/api/iptv/internal/availability"),
        ("GET", "/api/iptv/sessions/s1"),
        ("PUT", "/api/dvr/recordings"),
        ("GET", "/api/dvr/recordings/r/files"),
    ] {
        let (r, calls) = e.ask(method, path, Some(&e.admin)).await;
        assert_eq!(
            (r.status.as_u16(), r.body.as_str()),
            (404, r#"{"error":"not_found"}"#),
            "{method} {path}"
        );
        assert_eq!(calls.len(), 0, "{method} {path}");
    }
}

/// Holes the catch-alls had: each was forwarded for any member.
#[tokio::test]
async fn routes_the_catch_all_left_open_are_closed() {
    let e = env().await;
    // The transcoder's language check takes a server file path.
    let (r, calls) = e.ask("POST", "/api/transcode/langid", Some(&e.alice)).await;
    assert_eq!((r.status.as_u16(), calls.len()), (404, 0));
    // The scan report names files on the server.
    let (r, calls) = e.ask("GET", "/api/media/scan/status", Some(&e.alice)).await;
    assert_eq!((r.status.as_u16(), calls.len()), (403, 0));
    assert!(r.body.contains("admin_only"), "{}", r.body);
    // The capability grant skipped the cap the playback grant applies. No
    // media.db here, so the title cannot be resolved: blocked under a cap.
    let grant = "/api/media/play/movie/7/grant";
    let (r, calls) = e.ask("POST", grant, Some(&e.bob)).await;
    assert_eq!((r.status.as_u16(), calls.len()), (403, 0));
    assert!(r.body.contains("rating_blocked"), "{}", r.body);
    let (_, calls) = e.ask("POST", grant, Some(&e.alice)).await;
    assert_eq!(calls.len(), 1, "an uncapped member still gets it");
    // A kind the gate does not know is blocked under a cap, not waved on.
    let (r, calls) = e.ask("GET", "/api/media/stream/film/7", Some(&e.bob)).await;
    assert_eq!((r.status.as_u16(), calls.len()), (403, 0));
    let (_, calls) = e
        .ask("GET", "/api/media/stream/audiobook/7", Some(&e.bob))
        .await;
    assert_eq!(calls.len(), 1, "audiobooks carry no certification");
}

/// Admin work is refused at the gateway, not left to each service's posture.
#[tokio::test]
async fn a_member_never_reaches_an_admin_route() {
    let e = env().await;
    for spec in [MEDIA, IPTV] {
        for (method, pattern, _) in spec.iter().filter(|s| matches!(s.2, For::Admins)) {
            let (r, calls) = e.ask(method, &sample(pattern), Some(&e.alice)).await;
            assert_eq!(
                (r.status.as_u16(), calls.len()),
                (403, 0),
                "{method} {pattern}"
            );
        }
    }
}

/// A title id with URL syntax in it stays one path segment on the grant's
/// own calls too.
#[tokio::test]
async fn the_playback_grant_keeps_an_id_in_its_segment() {
    let e = env().await;
    e.fake.set_routes(vec![FakeRoute::json(
        "POST",
        "/mc/api/media/play/movie/7%3Fx%23y/grant",
        404,
        json!({}),
    )]);
    let path = "/api/media/playback/movie/7%3Fx%23y";
    let (r, calls) = e.ask("POST", path, Some(&e.alice)).await;
    assert_eq!(r.status, 404);
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].path, "/mc/api/media/play/movie/7%3Fx%23y/grant");
    assert_eq!(calls[0].query, "");
}

// --- the source --------------------------------------------------------------------------

/// Fake upstreams for the iptv tests, and the `#[cfg(test)]` line that keeps
/// each out of the service.
const TEST_ONLY: [(&str, &str, &str); 2] = [
    (
        "/iptv/src/livestart_bench/origin.rs",
        "lib.rs",
        "mod livestart_bench;",
    ),
    (
        "/iptv/src/tuner/testsupport.rs",
        "tuner.rs",
        "pub(crate) mod testsupport;",
    ),
];

#[test]
fn the_fake_upstreams_are_never_built_into_the_service() {
    let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../iptv/src");
    for (file, parent, decl) in TEST_ONLY {
        let text = std::fs::read_to_string(src.join(parent)).unwrap();
        assert!(text.contains(&format!("#[cfg(test)]\n{decl}\n")), "{file}");
    }
}

fn sources(dir: &std::path::Path, out: &mut Vec<(String, String)>) {
    for e in std::fs::read_dir(dir).unwrap().flatten() {
        let path = e.path();
        let name = path.to_str().unwrap().replace('\\', "/");
        if path.is_dir() {
            sources(&path, out);
        } else if name.ends_with(".rs")
            && !["/tests.rs", "/testsupport.rs", "/testpanel.rs"]
                .iter()
                .any(|t| name.ends_with(t))
            && !name.contains("/src/dvr/tests/")
            && !TEST_ONLY.iter().any(|(t, _, _)| name.ends_with(t))
        {
            let text = std::fs::read_to_string(&path).unwrap();
            // Up to the inline test module, if any.
            let end = text
                .match_indices("#[cfg(test)]\n")
                .find(|(i, m)| {
                    let rest = text[i + m.len()..].trim_start();
                    rest.lines()
                        .next()
                        .is_some_and(|l| l.contains("mod ") && l.ends_with('{'))
                })
                .map_or(text.len(), |(i, _)| i);
            out.push((name, text[..end].to_string()));
        }
    }
}

/// A service route exists only as a table row: nothing in a service's source
/// registers one by hand, where the gateway would never hear of it.
#[test]
fn the_services_register_routes_only_from_their_tables() {
    let crates = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut seen = 0;
    for service in ["media-core", "transcoder", "iptv"] {
        let mut files = vec![];
        sources(&crates.join(service).join("src"), &mut files);
        for (name, text) in files {
            // The live start benchmark's fake provider and driver: exempt only
            // while no shipped build has the module.
            if name.contains("iptv/src/livestart_bench") {
                let lib = include_str!("../../../../iptv/src/lib.rs");
                assert_eq!(lib.matches("mod livestart_bench").count(), 1);
                assert!(lib.contains("#[cfg(test)]\nmod livestart_bench;"), "{name}");
                continue;
            }
            if name.ends_with("media-core/src/route_table.rs") {
                assert_eq!(text.matches(".route(").count(), 1, "{name}");
                seen += 1;
                continue;
            }
            for call in [
                ".route(",
                ".route_service(",
                ".nest(",
                ".nest_service(",
                ".fallback(",
                ".fallback_service(",
            ] {
                assert!(
                    !text.contains(call),
                    "{name}: `{call}`: add the route to emerald_contracts::routes instead"
                );
            }
            seen += text.matches("mount(").count();
        }
    }
    assert!(seen >= 4, "each service mounts its table");
}

/// The proxies hold no client of their own. The one catch-all handler per
/// proxy forwards through [`super::super::Proxy::send`], which takes a
/// [`Cleared`]; only the playback grant composes calls itself.
#[test]
fn no_proxy_handler_sends_around_the_core() {
    for (name, text) in [
        ("transcode.rs", include_str!("../transcode.rs")),
        ("iptv.rs", include_str!("../iptv.rs")),
        ("gate.rs", include_str!("../gate.rs")),
    ] {
        for way in ["emerald_fetch", "upstream", ".dial("] {
            assert!(!text.contains(way), "{name}: {way}");
        }
    }
    let media = include_str!("../media.rs");
    let handler = media
        .split("async fn proxy(")
        .nth(1)
        .and_then(|t| t.split("\n}\n").next())
        .unwrap();
    assert!(handler.contains(".send(") && !handler.contains(".upstream"));
    // The grant's, the readiness probe's and the erasure's calls.
    assert_eq!(media.matches(".client()").count(), 5);
    assert!(!media.contains(".dial("));
}
