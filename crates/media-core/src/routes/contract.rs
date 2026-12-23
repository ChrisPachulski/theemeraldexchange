//! media-core's slice of the API contract (contract/parts/media-core.json):
//! the walked route table, one operation per route and in-process
//! conformance against tests/vectors/api-media-core.json. Test-only.
//!
//! Clients reach these through the gateway's `/api/media/*` proxy, which
//! authenticates the session and forwards an internal-principal bearer; the
//! auth class recorded here is what media-core itself demands of the
//! gateway. Row schemas are schemars-derived from the `models` structs the
//! handlers serialize; the `json!` envelopes around them are declared here.

use api_contract::part::auth::{INTERNAL, INTERNAL_OPEN};
use api_contract::schema::source::{DECLARED, DERIVED};
use api_contract::{
    Op, Part, Reg, RouteEntry, arr, boolean, constant, enum_str, int, nullable, obj, op, string,
};
use serde_json::{Value, json};

use super::testsupport::{seed_media_file, seed_movie_for_file, test_state};
use crate::models::{Chapter, EpisodeRow, MovieRow, ShowRow};

/// One audio track of an episode as the show detail projects it.
#[derive(schemars::JsonSchema)]
#[allow(dead_code)]
pub(crate) struct EpisodeAudio {
    language: Option<String>,
    codec: Option<String>,
    channels: Option<i64>,
}

/// One subtitle track of an episode as the show detail projects it.
#[derive(schemars::JsonSchema)]
#[allow(dead_code)]
pub(crate) struct EpisodeSubtitle {
    language: Option<String>,
    codec: Option<String>,
    forced: bool,
}

pub(crate) async fn routes() -> Vec<RouteEntry> {
    api_contract::walk(&super::router(test_state().await))
}

/// Every /api/media route sits behind `principal_layer`; `AppError` answers
/// `{"error": "<message>"}`.
fn mc(method: &str, path: &str) -> Op {
    op(method, &format!("/api/media{path}"))
        .auth(INTERNAL)
        .json(401, api_contract::part::generic_error(), DECLARED)
        .json(500, api_contract::part::generic_error(), DECLARED)
}

fn with_id(o: Op, name: &str) -> Op {
    o.path_param(name, int())
        .json(404, api_contract::part::generic_error(), DECLARED)
        .binary(
            400,
            "text/plain",
            "axum path rejection: the id is not an integer",
        )
}

fn list_query(o: Op) -> Op {
    o.q("q?", string()).q("limit?", int()).q("offset?", int())
}

fn page(rows: Value) -> Value {
    obj(&[("items", arr(rows)), ("total", int())])
}

fn json_body(o: Op, schema: Value) -> Op {
    o.body(schema, DERIVED)
        .binary(
            415,
            "text/plain",
            "axum Json rejection: missing application/json",
        )
        .binary(
            422,
            "text/plain",
            "axum Json rejection: the body does not deserialize",
        )
        .json(400, api_contract::part::generic_error(), DECLARED)
}

/// Routes outside the TV/phone priority set: registered and documented, the
/// JSON body not typed yet.
fn untyped_list(method: &str, path: &str, tag: &str, summary: &str) -> Op {
    let mut o = mc(method, path).tag(tag).sum(summary);
    if summary.ends_with("(admin)") {
        o = o.gate("admin");
    }
    let status = 200;
    o = o.unspecified(status, "handler-built JSON, not typed in the contract yet");
    for name in ["id", "kind"] {
        if path.contains(&format!("{{{name}}}")) {
            o = o.json(404, api_contract::part::generic_error(), DECLARED);
            if name == "id" && !path.contains("/match/") && !path.contains("/refresh/") {
                o = o.path_param("id", int());
            }
        }
    }
    o.json(400, api_contract::part::generic_error(), DECLARED)
        .json(403, api_contract::part::generic_error(), DECLARED)
        .json(503, api_contract::part::generic_error(), DECLARED)
}

