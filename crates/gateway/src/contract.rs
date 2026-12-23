//! The gateway's slice of the API contract (contract/parts/gateway.json):
//! the walked route table of the real edge router, one operation per route,
//! the auth class of every client-reachable operation derived by probing the
//! real gates (contract/parts/gateway-probes.json) and in-process
//! conformance against tests/vectors/api-gateway.json. Test-only.
//!
//! The `/api/media`, `/api/transcode`, `/api/iptv` and `/api/dvr` routes hand
//! requests to a sidecar: those operations carry a `forward` naming the part
//! whose own operations supply the schemas, and the assembler expands them.

use std::collections::{BTreeMap, BTreeSet};

use api_contract::part::auth::{ADMIN, PUBLIC, SESSION, STREAM_TOKEN, STREAM_TOKEN_OR_SESSION};
use api_contract::schema::source::{DECLARED, DERIVED};
use api_contract::{
    Op, Part, Reg, RouteEntry, any, boolean, constant, enum_str, int, map_of, nullable, num, obj,
    ok_true, op, string,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::proxy::fake::{Fake, Route};
use crate::testutil::{self, ADMIN as ADMIN_SUB, ALICE, BOB, CAROL};

/// Everything on: media-core, IPTV, DVR.
const FULL: &[(&str, &str)] = &[("USE_MEDIA_CORE", "1"), ("DVR_ENABLED", "1")];
/// No media-core (the TMDB artwork redirect appears), no IPTV, no DVR.
const BARE: &[(&str, &str)] = &[("IPTV_DISABLED", "1")];
const SECRET: &str = "gateway-test-internal-secret-0123456789ab";

async fn walk_with(extra: &[(&str, &str)]) -> Vec<RouteEntry> {
    let dir = tempfile::tempdir().unwrap();
    let st = testutil::user_state(&dir, extra).await;
    api_contract::walk(&crate::app::api_routes(&st))
}

/// The union of the route tables of both configurations.
pub(crate) async fn routes() -> Vec<RouteEntry> {
    let mut all: BTreeSet<RouteEntry> = walk_with(FULL).await.into_iter().collect();
    all.extend(walk_with(BARE).await);
    all.into_iter().collect()
}

/// The routes the merged auth router contributes (contract/parts/auth.json
/// documents them).
async fn auth_keys() -> BTreeSet<(String, String)> {
    let dir = tempfile::tempdir().unwrap();
    let st = testutil::user_state(&dir, &[]).await;
    api_contract::walk::pairs(&api_contract::walk(&auth::router(st.auth.clone())))
        .into_iter()
        .collect()
}

fn err() -> Value {
    api_contract::part::generic_error()
}

fn unauthenticated() -> Value {
    obj(&[
        ("error", constant(json!("unauthenticated"))),
        ("reason?", string()),
    ])
}

fn session(method: &str, path: &str) -> Op {
    op(method, path)
        .auth(SESSION)
        .json(401, unauthenticated(), DECLARED)
        .json(500, err(), DECLARED)
}

fn admin(method: &str, path: &str) -> Op {
    session(method, path).auth(ADMIN).json(
        403,
        obj(&[("error", string()), ("reason?", string())]),
        DECLARED,
    )
}

/// A read relayed from Radarr/Sonarr/SABnzbd/TMDB: the upstream's JSON,
/// passed through. Explicitly untyped.
fn relay(o: Op, upstream: &str) -> Op {
    o.untyped(200, &format!("{upstream}'s JSON, relayed as-is"))
        .untyped(400, &format!("{upstream}'s own refusal, relayed"))
        .untyped(404, &format!("{upstream}'s own not-found, relayed"))
        .json(
            403,
            obj(&[("error", string()), ("reason?", string())]),
            DECLARED,
        )
        .unspecified(502, "upstream failure envelope")
        .json(503, err(), DECLARED)
}

/// A gateway-built answer the contract does not type yet.
fn built(o: Op, what: &str) -> Op {
    o.unspecified(200, what)
        .unspecified(400, "{error, ...}")
        .json(
            403,
            obj(&[("error", string()), ("reason?", string())]),
            DECLARED,
        )
        .json(404, err(), DECLARED)
        .unspecified(409, "{error, ...}")
        .json(429, err(), DECLARED)
        .unspecified(502, "upstream failure envelope")
        .json(503, err(), DECLARED)
}

fn arr_ops(app: &str, reg_ops: &mut Vec<Op>) {
    let (base, item, name) = match app {
        "radarr" => ("/api/radarr/api/v3", "movie", "Radarr"),
        _ => ("/api/sonarr/api/v3", "series", "Sonarr"),
    };
    let p = |tail: &str| format!("{base}{tail}");
    let tag = app;
    for tail in ["/system/status", "/qualityprofile", "/rootfolder", "/queue"] {
        reg_ops.push(
            relay(session("GET", &p(tail)), name)
                .tag(tag)
                .sum(&format!("{name} {tail}, forwarded")),
        );
    }
    reg_ops.push(
        relay(session("GET", &p(&format!("/{item}"))), name)
            .tag(tag)
            .sum(&format!("The {name} library, forwarded"))
            .client("requests"),
    );
    reg_ops.push(
        relay(session("GET", &p(&format!("/{item}/lookup"))), name)
            .tag(tag)
            .sum(&format!("{name} title lookup, forwarded"))
            .q("term", string())
            .client("requests"),
    );
    reg_ops.push(
        built(session("POST", &p(&format!("/{item}"))), "the added title")
            .tag(tag)
            .sum(&format!(
                "Add a title to {name} and run the size-capped grab"
            ))
            .gate("section:arr")
            .gate("rate-limited")
            .client("requests")
            .body_untyped(
                "application/json",
                &format!("{name}'s add body; non-admin bodies are rebuilt server-side"),
            )
            .unspecified(201, "the added title"),
    );
    for (method, tail, sum) in [
        (
            "POST",
            "/queue/clear-stuck".to_string(),
            "Remove queue entries stuck on import",
        ),
        ("POST", "/command".to_string(), "Run an allowlisted command"),
        ("GET", "/release".to_string(), "Interactive release search"),
        ("POST", "/release".to_string(), "Grab a hand-picked release"),
        ("GET", "/rename".to_string(), "Preview a rename"),
        ("PUT", format!("/{item}/{{id}}"), "Edit a title"),
        ("DELETE", format!("/{item}/{{id}}"), "Delete a title"),
    ] {
        reg_ops.push(
            built(admin(method, &p(&tail)), "handler-built JSON")
                .tag(tag)
                .sum(&format!("{name}: {sum} (admin)")),
        );
    }
    reg_ops.push(
        built(
            admin("GET", &p(&format!("/history/{item}"))),
            "grab history rows",
        )
        .tag(tag)
        .sum(&format!("{name}: newest-first grab history (admin)")),
    );
}

fn operations(reg: &mut Reg) -> Vec<Op> {
    let title_kind = reg.r::<crate::stores::Kind>();
    let policy = reg.r::<crate::stores::Policy>();
    let key_info = reg.r::<crate::stores::ApiKeyInfo>();
    let feedback = reg.r::<crate::stores::UserFeedback>();
    let watchlist = reg.def(
        "Watchlist",
        obj(&[(
            "items",
            api_contract::arr(obj(&[
                ("kind", title_kind.clone()),
                ("id", int()),
                ("title", string()),
                ("added_at", string()),
                ("poster_path?", string()),
            ])),
        )]),
    );
    let schema_state = api_contract::one_of(vec![
        obj(&[("present", boolean())]),
        obj(&[("current", nullable(int()))]),
    ]);
    let playback_grant = reg.def(
        "PlaybackGrant",
        api_contract::one_of(vec![
            obj(&[
                ("delivery", constant(json!("progressive"))),
                ("url", string()),
                ("durationSecs", nullable(num())),
            ]),
            obj(&[
                ("delivery", constant(json!("hls"))),
                ("url", string()),
                ("heartbeatUrl", nullable(string())),
                ("stopUrl", string()),
                ("sessionId", string()),
                ("durationSecs", nullable(num())),
                (
                    "subtitle",
                    nullable(obj(&[
                        ("url", string()),
                        ("language", nullable(string())),
                        ("forced", boolean()),
                    ])),
                ),
                ("trickplayUrl", nullable(string())),
            ]),
        ]),
    );
    let playback_request = reg.def(
        "PlaybackRequest",
        obj(&[
            ("containers?", api_contract::arr(string())),
            ("video_codecs?", api_contract::arr(string())),
            ("audio_codecs?", api_contract::arr(string())),
            ("max_height?", nullable(int())),
            ("max_bitrate?", nullable(int())),
            ("hdr?", boolean()),
            ("aac_max_channels?", int()),
            ("hls_fmp4_hevc?", boolean()),
            ("native_hls?", boolean()),
            ("alt_audio?", boolean()),
            ("dolby_vision?", boolean()),
            ("start_secs?", num()),
            ("force_hls?", boolean()),
        ]),
    );
    let rating_blocked = obj(&[("error", string()), ("reason?", string())]);

    let mut ops = vec![
        // --- edge ---------------------------------------------------------------
        op("GET", "/api/health")
            .tag("server")
            .sum("Gateway liveness (checks server.db)")
            .auth(PUBLIC)
            .client("bootstrap")
            .ok(ok_true())
            .json(
                503,
                obj(&[("ok", constant(json!(false))), ("reason", string())]),
                DECLARED,
            ),
        op("GET", "/api/limits")
            .tag("server")
            .sum("Feature flags and limits a client needs before and after sign-in")
            .auth(PUBLIC)
            .client("bootstrap")
            .ok(obj(&[
                ("minFreeGb", num()),
                ("maxMovieGb", num()),
                ("maxTvGbPerEpisode", num()),
                ("useLocalRecommender", boolean()),
                ("defaultProfileName", string()),
                ("defaultSonarrRootFolderPath", nullable(string())),
                ("defaultRadarrRootFolderPath", nullable(string())),
                ("iptvEnabled", boolean()),
                ("mediaEnabled", boolean()),
                ("musicEnabled", boolean()),
                ("youtubeEnabled", boolean()),
                ("sonarrEnabled", boolean()),
                ("radarrEnabled", boolean()),
                ("sabEnabled", boolean()),
                ("accountDeletionEnabled", boolean()),
                ("dvrEnabled", boolean()),
                ("themeMusicEnabled", boolean()),
            ])),
        op("GET", "/api/version")
            .tag("server")
            .sum("Server id, release, configured sign-in providers, whether device pairing is accepted")
            .auth(PUBLIC)
            .client("bootstrap")
            .ok(obj(&[
                ("server_id", string()),
                ("release", string()),
                ("auth_modes", api_contract::arr(enum_str(&["plex", "apple", "google", "workos"]))),
                ("accepting_device_pairs", boolean()),
                ("schemas", obj(&[("exchange", schema_state.clone()), ("media", schema_state)])),
            ]))
            .json(500, err(), DECLARED),
        // --- playback start -----------------------------------------------------
        session("POST", "/api/media/playback/{kind}/{id}")
            .tag("playback")
            .sum("Start playback of a library title: a tokenised direct-play URL, or a transcode session with manifest, heartbeat and stop URLs")
            .gate("rating-cap")
            .when("USE_MEDIA_CORE=1")
            .client("playback")
            .path_param("kind", enum_str(&["movie", "episode", "track", "audiobook", "podcast", "video", "photo"]))
            .body(playback_request, DECLARED)
            .json(200, playback_grant, DECLARED)
            .json(400, err(), DECLARED)
            .json(403, rating_blocked.clone(), DECLARED)
            .json(404, err(), DECLARED)
            .json(502, err(), DECLARED)
            .json(503, err(), DECLARED),
        op("ANY", "/api/media/playback/{kind}/{id}")
            .tag("playback")
            .sum("Other methods on the playback path fall through to the media-core proxy")
            .auth(SESSION)
            .when("USE_MEDIA_CORE=1")
            .forward("media-core", "/api/media", &[]),
        op("ANY", "/api/media")
            .tag("library")
            .sum("Proxy to media-core (root)")
            .auth(SESSION)
            .when("USE_MEDIA_CORE=1")
            .forward("media-core", "/api/media", &[]),
        op("ANY", "/api/media/{*rest}")
            .tag("library")
            .sum("Proxy to media-core: every /api/media route it registers; `/stream/{kind}/{id}?t=` takes a stream token instead of the session")
            .auth(SESSION)
            .when("USE_MEDIA_CORE=1")
            .forward("media-core", "/api/media", &[])
            .token_under("/api/media/stream/"),
        op("GET", "/api/media/images/tmdb/{name}")
            .tag("artwork")
            .sum("Without media-core: redirect TMDB artwork to the TMDB CDN")
            .auth(PUBLIC)
            .when("USE_MEDIA_CORE unset")
            .q("w?", int())
            .binary(302, "", "Redirect to image.tmdb.org")
            .json(400, err(), DECLARED),
        op("ANY", "/api/transcode")
            .tag("transcode-session")
            .sum("Proxy to the transcoder (root)")
            .auth(STREAM_TOKEN_OR_SESSION)
            .when("USE_MEDIA_CORE=1")
            .forward("transcoder", "/api/transcode", &["/api/transcode/grant", "/api/transcode/warm"]),
        op("ANY", "/api/transcode/{*rest}")
            .tag("transcode-session")
            .sum("Proxy to the transcoder's session routes: `?t=` session token on /session/{id}/*, else the session; /grant and /warm are refused")
            .auth(STREAM_TOKEN_OR_SESSION)
            .when("USE_MEDIA_CORE=1")
            .forward("transcoder", "/api/transcode", &["/api/transcode/grant", "/api/transcode/warm"])
            .token_under("/api/transcode/session/"),
        // --- IPTV / DVR proxies -------------------------------------------------
        op("GET", "/api/iptv/stream/{*rest}")
            .tag("live-stream")
            .sum("Stream bytes from the iptv service, authorised by the `?t=` (or `?u=`) stream token")
            .auth(STREAM_TOKEN)
            .when("IPTV enabled")
            .forward("iptv", "/api/iptv/stream", &[]),
        op("ANY", "/api/iptv/stream/{*rest}")
            .tag("live-stream")
            .sum("Other methods under /stream (the grants): the session, the live section, the rating cap")
            .auth(SESSION)
            .when("IPTV enabled")
            .forward("iptv", "/api/iptv/stream", &[]),
        op("GET", "/api/iptv/playlist.m3u")
            .tag("playlist")
            .sum("The M3U export, authorised by a playlist token; section and rating cap re-checked at serve time")
            .auth(STREAM_TOKEN)
            .when("IPTV enabled")
            .forward("iptv", "/api/iptv/playlist.m3u", &[]),
        op("ANY", "/api/iptv/playlist.m3u")
            .tag("playlist")
            .sum("Other methods on the playlist path go to the session proxy")
            .auth(SESSION)
            .when("IPTV enabled")
            .forward("iptv", "/api/iptv/playlist.m3u", &[]),
        op("ANY", "/api/iptv")
            .tag("live")
            .sum("Proxy to the iptv service (root)")
            .auth(SESSION)
            .when("IPTV enabled")
            .forward("iptv", "/api/iptv", &[]),
        op("ANY", "/api/iptv/{*rest}")
            .tag("live")
            .sum("Proxy to the iptv service: the session, then the live section (except own sessions and playlist tokens), then the rating cap on grants")
            .auth(SESSION)
            .when("IPTV enabled")
            .forward("iptv", "/api/iptv", &[]),
    ];
    for (method, path, class, sum) in [
        ("GET", "/api/dvr/recordings", SESSION, "List recordings"),
        ("POST", "/api/dvr/recordings", ADMIN, "Schedule a recording"),
        ("GET", "/api/dvr/recordings/{id}", SESSION, "One recording"),
        (
            "DELETE",
            "/api/dvr/recordings/{id}",
            ADMIN,
            "Cancel or delete a recording",
        ),
        (
            "POST",
            "/api/dvr/recordings/{id}/grant",
            SESSION,
            "Playback URL for a completed recording",
        ),
        (
            "GET",
            "/api/dvr/recordings/{id}/play",
            STREAM_TOKEN_OR_SESSION,
            "Recording bytes",
        ),
    ] {
        ops.push(
            op(method, path)
                .tag("dvr")
                .sum(&format!("{sum} (forwarded to the iptv service)"))
                .auth(class)
                .when("DVR_ENABLED=1 and IPTV enabled")
                .forward("iptv", path, &[])
                .token_under("/api/dvr/recordings/"),
        );
    }

    ops.extend([
        // --- per-member stores --------------------------------------------------
        session("GET", "/api/policy")
            .tag("policy")
            .sum("The caller's own policy: rating cap, allowed sections, kid flag")
            .client("bootstrap")
            .ok_derived(policy.clone()),
        admin("GET", "/api/users/policies")
            .tag("admin")
            .sum("Every stored member policy")
            .json(200, obj(&[("policies", map_of(policy.clone()))]), DERIVED),
        admin("PUT", "/api/users/{sub}/policy")
            .tag("admin")
            .sum("Replace one member's policy")
            .body(
                obj(&[
                    ("maxContentRating?", nullable(string())),
                    ("kid?", boolean()),
                    (
                        "allowedSections?",
                        nullable(obj(&[("live?", boolean()), ("downloads?", boolean()), ("arr?", boolean())])),
                    ),
                ]),
                DECLARED,
            )
            .ok_derived(policy)
            .json(400, err(), DECLARED)
            .json(413, err(), DECLARED),
        session("GET", "/api/watchlist")
            .tag("watchlist")
            .sum("The caller's watchlist, movies and shows, newest first")
            .client("home")
            .json(200, watchlist.clone(), DECLARED),
        session("PUT", "/api/watchlist/{kind}/{id}")
            .tag("watchlist")
            .sum("Add or update a watchlist entry; answers the whole list")
            .client("home")
            .path_param("kind", title_kind.clone())
            .body(obj(&[("title", string()), ("poster_path?", nullable(string()))]), DECLARED)
            .json(200, watchlist.clone(), DECLARED)
            .json(400, err(), DECLARED)
            .json(413, err(), DECLARED),
        session("DELETE", "/api/watchlist/{kind}/{id}")
            .tag("watchlist")
            .sum("Remove a watchlist entry; answers the whole list")
            .client("home")
            .path_param("kind", title_kind.clone())
            .json(200, watchlist, DECLARED)
            .json(400, err(), DECLARED),
        session("GET", "/api/feedback")
            .tag("feedback")
            .sum("The caller's likes and dislikes")
            .ok_derived(feedback),
        session("POST", "/api/feedback")
            .tag("feedback")
            .sum("Like or dislike a title (a dislike joins the household veto)")
            .body(
                obj(&[
                    ("type", title_kind.clone()),
                    ("signal", enum_str(&["like", "dislike"])),
                    ("tmdbId", api_contract::one_of(vec![int(), string()])),
                    ("title?", string()),
                ]),
                DECLARED,
            )
            .ok(ok_true())
            .json(400, err(), DECLARED)
            .json(413, err(), DECLARED),
        session("DELETE", "/api/feedback/{kind}/{tmdb_id}/{signal}")
            .tag("feedback")
            .sum("Clear a like or dislike")
            .path_param("kind", title_kind.clone())
            .ok(ok_true())
            .json(400, err(), DECLARED),
        session("GET", "/api/settings/anthropic-key")
            .tag("settings")
            .sum("Whether the caller stored a BYO Anthropic key, with its last 4 characters")
            .ok_derived(key_info.clone()),
        session("PUT", "/api/settings/anthropic-key")
            .tag("settings")
            .sum("Store the caller's Anthropic key")
            .header("X-EEX-Expected-Sub", true)
            .body(obj(&[("key", string())]), DECLARED)
            .ok_derived(key_info)
            .json(400, obj(&[("error", string()), ("hint?", string())]), DECLARED)
            .json(409, err(), DECLARED)
            .json(413, err(), DECLARED),
        session("DELETE", "/api/settings/anthropic-key")
            .tag("settings")
            .sum("Clear the caller's Anthropic key")
            .header("X-EEX-Expected-Sub", true)
            .ok(obj(&[("set", constant(json!(false)))]))
            .json(409, err(), DECLARED),
        session("DELETE", "/api/account/self")
            .tag("account")
            .sum("Delete the caller's account and data")
            .client("auth")
            .empty(204, "Deleted (also when it already was)")
            .err(409, &["last_admin"]),
        // --- home shelves -------------------------------------------------------
        session("GET", "/api/suggestions/{kind}")
            .tag("home")
            .sum("The suggestion shelf: personalised, trending or cold-start titles to add")
            .gate("trusted-origin")
            .client("home")
            .path_param("kind", title_kind)
            .q("force?", string())
            .ok(obj(&[
                ("source", string()),
                ("items", api_contract::arr(any())),
                ("_diag?", any()),
            ]))
            .json(400, err(), DECLARED)
            .json(403, obj(&[("error", string()), ("reason?", string())]), DECLARED)
            .unspecified(502, "{error, kind}: the library could not be read")
            .json(503, err(), DECLARED),
        session("GET", "/api/ratings")
            .tag("metadata")
            .sum("IMDb / Rotten Tomatoes / Metacritic scores by IMDb id; `pending` lists ids still being fetched")
            .q("ids", string())
            .ok(obj(&[("ratings", map_of(any())), ("pending", api_contract::arr(string()))]))
            .json(400, err(), DECLARED),
        session("POST", "/api/recommender/event")
            .tag("home")
            .sum("Report a click on a suggested title")
            .body(
                obj(&[("kind", string()), ("tmdbId", any()), ("signal", constant(json!("clicked")))]),
                DECLARED,
            )
            .ok(ok_true())
            .json(400, err(), DECLARED)
            .json(413, err(), DECLARED),
        built(admin("GET", "/api/recommender/metrics"), "funnel metrics")
            .tag("admin")
            .sum("Recommender funnel metrics")
            .q("windowDays?", int()),
        // --- telemetry ----------------------------------------------------------
        op("GET", "/api/telemetry/config")
            .tag("telemetry")
            .sum("The telemetry DSN, environment and release for client SDKs")
            .auth(PUBLIC)
            .client("bootstrap")
            .ok(obj(&[("dsn", string()), ("environment", string()), ("release", string())]))
            .json(503, obj(&[("error", string()), ("detail", string())]), DECLARED)
            .json(500, obj(&[("error", string()), ("detail", string())]), DECLARED),
        op("POST", "/api/telemetry/tunnel")
            .tag("telemetry")
            .sum("Relay a Sentry envelope to the configured project")
            .auth(PUBLIC)
            .gate("rate-limited")
            .body_untyped("application/x-sentry-envelope", "a Sentry envelope")
            .unspecified(200, "the upstream's answer")
            .unspecified(400, "{error, ...}")
            .unspecified(413, "{error, ...}")
            .unspecified(429, "{error, ...}")
            .unspecified(502, "{error, ...}")
            .unspecified(503, "{error, ...}"),
        // --- Plex, users, usage, grabs, notifications -------------------------
        built(session("GET", "/api/plex/library-links"), "Plex ratingKeys by tmdb/tvdb/imdb id")
            .tag("plex")
            .sum("Resolve library titles to Plex ratingKeys"),
        session("GET", "/api/plex/server-id")
            .tag("plex")
            .sum("The configured Plex server id")
            .unspecified(200, "{serverId}")
            .json(503, err(), DECLARED),
        built(admin("GET", "/api/plex/remote-access"), "reachability summary")
            .tag("plex")
            .sum("Plex external-reachability diagnostics"),
        built(admin("GET", "/api/users"), "the dashboard-access roster")
            .tag("admin")
            .sum("Plex users merged into one roster"),
        built(session("GET", "/api/usage/me"), "30-day usage summary")
            .tag("usage")
            .sum("The caller's Claude usage"),
        built(admin("GET", "/api/usage/admin"), "30-day usage summary by member")
            .tag("usage")
            .sum("Every member's Claude usage"),
        built(admin("GET", "/api/usage/log"), "recent usage events")
            .tag("usage")
            .sum("Recent raw usage events"),
        built(admin("GET", "/api/grabs/recent"), "grab events")
            .tag("grabs")
            .sum("The grab activity feed")
            .q("limit?", int()),
        built(session("GET", "/api/grabs/by-item"), "the caller's grab events for one title")
            .tag("grabs")
            .sum("Grab history of one title")
            .q("app", string())
            .q("itemId", int())
            .q("limit?", int()),
        built(admin("GET", "/api/notifications/discord"), "connector state")
            .tag("notifications")
            .sum("Whether the Discord webhook connector exists"),
        built(admin("POST", "/api/notifications/discord"), "connector state")
            .tag("notifications")
            .sum("Create or update the Discord webhook connector")
            .body(obj(&[("webhookUrl", string())]), DECLARED),
        built(admin("DELETE", "/api/notifications/discord"), "connector state")
            .tag("notifications")
            .sum("Remove the Discord webhook connector"),
        built(admin("POST", "/api/notifications/discord/test"), "test outcome")
            .tag("notifications")
            .sum("Send a test notification"),
        // --- SABnzbd ------------------------------------------------------------
        relay(session("GET", "/api/sab/api"), "SABnzbd")
            .tag("downloads")
            .sum("SABnzbd queue or history (`mode=queue|history`)")
            .gate("section:downloads")
            .q("mode", enum_str(&["queue", "history"])),
    ]);
    for (method, tail, sum) in [
        ("POST", "/{nzo}/pause", "Pause a queue item"),
        ("POST", "/{nzo}/resume", "Resume a queue item"),
        ("DELETE", "/{nzo}", "Delete a queue item"),
    ] {
        ops.push(
            built(
                admin(method, &format!("/api/sab/api/queue{tail}")),
                "SABnzbd's answer",
            )
            .tag("downloads")
            .sum(&format!("{sum} (admin)"))
            .gate("section:downloads")
            .gate("rate-limited"),
        );
    }
    arr_ops("radarr", &mut ops);
    arr_ops("sonarr", &mut ops);
    ops.extend([
        built(
            admin("POST", "/api/radarr/api/v3/movie/{id}/upgrade"),
            "upgrade outcome",
        )
        .tag("radarr")
        .sum("Radarr: run a capped upgrade search (admin)"),
        relay(session("GET", "/api/sonarr/api/v3/episode"), "Sonarr")
            .tag("sonarr")
            .sum("A series' episodes, forwarded")
            .q("seriesId", int()),
        built(
            admin("PUT", "/api/sonarr/api/v3/episode/monitor"),
            "monitor outcome",
        )
        .tag("sonarr")
        .sum("Sonarr: toggle monitoring on episodes (admin)"),
        built(
            admin("POST", "/api/sonarr/api/v3/series/{id}/seasons/{n}/monitor"),
            "monitor outcome",
        )
        .tag("sonarr")
        .sum("Sonarr: monitor one season and start its capped grab (admin)"),
    ]);
    // --- TMDB-backed metadata ------------------------------------------------
    for (path, sum) in [
        (
            "/api/tmdb/stills",
            "Episode stills, ratings and directors for a season",
        ),
        ("/api/tmdb/credits", "Cast and crew of a title"),
        (
            "/api/tmdb/person/{person_id}",
            "A person's bio and filmography",
        ),
        (
            "/api/tmdb/person/{person_id}/credits",
            "A person's filmography",
        ),
        ("/api/tmdb/trending/{kind}", "This week's trending titles"),
        ("/api/tmdb/videos", "Trailers and extras of a title"),
        ("/api/tmdb/related", "Titles like this one"),
        ("/api/tmdb/reviews", "Reviews of a title"),
        ("/api/tmdb/art", "Backdrop and logo artwork of a title"),
        (
            "/api/tmdb/trailer",
            "Resolve a YouTube trailer to a playable URL",
        ),
    ] {
        ops.push(
            built(session("GET", path), "a gateway projection of TMDB data")
                .tag("metadata")
                .sum(sum),
        );
    }
    ops.push(
        op("GET", "/api/tmdb/trailer/{key}/stream.mp4")
            .tag("metadata")
            .sum("A locally muxed trailer, range-seekable")
            .auth(STREAM_TOKEN_OR_SESSION)
            .q("t?", string())
            .binary(200, "video/mp4", "The trailer")
            .binary(206, "video/mp4", "A byte range")
            .unspecified(401, "{error, ...}")
            .json(400, err(), DECLARED)
            .json(404, err(), DECLARED)
            .json(500, err(), DECLARED),
    );
    // --- watch together --------------------------------------------------------
    for (method, path, sum) in [
        (
            "GET",
            "/api/syncplay/groups",
            "Active watch-together groups",
        ),
        (
            "POST",
            "/api/syncplay/groups",
            "Create a group pinned to one title",
        ),
        (
            "GET",
            "/api/syncplay/groups/{id}",
            "Poll a group's shared transport state (members only)",
        ),
        ("POST", "/api/syncplay/groups/{id}/join", "Join a group"),
        ("POST", "/api/syncplay/groups/{id}/leave", "Leave a group"),
        (
            "POST",
            "/api/syncplay/groups/{id}/command",
            "Play, pause or seek the group (members only)",
        ),
    ] {
        ops.push(
            built(session(method, path), "group snapshot(s)")
                .tag("syncplay")
                .sum(sum)
                .json(413, err(), DECLARED),
        );
    }
    ops
}

pub(crate) async fn part() -> Part {
    let mut reg = Reg::default();
    let ops = operations(&mut reg);
    Part::new("gateway", routes().await, ops, reg.finish())
}

#[tokio::test]
async fn contract_part_is_current() {
    api_contract::check_part(&part().await, &auth_keys().await);
}

// --- auth probes ---------------------------------------------------------------

/// What one actor got from one operation.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
struct Seen {
    status: u16,
    #[serde(skip_serializing_if = "String::is_empty", default)]
    error: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
struct Probe {
    method: String,
    path: String,
    anonymous: Seen,
    member: Seen,
    admin: Seen,
    /// A member whose policy allows no section.
    restricted: Seen,
    /// A member with a rating cap.
    capped: Seen,
    /// The auth class the five answers imply.
    derived_auth: String,
    derived_gates: Vec<String>,
}

fn sample(path: &str) -> String {
    path.split('/')
        .map(|seg| match seg {
            "{kind}" => "movie".to_string(),
            "{signal}" => "like".to_string(),
            "{file}" => "7.ts".to_string(),
            "{ext}" => "mp4".to_string(),
            "{*rest}" => "probe".to_string(),
            "{name}" => "abc.jpg".to_string(),
            // Never a hex code-hash prefix: the invite the POST probe issues
            // in this throwaway db must not be the one the DELETE revokes.
            "{prefix}" => "zzzzzzzz".to_string(),
            s if s.starts_with('{') => "7".to_string(),
            s => s.to_string(),
        })
        .collect::<Vec<_>>()
        .join("/")
}

fn derive(p: &Probe) -> (String, Vec<String>) {
    let denied = |s: &Seen| s.status == 401;
    let token = p.anonymous.status == 401
        && matches!(
            p.anonymous.error.as_str(),
            "invalid_token"
                | "missing_token"
                | "invalid_signature"
                | "malformed_token"
                | "bad_token"
        );
    let auth = if !denied(&p.anonymous) {
        PUBLIC
    } else if token {
        STREAM_TOKEN
    } else if p.member.status == 403 && p.admin.status != 403 {
        ADMIN
    } else {
        SESSION
    };
    let mut gates = Vec::new();
    if auth == SESSION {
        if p.restricted.status == 403 && p.member.status != 403 {
            gates.push("section".to_string());
        }
        if p.capped.status == 403 && p.member.status != 403 {
            gates.push("rating-cap".to_string());
        }
    }
    (auth.to_string(), gates)
}

/// Every client-reachable operation (gateway-native, the merged auth routes
/// and the sidecar routes behind the proxies) is sent once per actor through
/// the real router with a stand-in upstream. The answers, and the auth class
/// they imply, are committed as contract/parts/gateway-probes.json; a
/// declared class that the gates do not back fails here.
#[tokio::test]
async fn auth_classes_are_what_the_gates_enforce() {
    let fake = Fake::start(SECRET).await;
    fake.set_routes(vec![]);
    let dir = tempfile::tempdir().unwrap();
    let urls = [
        ("MEDIA_CORE_URL", format!("{}/mc", fake.url)),
        ("MEDIA_TRANSCODER_URL", format!("{}/tc", fake.url)),
        ("IPTV_SERVICE_URL", format!("{}/iptv", fake.url)),
        ("RADARR_URL", format!("{}/radarr", fake.url)),
        ("RADARR_API_KEY", "k".to_string()),
        ("SONARR_URL", format!("{}/sonarr", fake.url)),
        ("SONARR_API_KEY", "k".to_string()),
        ("SAB_URL", format!("{}/sab", fake.url)),
        ("SAB_API_KEY", "k".to_string()),
        (
            "MEDIA_DB_PATH",
            dir.path().join("media.db").to_str().unwrap().to_string(),
        ),
    ];
    let mut env: Vec<(&str, &str)> = urls.iter().map(|(k, v)| (*k, v.as_str())).collect();
    env.extend_from_slice(FULL);
    let st = testutil::user_state(&dir, &env).await;
    let member = testutil::member(&st, ALICE, "alice", "user").await;
    let admin = testutil::member(&st, ADMIN_SUB, "admin", "admin").await;
    let restricted = testutil::member(&st, BOB, "bob", "user").await;
    let capped = testutil::member(&st, CAROL, "carol", "user").await;
    let app = crate::app::api_routes(&st);
    for (sub, policy) in [
        (
            BOB,
            json!({ "allowedSections": { "live": false, "downloads": false, "arr": false } }),
        ),
        (CAROL, json!({ "maxContentRating": "G" })),
    ] {
        let res = testutil::send(
            &app,
            testutil::json_req(
                "PUT",
                &format!(
                    "/api/users/{}/policy",
                    crate::proxy::encode_uri_component(sub)
                ),
                Some(&admin),
                Some(&policy),
            ),
        )
        .await;
        assert_eq!(res.status, 200, "{}", res.body);
    }

    // The operations to probe: this part's own, auth's, and each sidecar's
    // routes under a proxy prefix.
    let own = part().await;
    let mut targets: BTreeMap<(String, String), String> = BTreeMap::new();
    for o in &own.operations {
        if o.method != "ANY" && o.forward.as_ref().is_none_or(|f| f.prefix == o.path) {
            targets.insert((o.path.clone(), o.method.clone()), o.auth.clone());
        }
    }
    let auth_part = Part::load("auth").expect("contract/parts/auth.json");
    for o in &auth_part.operations {
        targets.insert((o.path.clone(), o.method.clone()), o.auth.clone());
    }
    for service in ["media-core", "iptv", "transcoder"] {
        let sidecar = Part::load(service).unwrap_or_else(|e| panic!("{e}"));
        for o in &sidecar.operations {
            let reachable = own.operations.iter().any(|g| {
                g.forward.as_ref().is_some_and(|f| {
                    f.service == service
                        && (o.path == f.prefix || o.path.starts_with(&format!("{}/", f.prefix)))
                        && !f.blocked.contains(&o.path)
                })
            });
            if reachable && o.method != "ANY" {
                targets
                    .entry((o.path.clone(), o.method.clone()))
                    .or_default();
            }
        }
    }

    let mut probes = Vec::new();
    for (path, method) in targets.keys() {
        // Logging out or deleting the account would end the probe actors.
        let concrete = sample(path);
        let mut seen = Vec::new();
        for cookie in [
            None,
            Some(&member),
            Some(&admin),
            Some(&restricted),
            Some(&capped),
        ] {
            let destructive = matches!(
                (method.as_str(), path.as_str()),
                ("DELETE", "/api/account/self")
                    | ("DELETE", "/api/devices/self")
                    | ("DELETE", "/api/admin/members/{sub}")
                    | ("PUT", "/api/users/{sub}/policy")
            );
            // Destructive routes are probed with an empty body on an id that
            // names nobody, and the account erase only anonymously.
            if destructive && path == "/api/account/self" && cookie.is_some() {
                seen.push(Seen {
                    status: 0,
                    error: "not_probed".into(),
                });
                continue;
            }
            let body = (method != "GET" && method != "DELETE").then(|| json!({}));
            let res = testutil::send(
                &app,
                testutil::json_req(method, &concrete, cookie.map(String::as_str), body.as_ref()),
            )
            .await;
            let error = serde_json::from_str::<Value>(&res.body)
                .ok()
                .and_then(|v| v.get("error").and_then(Value::as_str).map(str::to_string))
                .unwrap_or_default();
            seen.push(Seen {
                status: res.status.as_u16(),
                error,
            });
        }
        let mut probe = Probe {
            method: method.clone(),
            path: path.clone(),
            anonymous: seen[0].clone(),
            member: seen[1].clone(),
            admin: seen[2].clone(),
            restricted: seen[3].clone(),
            capped: seen[4].clone(),
            derived_auth: String::new(),
            derived_gates: Vec::new(),
        };
        (probe.derived_auth, probe.derived_gates) = derive(&probe);
        probes.push(probe);
    }

    // Declared classes must agree with what the gates did. A token-or-session
    // route answers an anonymous caller like a session route.
    let mut mismatches = Vec::new();
    for p in &probes {
        let declared = &targets[&(p.path.clone(), p.method.clone())];
        if declared.is_empty() {
            continue;
        }
        let equivalent = match declared.as_str() {
            STREAM_TOKEN_OR_SESSION => p.derived_auth == SESSION || p.derived_auth == STREAM_TOKEN,
            other => other == p.derived_auth,
        };
        if !equivalent && !KNOWN_PROBE_EXCEPTIONS.contains(&(p.method.as_str(), p.path.as_str())) {
            mismatches.push(format!(
                "{} {}: declared {declared}, gates say {} (anonymous {} {}, member {} {}, admin {})",
                p.method,
                p.path,
                p.derived_auth,
                p.anonymous.status,
                p.anonymous.error,
                p.member.status,
                p.member.error,
                p.admin.status
            ));
        }
    }
    assert!(
        mismatches.is_empty(),
        "{} auth class mismatch(es):\n  {}",
        mismatches.len(),
        mismatches.join("\n  ")
    );
    if let Err(e) = api_contract::check_or_update(
        "contract/parts/gateway-probes.json",
        &api_contract::pretty(&probes),
    ) {
        panic!("{e}");
    }
}

/// Operations whose declared class the five-actor probe cannot see, each for
/// the reason given.
const KNOWN_PROBE_EXCEPTIONS: &[(&str, &str)] = &[
    // The public CDN redirect is registered only without media-core; the
    // probe runs with media-core on, where the same path is the session proxy.
    ("GET", "/api/media/images/tmdb/{name}"),
];

/// Replay tests/vectors/api-gateway.json against the real edge routes, with
/// media-core stood in for the playback grant.
#[tokio::test]
async fn real_responses_conform_to_the_contract() {
    let part = part().await;
    let fake = Fake::start(SECRET).await;
    fake.set_routes(vec![
        Route::json(
            "POST",
            "/mc/api/media/play/movie/7/grant",
            200,
            json!({
                "directPlay": true,
                "transcoderRequired": false,
                "reason": "direct play",
                "file": { "container": "mp4", "duration_secs": 3600, "video_codec": "h264" },
                "streamUrl": "/api/media/stream/movie/7",
            }),
        ),
        Route::json(
            "POST",
            "/mc/api/media/play/movie/404/grant",
            404,
            json!({ "error": "not found" }),
        ),
    ]);
    let dir = tempfile::tempdir().unwrap();
    let urls = [
        ("MEDIA_CORE_URL", format!("{}/mc", fake.url)),
        ("MEDIA_TRANSCODER_URL", format!("{}/tc", fake.url)),
        ("IPTV_SERVICE_URL", format!("{}/iptv", fake.url)),
        (
            "MEDIA_DB_PATH",
            dir.path().join("media.db").to_str().unwrap().to_string(),
        ),
    ];
    let mut env: Vec<(&str, &str)> = urls.iter().map(|(k, v)| (*k, v.as_str())).collect();
    env.extend_from_slice(FULL);
    let st = testutil::user_state(&dir, &env).await;
    let member = testutil::member(&st, ALICE, "alice", "user").await;
    let admin = testutil::member(&st, ADMIN_SUB, "admin", "admin").await;
    let app = crate::app::api_routes(&st);

    let file = api_contract::flows::load("tests/vectors/api-gateway.json");
    let mut rec = api_contract::part::Recorder::new(&part);
    let failures = api_contract::flows::replay(&app, &file, &mut rec, |actor| match actor {
        "anonymous" => vec![],
        "member" => vec![
            ("cookie".into(), member.clone()),
            ("x-eex-expected-sub".into(), ALICE.into()),
        ],
        "admin" => vec![("cookie".into(), admin.clone())],
        other => panic!("unknown actor {other}"),
    })
    .await;
    api_contract::check_conformance(&rec.finish(), &failures);
}
