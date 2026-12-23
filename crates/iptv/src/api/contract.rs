//! The iptv service's slice of the API contract (contract/parts/iptv.json):
//! the walked route table (DVR mounted), one operation per route and
//! in-process conformance against tests/vectors/api-iptv.json. Test-only.
//!
//! Clients reach /api/iptv and /api/dvr through the gateway, which checks
//! the session, the live section and the rating cap, then forwards an
//! internal-principal bearer; the auth class recorded here is what this
//! service itself demands. List and detail schemas are schemars-derived from
//! the `catalog` structs the handlers serialize.

use std::sync::Arc;

use api_contract::part::auth::{INTERNAL, INTERNAL_OPEN, STREAM_TOKEN, STREAM_TOKEN_OR_SESSION};
use api_contract::schema::source::{DECLARED, DERIVED};
use api_contract::{
    Op, Part, Reg, RouteEntry, any, arr, constant, enum_str, int, nullable, num, obj, op, string,
};
use serde_json::{Value, json};

use super::*;
use crate::catalog::tests::{channel, exec, pool, prog};
use crate::config::test_config;

pub(super) const PRINCIPAL_SECRET: &str = "pppppppppppppppppppppppppppppppppppppppp";

pub(super) async fn state() -> (AppState, SqlitePool, tempfile::TempDir) {
    let (pool, dir) = pool().await;
    let rec = dir.path().join("rec");
    let config = test_config(&[
        ("MEDIA_INTERNAL_PRINCIPAL_MODE", "enforce"),
        ("INTERNAL_PRINCIPAL_SECRET", PRINCIPAL_SECRET),
        ("DVR_ENABLED", "1"),
        ("DVR_DIR", rec.to_str().unwrap()),
        ("IPTV_FFMPEG_BIN", "/nonexistent/eex-test/ffmpeg"),
        // Loopback port 9 refuses: nothing here reaches a provider.
        ("XTREAM_HOST", "http://127.0.0.1:9"),
        ("XTREAM_USERNAME", "u"),
        ("XTREAM_PASSWORD", "p"),
    ]);
    (AppState::new(pool.clone(), Arc::new(config)), pool, dir)
}

pub(crate) async fn routes() -> Vec<RouteEntry> {
    let (state, _pool, _dir) = state().await;
    api_contract::walk(&router(state))
}

fn err() -> Value {
    api_contract::part::generic_error()
}

/// Session-style routes: the principal layer's 401, `{"error": code}` bodies.
fn api(method: &str, path: &str) -> Op {
    op(method, path)
        .auth(INTERNAL)
        .json(401, err(), DECLARED)
        .json(500, err(), DECLARED)
}

fn list(o: Op) -> Op {
    o.q("categoryId?", int())
        .q("q?", string())
        .q("limit?", int())
        .q("offset?", int())
}

/// A stream-token byte route.
fn bytes(path: &str, summary: &str, content_type: &str) -> Op {
    op("GET", path)
        .tag("live-stream")
        .sum(summary)
        .auth(STREAM_TOKEN)
        .client("live")
        .q("t", string())
        .binary(200, content_type, "The stream")
        .binary(206, content_type, "A byte range")
        .json(
            401,
            obj(&[("error", string()), ("detail?", string())]),
            DECLARED,
        )
        .json(400, err(), DECLARED)
        .json(404, err(), DECLARED)
        .json(502, err(), DECLARED)
        .unspecified(
            503,
            "source unavailable: {ok:false, reason, available_alternatives}",
        )
        .json(500, err(), DECLARED)
}

fn grant(path: &str, summary: &str, body: Value) -> Op {
    api("POST", path)
        .tag("live-stream")
        .sum(summary)
        .client("live")
        .body(body, DECLARED)
        .json(400, err(), DECLARED)
        .json(404, err(), DECLARED)
        .json(
            429,
            obj(&[
                ("ok", constant(json!(false))),
                ("reason", constant(json!("iptv_concurrency_limit"))),
                ("limit", int()),
                ("current", int()),
                ("sessions", arr(any())),
            ]),
            DECLARED,
        )
        .json(
            503,
            obj(&[("ok", constant(json!(false))), ("reason", string())]),
            DECLARED,
        )
        .json(502, err(), DECLARED)
}