fn operations(reg: &mut Reg) -> Vec<Op> {
    let movie = reg.r::<MovieRow>();
    let show = reg.r::<ShowRow>();
    let episode = reg.r::<EpisodeRow>();
    let episode_detail = reg.r::<super::library::EpisodeDetail>();
    let chapter = reg.r::<Chapter>();
    let audio = reg.r::<crate::models::AudioTrack>();
    let subtitle = reg.r::<crate::models::SubtitleTrack>();
    let caps = reg.r::<crate::capability::ClientCaps>();
    let kind = enum_str(&["movie", "episode"]);

    // GET /watch and /watch/next-up rows: WatchStateRow's columns plus the
    // display metadata the handler adds with json! (movie or episode).
    let watch_row = reg.def(
        "WatchEntry",
        obj(&[
            ("sub", string()),
            ("media_kind", string()),
            ("media_id", int()),
            ("position_secs", int()),
            ("duration_secs", nullable(int())),
            ("watched_at", string()),
            ("completed", int()),
            ("title?", nullable(string())),
            ("poster_path?", nullable(string())),
            ("poster_blurhash?", nullable(string())),
            ("movie_tmdb_id?", nullable(int())),
            ("show_title?", nullable(string())),
            ("show_id?", nullable(int())),
            ("show_tmdb_id?", nullable(int())),
            ("season?", nullable(int())),
            ("episode?", nullable(int())),
        ]),
    );
    let marker = reg.def(
        "Marker",
        obj(&[
            ("marker_type", string()),
            ("start_secs", int()),
            ("end_secs", int()),
            ("source", string()),
            ("updated_at", string()),
        ]),
    );
    let subtitle_entry = reg.def(
        "SubtitleSidecar",
        obj(&[
            ("language", string()),
            ("source", string()),
            ("url", string()),
        ]),
    );
    let play_decision = reg.def(
        "PlayDecision",
        obj(&[
            ("directPlay", boolean()),
            ("transcoderRequired", boolean()),
            ("reason", string()),
            (
                "file",
                obj(&[
                    ("container", nullable(string())),
                    ("duration_secs", nullable(int())),
                    ("video_codec", nullable(string())),
                    ("video_codec_tag", nullable(string())),
                    ("video_height", nullable(int())),
                    ("hdr_format", nullable(string())),
                    ("audio_tracks", arr(audio)),
                    ("subtitle_tracks", arr(subtitle)),
                ]),
            ),
            ("streamUrl", string()),
        ]),
    );
    // `?sub=` names the acting member only with the principal mode off (the
    // tests' posture); behind the gateway the principal decides, so it is not
    // a client parameter.
    let sub_q = |o: Op| o;

    let mut ops = vec![
        // --- library browse -------------------------------------------------
        list_query(mc("GET", "/movies"))
            .tag("library")
            .sum("Movies, title order; `q` is a full-text prefix search")
            .client("library")
            .client("search")
            .ok_rows(page(movie.clone())),
        with_id(mc("GET", "/movies/{id}"), "id")
            .tag("library")
            .sum("One movie")
            .client("library")
            .ok_derived(movie),
        list_query(mc("GET", "/shows"))
            .tag("library")
            .sum("Shows, title order; `q` is a full-text prefix search")
            .client("library")
            .client("search")
            .ok_rows(page(show.clone())),
        with_id(mc("GET", "/shows/{id}"), "id")
            .tag("library")
            .sum("One show")
            .client("library")
            .ok_derived(show),
        with_id(mc("GET", "/shows/{id}/episodes"), "id")
            .tag("library")
            .sum("A show's episodes with per-file facts (duration, resolution, audio and subtitle tracks)")
            .client("library")
            .client("tracks")
            .ok_rows(obj(&[("items", arr(episode_detail))])),
        list_query(mc("GET", "/episodes"))
            .tag("library")
            .sum("Episodes across every show; `q` searches title and overview")
            .client("search")
            .ok_rows(page(episode.clone())),
        with_id(mc("GET", "/episodes/{id}"), "id")
            .tag("library")
            .sum("One episode")
            .client("library")
            .ok_derived(episode),
        // --- playback ---------------------------------------------------------
        with_id(mc("POST", "/play/{kind}/{id}/grant"), "id")
            .tag("playback")
            .sum("media-core's playback decision for a client capability set (the gateway's POST /api/media/playback wraps it and mints the tokens)")
            .body(caps, DERIVED)
            .json(200, play_decision, DECLARED)
            .unspecified(
                201,
                "When a transcode is required and a transcoder is configured: the transcoder's grant, relayed",
            )
            .json(400, api_contract::part::generic_error(), DECLARED)
            .json(415, api_contract::part::generic_error(), DECLARED)
            .json(502, api_contract::part::generic_error(), DECLARED)
            .json(503, api_contract::part::generic_error(), DECLARED),
        with_id(mc("GET", "/stream/{kind}/{id}"), "id")
            .tag("playback")
            .sum("Direct-play bytes of a title, range-seekable")
            .client("playback")
            .q("containers?", string())
            .q("video_codecs?", string())
            .q("max_height?", int())
            .q("max_bitrate?", int())
            .q("hdr?", boolean())
            .q("audio_codecs?", string())
            .q("aac_max_channels?", int())
            .binary(200, "video/*", "The whole file")
            .binary(206, "video/*", "A byte range")
            .binary(416, "", "Unsatisfiable range")
            .json(400, api_contract::part::generic_error(), DECLARED)
            .json(415, api_contract::part::generic_error(), DECLARED)
            .json(503, api_contract::part::generic_error(), DECLARED),
        // --- watch state (progress / resume) --------------------------------
        sub_q(mc("GET", "/watch"))
            .tag("watch")
            .sum("The member's watch-progress rows, newest first, with display metadata (continue watching)")
            .client("progress")
            .client("home")
            .json(200, obj(&[("items", arr(watch_row.clone()))]), DECLARED)
            .json(400, api_contract::part::generic_error(), DECLARED),
        json_body(
            sub_q(mc("POST", "/watch")),
            reg.r::<super::watch::WatchUpsert>(),
        )
        .tag("watch")
        .sum("Upsert the member's position in one title")
        .client("progress")
        .ok(obj(&[("ok", constant(json!(true))), ("watched_at", string())])),
        sub_q(mc("DELETE", "/watch"))
            .tag("watch")
            .sum("Erase the member's whole watch history")
            .ok(obj(&[("ok", constant(json!(true))), ("deleted", int())]))
            .json(400, api_contract::part::generic_error(), DECLARED),
        sub_q(mc("GET", "/watch/next-up"))
            .tag("watch")
            .sum("The next unwatched episode of each show the member is between episodes of")
            .client("home")
            .json(200, obj(&[("items", arr(watch_row))]), DECLARED)
            .json(400, api_contract::part::generic_error(), DECLARED),
        json_body(
            sub_q(mc("POST", "/watch/bulk")),
            reg.r::<super::watch::WatchBulk>(),
        )
        .tag("watch")
        .sum("Mark a show or one season watched/unwatched")
        .ok(obj(&[("ok", constant(json!(true))), ("updated", int())]))
        .json(404, api_contract::part::generic_error(), DECLARED),
        with_id(sub_q(mc("DELETE", "/watch/{kind}/{id}")), "id")
            .tag("watch")
            .sum("Forget the member's progress in one title")
            .path_param("kind", kind.clone())
            .ok(obj(&[("ok", constant(json!(true)))])),
        // --- subtitles, chapters, markers -----------------------------------
        mc("GET", "/subtitles/status")
            .tag("subtitles")
            .sum("The running transcription job, if any")
            .ok(obj(&[("job", api_contract::any())])),
        with_id(mc("GET", "/subtitles/{kind}/{id}"), "id")
            .tag("subtitles")
            .sum("Sidecar subtitles available for a title (embedded tracks are listed on the episode/playback file facts)")
            .client("tracks")
            .path_param("kind", kind.clone())
            .ok(obj(&[("items", arr(subtitle_entry)), ("can_download", boolean())]))
            .json(400, api_contract::part::generic_error(), DECLARED),
        with_id(mc("GET", "/subtitles/{kind}/{id}/file"), "id")
            .tag("subtitles")
            .sum("One sidecar subtitle as WebVTT")
            .client("tracks")
            .path_param("kind", kind.clone())
            .q("language", string())
            .q("source", string())
            .binary(200, "text/vtt", "The subtitle file")
            .json(400, api_contract::part::generic_error(), DECLARED),
        with_id(mc("POST", "/subtitles/{kind}/{id}/download"), "id")
            .tag("subtitles")
            .sum("Fetch a subtitle from OpenSubtitles (admin)")
            .gate("admin")
            .path_param("kind", kind.clone())
            .body(reg.r::<super::subtitles::SubtitleLangBody>(), DERIVED)
            .ok(obj(&[
                ("ok", constant(json!(true))),
                ("language", string()),
                ("source", string()),
                ("url", string()),
            ]))
            .json(400, api_contract::part::generic_error(), DECLARED)
            .json(403, api_contract::part::generic_error(), DECLARED)
            .json(502, api_contract::part::generic_error(), DECLARED)
            .json(503, api_contract::part::generic_error(), DECLARED),
        with_id(mc("POST", "/subtitles/{kind}/{id}/transcribe"), "id")
            .tag("subtitles")
            .sum("Start a Whisper transcription (admin)")
            .gate("admin")
            .path_param("kind", kind.clone())
            .body(reg.r::<super::subtitles::SubtitleLangBody>(), DERIVED)
            .json(
                202,
                obj(&[("ok", constant(json!(true))), ("state", string()), ("url", string())]),
                DECLARED,
            )
            .json(400, api_contract::part::generic_error(), DECLARED)
            .json(403, api_contract::part::generic_error(), DECLARED)
            .json(409, api_contract::part::generic_error(), DECLARED)
            .json(503, api_contract::part::generic_error(), DECLARED),
        mc("GET", "/markers")
            .tag("playback")
            .sum("Skip-intro / skip-credits windows of a title")
            .client("playback")
            .q("media_kind", string())
            .q("media_id", int())
            .q("marker_type?", string())
            .json(200, obj(&[("items", arr(marker))]), DECLARED)
            .json(400, api_contract::part::generic_error(), DECLARED),
        json_body(mc("PUT", "/markers"), reg.r::<super::markers::MarkerUpsert>())
            .tag("playback")
            .sum("Set a marker (admin)")
            .gate("admin")
            .ok(obj(&[("ok", constant(json!(true))), ("updated_at", string())]))
            .json(403, api_contract::part::generic_error(), DECLARED),
        mc("DELETE", "/markers")
            .tag("playback")
            .sum("Delete a title's markers (admin)")
            .gate("admin")
            .q("media_kind", string())
            .q("media_id", int())
            .q("marker_type", string())
            .ok(obj(&[("ok", constant(json!(true))), ("deleted", int())]))
            .json(400, api_contract::part::generic_error(), DECLARED)
            .json(403, api_contract::part::generic_error(), DECLARED),
        with_id(mc("GET", "/chapters/{kind}/{id}"), "id")
            .tag("playback")
            .sum("The file's embedded chapters")
            .client("playback")
            .path_param("kind", enum_str(&["movie", "episode", "video"]))
            .ok_rows(obj(&[("items", arr(chapter))])),
        // --- artwork ----------------------------------------------------------
        mc("GET", "/images/{kind}/{id}")
            .tag("artwork")
            .sum("Artwork: a TMDB poster/backdrop by file name, or album/audiobook/photo art by id")
            .client("library")
            .q("w?", int())
            .binary(200, "image/*", "The image, resized to `w` when given")
            .json(400, api_contract::part::generic_error(), DECLARED)
            .json(404, api_contract::part::generic_error(), DECLARED)
            .json(502, api_contract::part::generic_error(), DECLARED),
        with_id(mc("GET", "/theme/show/{id}"), "id")
            .tag("artwork")
            .sum("A show's theme music")
            .binary(200, "audio/mpeg", "The theme")
            .json(503, api_contract::part::generic_error(), DECLARED),
    ];

    // --- the long tail: documented, bodies not typed yet -----------------------
    let tail: &[(&str, &str, &str, &str)] = &[
        ("GET", "/music/artists", "music", "Music artists"),
        (
            "GET",
            "/music/albums",
            "music",
            "Albums (optionally one artist's)",
        ),
        (
            "GET",
            "/music/tracks",
            "music",
            "Tracks (optionally one album's)",
        ),
        ("GET", "/playlists", "playlists", "The member's playlists"),
        ("POST", "/playlists", "playlists", "Create a playlist"),
        (
            "GET",
            "/playlists/{id}",
            "playlists",
            "One playlist with its items",
        ),
        ("PUT", "/playlists/{id}", "playlists", "Rename a playlist"),
        (
            "DELETE",
            "/playlists/{id}",
            "playlists",
            "Delete a playlist",
        ),
        (
            "POST",
            "/playlists/{id}/items",
            "playlists",
            "Append an item",
        ),
        (
            "PUT",
            "/playlists/{id}/items",
            "playlists",
            "Reorder the items",
        ),
        (
            "DELETE",
            "/playlists/{id}/items",
            "playlists",
            "Remove an item",
        ),
        (
            "GET",
            "/collections",
            "collections",
            "The household's collections",
        ),
        ("POST", "/collections", "collections", "Create a collection"),
        (
            "GET",
            "/collections/{id}",
            "collections",
            "One collection with its items",
        ),
        (
            "PUT",
            "/collections/{id}",
            "collections",
            "Rename a collection (maker or admin)",
        ),
        (
            "DELETE",
            "/collections/{id}",
            "collections",
            "Delete a collection (maker or admin)",
        ),
        (
            "POST",
            "/collections/{id}/items",
            "collections",
            "Add a title",
        ),
        (
            "DELETE",
            "/collections/{id}/items",
            "collections",
            "Remove a title",
        ),
        ("GET", "/photos", "photos", "Photos, paged"),
        ("GET", "/audiobooks", "audiobooks", "Audiobooks, paged"),
        (
            "GET",
            "/audiobooks/{id}",
            "audiobooks",
            "One audiobook with its chapters",
        ),
        (
            "GET",
            "/youtube/channels",
            "youtube",
            "YouTube channel names, most recent upload first",
        ),
        (
            "GET",
            "/youtube/videos",
            "youtube",
            "YouTube videos, newest first",
        ),
        ("GET", "/podcasts", "podcasts", "Subscribed podcasts"),
        ("POST", "/podcasts", "podcasts", "Subscribe to a feed"),
        ("DELETE", "/podcasts/{id}", "podcasts", "Unsubscribe"),
        (
            "POST",
            "/podcasts/{id}/refresh",
            "podcasts",
            "Refetch a feed",
        ),
        (
            "GET",
            "/podcasts/{id}/episodes",
            "podcasts",
            "A podcast's episodes",
        ),
        ("POST", "/scan", "admin", "Start a library scan (admin)"),
        ("GET", "/scan/status", "admin", "Whether a scan is running"),
        (
            "POST",
            "/refresh/{kind}/{id}",
            "admin",
            "Refetch one title's metadata (admin)",
        ),
        (
            "GET",
            "/match/{kind}/{id}/candidates",
            "admin",
            "TMDB match candidates for a title (admin)",
        ),
        (
            "POST",
            "/match/{kind}/{id}",
            "admin",
            "Fix a title's TMDB match (admin)",
        ),
        ("GET", "/duplicates", "admin", "Duplicate files (admin)"),
        (
            "GET",
            "/language-checks",
            "admin",
            "Audio-language gate results (admin)",
        ),
        (
            "GET",
            "/second-reading",
            "admin",
            "Titles a second reading of the file names would change (admin)",
        ),
    ];
    ops.extend(
        tail.iter()
            .map(|(m, p, tag, sum)| untyped_list(m, p, tag, sum)),
    );
    ops.push(
        with_id(mc("GET", "/photos/{id}/file"), "id")
            .tag("photos")
            .sum("A photo's original file")
            .binary(200, "image/*", "The photo"),
    );
    ops.push(
        mc("GET", "/youtube/channel-art")
            .tag("youtube")
            .sum("A YouTube channel's avatar")
            .q("channel", string())
            .binary(200, "image/*", "The avatar")
            .json(404, api_contract::part::generic_error(), DECLARED),
    );
    ops.push(
        with_id(mc("GET", "/youtube/videos/{id}/thumb"), "id")
            .tag("youtube")
            .sum("A YouTube video's thumbnail")
            .binary(200, "image/*", "The thumbnail"),
    );
    ops.push(
        op("GET", "/health")
            .tag("internal")
            .sum("Liveness and schema version (private listener)")
            .auth(INTERNAL_OPEN)
            .unspecified(200, "status document")
            .unspecified(503, "status document"),
    );
    ops.push(
        op("GET", "/version")
            .tag("internal")
            .sum("Build and schema version (private listener)")
            .auth(INTERNAL_OPEN)
            .unspecified(200, "version document"),
    );
    ops
}

