//! Fuzz entry points: one function per parser of bytes the gateway did not
//! produce (request paths, queries and bodies, manifests from the transcoder,
//! TMDB/Radarr/Sonarr/Plex/OMDb payloads, tool output). Driven by
//! `crates/fuzz-harness`.

use axum::http::{HeaderMap, HeaderValue, Uri};
use serde_json::Value;

use crate::{app, arr, parental, plex, proxy, ratings, routes, stores, suggestions, tmdb, trailer};

fn text(data: &[u8]) -> std::borrow::Cow<'_, str> {
    String::from_utf8_lossy(data)
}

fn json(data: &[u8]) -> Option<Value> {
    serde_json::from_slice(data).ok()
}

/// Every argv the gateway builds for a trailer, with `v` as the requested id:
/// none at all unless `v` has an id's shape.
pub fn launch_sites(v: &str) -> Vec<media_core::launch::Site> {
    use media_core::launch::{Site, Tool};
    let mut out = Vec::new();
    if let Some(a) = trailer::ytresolve_args(v) {
        out.push(Site::new("gateway eex-ytresolve", None, &a));
    }
    if let Some(a) = trailer::ytdlp_args(v) {
        out.push(Site::new("gateway yt-dlp", None, &a));
    }
    if trailer::valid_youtube_id(v) {
        let part = |s: &str| std::path::PathBuf::from(format!("/mux/{v}.{s}.part"));
        let a = trailer::mux_args(&part("v"), &part("a"), &part("out"));
        out.push(Site::new("gateway trailer mux", Some(Tool::Ffmpeg), &a));
    }
    out
}

/// A request path and query through the decoders and the log redactor.
pub fn request_uri(data: &[u8]) {
    let s = text(data);
    if let Some(d) = proxy::decode_uri_component(&s) {
        // A strict decode round-trips through the encoder.
        assert_eq!(
            proxy::decode_uri_component(&proxy::encode_uri_component(&d)).as_deref(),
            Some(d.as_str())
        );
        for (i, _) in s.match_indices('%') {
            let hex = s.as_bytes().get(i + 1..i + 3).unwrap_or_default();
            assert!(
                hex.len() == 2 && hex.iter().all(u8::is_ascii_hexdigit),
                "a malformed escape was accepted"
            );
        }
    }
    if let Some(p) = app::remove_dot_segments(&s) {
        assert!(p.starts_with('/') || !s.starts_with(['/', '\\']), "{p}");
        assert!(!p.contains('\\'));
        assert!(
            app::remove_dot_segments(&p).is_none(),
            "not idempotent: {p}"
        );
    }
    let redacted = app::redact_request_secrets(&s);
    assert_eq!(app::redact_request_secrets(&redacted), redacted);
    let _ = arr::shared::path_id(&s);
    let _ = arr::shared::normalize_path(&s);
    let _ = routes::watch_target("movie", &s);
    let _ = tmdb::positive_id(Some(&s));
    let _ = ratings::imdb_id(&s);
    let _ = ratings::rt_slug(&s);
    let _ = parental::Title::parse(&s);
    let _ = parental::rating_allowed(Some(&s), Some("PG-13"));
    if trailer::valid_youtube_id(&s) {
        assert_eq!(s.len(), 11);
    }
    if let Ok(uri) = Uri::try_from(data) {
        let pairs = arr::shared::query_pairs(&uri);
        let _ = arr::shared::query_first(&pairs, "id");
        let q = proxy::query_without_token(&uri);
        assert!(!q.starts_with("?t=") && !q.contains("&t="), "{q}");
    }
}

/// Forwarded headers a client-visible URL is minted from, one value a line.
pub fn forwarded_headers(data: &[u8]) {
    let mut h = HeaderMap::new();
    let mut lines = data.split(|&b| b == b'\n');
    for name in ["host", "x-forwarded-host", "x-forwarded-proto"] {
        if let Some(v) = lines.next().and_then(|l| HeaderValue::from_bytes(l).ok()) {
            h.insert(name, v);
        }
    }
    let base = tmdb::public_base_url(&h, &["https://app.example.test".into()]);
    // What a client would connect to, not what the text looks like.
    if let Ok(url) = reqwest::Url::parse(&base) {
        let host = url.host_str().unwrap_or_default();
        assert!(
            host == "app.example.test" || host.ends_with(".app.example.test"),
            "an unlisted host was echoed: {base}"
        );
        assert!(url.query().is_none() && url.fragment().is_none() && url.username().is_empty());
    }
    let _ = tmdb::public_base_url(&h, &[]);
}