fn operations(reg: &mut Reg) -> Vec<Op> {
    let stream_grant = reg.def(
        "StreamGrant",
        obj(&[
            ("url", string()),
            ("delivery", enum_str(&["mpegts", "hls", "progressive"])),
            ("mime?", string()),
            ("sessionId?", string()),
        ]),
    );
    let stream_kind = reg.r::<crate::concurrency::Kind>();
    let session_row = reg.def(
        "StreamSessionView",
        obj(&[
            ("sessionId", string()),
            ("sub", nullable(string())),
            ("kind", stream_kind),
            ("resourceId", string()),
            ("title", nullable(string())),
            ("resolvedTitle", nullable(string())),
            ("ip", nullable(string())),
            ("startedAt", int()),
            ("lastSeen", int()),
        ]),
    );
    let recording = reg.r::<crate::dvr::Recording>();
    let programme = reg.r::<catalog::Programme>();
    let kinds = enum_str(&["live", "vod", "series"]);

    vec![
        // --- catalog ----------------------------------------------------------
        api("GET", "/api/iptv/categories")
            .tag("live")
            .sum("Categories of one kind")
            .client("live")
            .q("kind", kinds.clone())
            .ok_derived(arr(reg.r::<catalog::Category>()))
            .json(400, err(), DECLARED),
        list(api("GET", "/api/iptv/live"))
            .tag("live")
            .sum("Live channels, paged")
            .client("live")
            .ok_derived(reg.r::<catalog::Page<catalog::LiveItem>>()),
        list(api("GET", "/api/iptv/vod"))
            .tag("live")
            .sum("Provider VOD titles, paged")
            .ok_derived(reg.r::<catalog::Page<catalog::VodItem>>()),
        api("GET", "/api/iptv/vod/{id}")
            .tag("live")
            .sum("One provider VOD title")
            .ok_derived(reg.r::<catalog::VodDetail>())
            .json(400, err(), DECLARED)
            .json(404, err(), DECLARED),
        list(api("GET", "/api/iptv/series"))
            .tag("live")
            .sum("Provider series, paged")
            .ok_derived(reg.r::<catalog::Page<catalog::SeriesItem>>()),
        api("GET", "/api/iptv/series/{id}")
            .tag("live")
            .sum("One provider series with its seasons and episodes")
            .ok_derived(reg.r::<catalog::SeriesDetail>())
            .json(400, err(), DECLARED)
            .json(404, err(), DECLARED),
        // --- EPG ----------------------------------------------------------------
        api("GET", "/api/iptv/epg/now")
            .tag("epg")
            .sum("Now and next for a list of channels")
            .client("epg")
            .q("channelIds", string())
            .ok_derived(arr(reg.r::<catalog::NowRow>())),
        api("GET", "/api/iptv/epg/channel/{id}")
            .tag("epg")
            .sum("One channel's programmes in a window (default 24 h from now)")
            .client("epg")
            .q("from?", string())
            .q("to?", string())
            .ok_derived(arr(programme))
            .json(400, err(), DECLARED),
        api("GET", "/api/iptv/epg/grid")
            .tag("epg")
            .sum("The guide grid: channels with their programmes in a window (gzip when large)")
            .client("epg")
            .q("categoryId?", int())
            .q("categoryIds?", string())
            .q("q?", string())
            .q("hasEpg?", string())
            .q("limit?", int())
            .q("from?", string())
            .q("to?", string())
            .ok_derived(arr(reg.r::<catalog::GridRow>()))
            .json(400, err(), DECLARED),
        api("GET", "/api/iptv/epg/search")
            .tag("epg")
            .sum("Search programmes across the whole synced guide")
            .client("epg")
            .client("search")
            .gate("rate-limited")
            .q("q", string())
            .q("limit?", int())
            .q("from?", string())
            .q("to?", string())
            .ok_derived(reg.r::<catalog::SearchResult>())
            .json(400, err(), DECLARED)
            .json(429, err(), DECLARED),
        // --- favorites, history ---------------------------------------------
        api("GET", "/api/iptv/favorites")
            .tag("live")
            .sum("The member's favorites")
            .client("live")
            .ok_derived(arr(reg.r::<super::Favorite>())),
        api("POST", "/api/iptv/favorites")
            .tag("live")
            .sum("Add a favorite")
            .client("live")
            .body(obj(&[("kind", kinds.clone()), ("itemId", string())]), DECLARED)
            .empty(201, "Added (or already present)")
            .json(400, err(), DECLARED),
        api("DELETE", "/api/iptv/favorites/{kind}/{item_id}")
            .tag("live")
            .sum("Remove a favorite")
            .client("live")
            .path_param("kind", kinds.clone())
            .empty(204, "Removed")
            .json(400, err(), DECLARED),
        api("GET", "/api/iptv/history")
            .tag("live")
            .sum("The member's provider watch history")
            .q("kind?", string())
            .q("limit?", int())
            .ok_derived(arr(reg.r::<super::HistoryRow>()))
            .json(400, err(), DECLARED),
        api("POST", "/api/iptv/history")
            .tag("live")
            .sum("Upsert a watch position")
            .body(
                obj(&[
                    ("kind", string()),
                    ("itemId", string()),
                    ("positionSecs?", num()),
                    ("durationSecs?", nullable(num())),
                    ("completed?", any()),
                ]),
                DECLARED,
            )
            .empty(201, "Stored")
            .json(400, err(), DECLARED),
        // --- playlist tokens ----------------------------------------------
        api("POST", "/api/iptv/playlist/token")
            .tag("playlist")
            .sum("Mint a 90-day M3U export token")
            .body(obj(&[("deviceName?", string())]), DECLARED)
            .ok_derived(reg.r::<crate::playlist::Minted>())
            .json(400, err(), DECLARED)
            .json(413, err(), DECLARED),
        api("GET", "/api/iptv/playlist/tokens")
            .tag("playlist")
            .sum("The member's playlist tokens")
            .json(
                200,
                obj(&[("tokens", arr(reg.r::<crate::playlist::TokenView>()))]),
                DERIVED,
            ),
        api("DELETE", "/api/iptv/playlist/tokens/{jti}")
            .tag("playlist")
            .sum("Revoke a playlist token (own, or any as admin)")
            .gate("owner-or-admin")
            .ok(api_contract::ok_true())
            .json(403, err(), DECLARED)
            .json(404, err(), DECLARED)
            .json(409, err(), DECLARED),
        op("GET", "/api/iptv/playlist.m3u")
            .tag("playlist")
            .sum("The M3U export for external players")
            .auth(STREAM_TOKEN)
            .q("t", string())
            .binary(200, "audio/x-mpegurl", "The playlist")
            .json(401, obj(&[("error", string()), ("detail?", string())]), DECLARED)
            .json(500, err(), DECLARED),
        // --- sessions ---------------------------------------------------------
        api("GET", "/api/iptv/sessions")
            .tag("live-stream")
            .sum("Active stream sessions: the member's own (admin: everyone's) and the provider's connection count")
            .client("live")
            .json(
                200,
                obj(&[
                    ("self", string()),
                    (
                        "upstream",
                        nullable(obj(&[
                            ("activeConnections", num()),
                            ("maxConnections", num()),
                            ("status", any()),
                        ])),
                    ),
                    ("ours", arr(session_row)),
                ]),
                DECLARED,
            ),
        api("DELETE", "/api/iptv/sessions/{id}")
            .tag("live-stream")
            .sum("Release a stream session (own, or any as admin)")
            .gate("owner-or-admin")
            .client("live")
            .ok(obj(&[("ok", constant(json!(true))), ("released", string())]))
            .json(403, err(), DECLARED)
            .json(404, err(), DECLARED)
            .json(409, obj(&[("error", string()), ("message", string())]), DECLARED),
        // --- tune: grants and bytes ---------------------------------------
        grant(
            "/api/iptv/stream/live/{id}/grant",
            "Tune a live channel: take a concurrency slot and get a tokenised stream URL (MPEG-TS, or an HLS remux for AVPlayer-class clients)",
            obj(&[("delivery?", string()), ("player?", string())]),
        )
        .json(200, stream_grant.clone(), DECLARED),
        grant(
            "/api/iptv/stream/catchup/{id}/grant",
            "Tune a time-shifted window of a channel with catch-up",
            obj(&[("start_utc?", string()), ("startUtc?", string()), ("durationMin?", num()), ("duration_min?", num())]),
        )
        .json(200, stream_grant.clone(), DECLARED),
        grant(
            "/api/iptv/stream/vod/{id}/grant",
            "Get a tokenised URL for a provider VOD title",
            obj(&[]),
        )
        .json(200, stream_grant.clone(), DECLARED),
        grant(
            "/api/iptv/stream/series/{id}/grant",
            "Get a tokenised URL for a provider series episode",
            obj(&[]),
        )
        .json(200, stream_grant.clone(), DECLARED),
        bytes(
            "/api/iptv/stream/live/{file}",
            "Live MPEG-TS bytes (`{streamId}.ts`)",
            "video/mp2t",
        ),
        bytes(
            "/api/iptv/stream/live/{id}/remux/index.m3u8",
            "The HLS manifest of a live remux session",
            "application/vnd.apple.mpegurl",
        ),
        bytes(
            "/api/iptv/stream/live/{id}/remux/seg",
            "One segment of a live remux session",
            "video/mp2t",
        )
        .q("n?", string()),
        bytes(
            "/api/iptv/stream/catchup/{id}/{start}/{file}",
            "Catch-up MPEG-TS bytes (`{durationMin}.ts`)",
            "video/mp2t",
        ),
        bytes(
            "/api/iptv/stream/vod/{id}/{ext}",
            "Provider VOD bytes (range-seekable) or a rewritten HLS playlist",
            "video/*",
        ),
        bytes(
            "/api/iptv/stream/series/{id}/{ext}",
            "Provider series episode bytes or a rewritten HLS playlist",
            "video/*",
        ),
        op("GET", "/api/iptv/stream/segment")
            .tag("live-stream")
            .sum("An HLS sub-resource (variant playlist or segment) named by a signed token")
            .auth(STREAM_TOKEN)
            .client("live")
            .q("u", string())
            .binary(200, "*/*", "The sub-resource")
            .binary(206, "*/*", "A byte range")
            .json(401, obj(&[("error", string()), ("detail?", string())]), DECLARED)
            .json(400, err(), DECLARED)
            .json(502, err(), DECLARED)
            .json(500, err(), DECLARED),
        // --- DVR ----------------------------------------------------------------
        api("GET", "/api/dvr/recordings")
            .tag("dvr")
            .sum("Every recording")
            .client("dvr")
            .json(200, obj(&[("recordings", arr(recording.clone()))]), DERIVED),
        api("POST", "/api/dvr/recordings")
            .tag("dvr")
            .sum("Schedule a recording (admin)")
            .gate("admin")
            .client("dvr")
            .body(
                obj(&[
                    ("channel_stream_id", num()),
                    ("channel_name", string()),
                    ("title", string()),
                    ("start_utc", string()),
                    ("stop_utc", string()),
                ]),
                DECLARED,
            )
            .json(201, obj(&[("recording", recording.clone())]), DERIVED)
            .unspecified(400, "{error, ...}: validation failure")
            .json(403, err(), DECLARED)
            .unspecified(409, "{error, ...}: tuner-slot conflict or duplicate"),
        api("GET", "/api/dvr/recordings/{id}")
            .tag("dvr")
            .sum("One recording")
            .client("dvr")
            .json(200, obj(&[("recording", recording)]), DERIVED)
            .json(404, err(), DECLARED),
        api("DELETE", "/api/dvr/recordings/{id}")
            .tag("dvr")
            .sum("Cancel a running recording or delete a finished one (admin)")
            .gate("admin")
            .client("dvr")
            .ok(obj(&[("status", string())]))
            .json(403, err(), DECLARED)
            .json(404, err(), DECLARED),
        api("POST", "/api/dvr/recordings/{id}/grant")
            .tag("dvr")
            .sum("Get a tokenised playback URL for a completed recording")
            .client("dvr")
            .json(200, stream_grant, DECLARED)
            .json(404, err(), DECLARED),
        op("GET", "/api/dvr/recordings/{id}/play")
            .tag("dvr")
            .sum("The recorded MPEG-TS, range-seekable")
            .auth(STREAM_TOKEN_OR_SESSION)
            .client("dvr")
            .q("t?", string())
            .binary(200, "video/mp2t", "The recording")
            .binary(206, "video/mp2t", "A byte range")
            .binary(416, "", "Unsatisfiable range")
            .json(401, obj(&[("error", string()), ("detail?", string())]), DECLARED)
            .json(404, err(), DECLARED)
            .json(500, err(), DECLARED),
        // --- private listener -------------------------------------------------
        op("GET", "/healthz")
            .tag("internal")
            .sum("Liveness (private listener)")
            .auth(INTERNAL_OPEN)
            .binary(200, "text/plain", "ok"),
        api("POST", "/internal/members/{sub}/revoke-playlist-tokens")
            .tag("internal")
            .sum("Revoke every playlist token of a member (gateway only)")
            .ok(obj(&[("ok", constant(json!(true))), ("revoked", int())]))
            .json(400, err(), DECLARED),
        api("DELETE", "/internal/members/{sub}")
            .tag("internal")
            .sum("Erase a member's iptv data (gateway only)")
            .unspecified(200, "deletion counts")
            .json(400, err(), DECLARED),
        api("POST", "/internal/availability")
            .tag("internal")
            .sum("Which provider titles are still available (gateway only)")
            .body_untyped("application/json", "id list")
            .unspecified(200, "availability map")
            .json(400, err(), DECLARED),
    ]
}