pub(crate) async fn part() -> Part {
    let mut reg = Reg::default();
    let ops = operations(&mut reg);
    Part::new("media-core", routes().await, ops, reg.finish())
}

#[tokio::test]
async fn contract_part_is_current() {
    api_contract::check_part(&part().await, &Default::default());
}

/// Replay tests/vectors/api-media-core.json against the real router over a
/// seeded library: one movie (id 1), one show (id 1) with two episodes.
#[tokio::test]
async fn real_responses_conform_to_the_contract() {
    let part = part().await;
    let state = test_state().await;
    let movie_file = seed_media_file(&state, "/library/movies/Sample (2020)/Sample.mp4").await;
    seed_movie_for_file(&state, movie_file).await;
    let show: i64 = sqlx::query(
        "INSERT INTO shows (title, year, added_at, tmdb_id) VALUES ('Contract Show', 2021, '2026-01-01T00:00:00Z', 4242)",
    )
    .execute(&state.db.pool)
    .await
    .unwrap()
    .last_insert_rowid();
    for n in 1..=2_i64 {
        let file =
            seed_media_file(&state, &format!("/library/tv/Contract Show/S01E0{n}.mkv")).await;
        sqlx::query(
            "UPDATE media_files SET audio_tracks_json = ?, subtitle_tracks_json = ? WHERE id = ?",
        )
        .bind(r#"[{"index":1,"codec":"eac3","channels":6,"language":"eng","title":"Surround"}]"#)
        .bind(r#"[{"index":2,"codec":"subrip","language":"eng","title":null,"forced":false}]"#)
        .bind(file)
        .execute(&state.db.pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO episodes (show_id, season, episode, title, file_id) VALUES (?, 1, ?, ?, ?)",
        )
        .bind(show)
        .bind(n)
        .bind(format!("Episode {n}"))
        .bind(file)
        .execute(&state.db.pool)
        .await
        .unwrap();
    }
    let app = super::router(state);

    let file = api_contract::flows::load("tests/vectors/api-media-core.json");
    let mut rec = api_contract::part::Recorder::new(&part);
    // Principal mode is off in the test state: the acting member is `?sub=`.
    let failures = api_contract::flows::replay(&app, &file, &mut rec, |_| vec![]).await;
    api_contract::check_conformance(&rec.finish(), &failures);
}