/// The transcoder's manifest with the caller's token appended.
pub fn token_manifest(data: &[u8]) {
    let s = text(data);
    let out = proxy::transcode::append_token_to_manifest(&s, "T0K");
    assert_eq!(out.matches('\n').count(), s.matches('\n').count());
}

/// Radarr/Sonarr JSON: search results, releases, history, and admin bodies.
pub fn arr_json(data: &[u8]) {
    use arr::shared as sh;
    let Some(v) = json(data) else { return };
    let rows: Vec<Value> = v.as_array().cloned().unwrap_or_default();
    let ranked = arr::search::rank("the thing", rows.clone(), &rows, "tmdbId");
    assert!(ranked.len() <= rows.len() * 2);
    let _ = arr::search::is_id_term(v.as_str().unwrap_or_default());
    let _ = sh::map_history(&v);
    assert_eq!(sh::by_quality(rows.iter().collect()).len(), rows.len());
    arr::sonarr::fuzz_rank(&rows);
    let _ = sh::pick_profile(&rows, "HD-1080p");
    for r in rows.iter().chain([&v]) {
        let _ = sh::arr_accepted(r);
        let _ = sh::grab_body(r);
        let _ = sh::project_release(r, Some(10.0));
        let _ = sh::release_summary(r);
        let _ = sh::parse_interactive_grab(r);
        let patch = sh::extract_edit_patch(r);
        assert!(patch.len() <= 3);
        let _ = sh::merge_edit(r.clone(), patch);
        let _ = sh::js_str(r);
    }
}

/// TMDB, OMDb and model responses.
pub fn tmdb_json(data: &[u8]) {
    let Some(v) = json(data) else { return };
    let rows: Vec<Value> = v
        .as_array()
        .or_else(|| v.get("results").and_then(Value::as_array))
        .cloned()
        .unwrap_or_default();
    let _ = tmdb::project_episode_facts(&v);
    let _ = tmdb::project_stills(&v);
    let _ = tmdb::project_art("tv", &v);
    let _ = tmdb::project_art("movie", &v);
    let _ = tmdb::project_reviews(&rows);
    let _ = tmdb::project_person_cast(&rows);
    let _ = tmdb::project_person_crew(&rows);
    let _ = tmdb::js_string(&v);
    let _ = ratings::parse_omdb(&v);
    let _ = suggestions::prompt::read_tool_use(&v);
    let items = suggestions::tmdb::dedupe(rows.iter().cloned(), Some("2026-01-01"));
    assert!(items.len() <= rows.len());
    let lib: Vec<_> = rows.iter().map(suggestions::LibItem::from_value).collect();
    let _ = suggestions::genre_counts(&lib);
}

/// Stored JSON files and member bodies.
pub fn stored_json(data: &[u8]) {
    let Some(v) = json(data) else { return };
    for e in stores::normalize_id_title_list(Some(&v)) {
        assert!(e.id > 0 && !e.title.contains('\n'));
    }
    let _ = stores::normalize_watch_list(Some(&v));
    let _ = stores::normalize_policy(&v);
    let _ = routes::parse_policy(&v);
    let _ = routes::js_number(Some(&v));
    let mut scrubbed = v.clone();
    emerald_contracts::telemetry::scrub_value(&mut scrubbed);
    let mut map = plex::KindMap::default();
    plex::index_item(&mut map, &v);
    let _ = serde_json::from_value::<trailer::Resolved>(v);
}

/// Text from other programs: a Rotten Tomatoes page, PMS prefs XML, `ffprobe
/// -version`, and titles headed for a prompt.
pub fn foreign_text(data: &[u8]) {
    let s = text(data);
    let _ = ratings::parse_rt_page(&s);
    let _ = plex::pref(&s, "PublishServerOnPlexOnlineKey");
    if let Some(t) = trailer::parse_ffprobe_version(&s) {
        let _ = trailer::classify_version_token(t);
    }
    let clean = stores::sanitize_title(&s);
    assert!(!clean.contains(['\n', '\r', '\0']));
    let set = suggestions::title_set([s.as_ref()], true);
    assert!(s.is_empty() || suggestions::title_matches(&s, &set));
    let _ = routes::js_str_number(&s);
}

/// A stream token and an internal principal as a caller sends them.
pub fn media_token(data: &[u8]) {
    let s = text(data);
    assert!(emerald_contracts::stream_token::verify(b"fuzz-secret", &s).is_err());
    let _ = emerald_contracts::jwe::decode_protected_header(&s);
    assert!(emerald_contracts::jwe::decrypt_with_key(&[7; 32], &s).is_err());
}