pub(crate) async fn part() -> Part {
    let mut reg = Reg::default();
    let ops = operations(&mut reg);
    Part::new("iptv", routes().await, ops, reg.finish())
}

#[tokio::test]
async fn contract_part_is_current() {
    api_contract::check_part(&part().await, &Default::default());
}

fn bearer(sub: &str, role: &str) -> String {
    let now = Utc::now().timestamp();
    let claims = InternalClaims {
        iss: "eex".into(),
        sub: sub.into(),
        role: role.into(),
        auth_mode: "plex".into(),
        server_id: "srv".into(),
        device_id: None,
        req_id: "contract".into(),
        iat: now,
        exp: now + 300,
    };
    format!(
        "Bearer {}",
        internal_principal::encrypt_with_secret(PRINCIPAL_SECRET.as_bytes(), &claims)
    )
}

/// Replay tests/vectors/api-iptv.json against the real router over a seeded
/// catalog: two channels in one category, with guide data around now.
#[tokio::test]
async fn real_responses_conform_to_the_contract() {
    let part = part().await;
    let (state, pool, _dir) = state().await;
    exec(
        &pool,
        "INSERT INTO categories (kind, category_id, name, parent_id) VALUES ('live', 10, 'News', NULL)",
    )
    .await;
    channel(
        &pool,
        42,
        1,
        "BBC One",
        Some("http://img/bbc.png"),
        Some("bbc1.uk"),
        10,
    )
    .await;
    channel(&pool, 43, 2, "BBC Two", None, Some("bbc2.uk"), 10).await;
    let now = Utc::now();
    let at = |mins: i64| iso(now + chrono::Duration::minutes(mins));
    prog(
        &pool,
        "bbc1.uk",
        &at(-30),
        &at(30),
        "Contract News",
        Some("Headlines"),
    )
    .await;
    prog(&pool, "bbc1.uk", &at(30), &at(90), "Contract Weather", None).await;
    prog(&pool, "bbc2.uk", &at(-10), &at(50), "Contract Quiz", None).await;
    let app = router(state);

    let file = api_contract::flows::load("tests/vectors/api-iptv.json");
    let mut rec = api_contract::part::Recorder::new(&part);
    let failures = api_contract::flows::replay(&app, &file, &mut rec, |actor| match actor {
        "anonymous" => vec![],
        "member" => vec![("authorization".into(), bearer("plex:7", "user"))],
        "admin" => vec![("authorization".into(), bearer("plex:42", "admin"))],
        other => panic!("unknown actor {other}"),
    })
    .await;
    api_contract::check_conformance(&rec.finish(), &failures);
}
