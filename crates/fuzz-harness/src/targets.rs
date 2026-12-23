//! The registry: one entry per parser group. `fuzz-inventory.json` and
//! `scripts/fuzz.sh --list` name them the same way.

use crate::r#gen as g;
use crate::guard::Limits;

pub struct Target {
    pub name: &'static str,
    pub run: fn(&[u8]),
    /// Grammars; one is drawn per generated input.
    pub generate: &'static [g::Generator],
    /// Hand-written inputs, beside any in `fuzz/corpus/<name>/`.
    pub seeds: &'static [&'static [u8]],
    pub limits: Limits,
}

const fn t(name: &'static str, run: fn(&[u8]), generate: &'static [g::Generator]) -> Target {
    Target {
        name,
        run,
        generate,
        seeds: &[],
        limits: Limits::DEFAULT,
    }
}

/// For a target whose output is sized by a number in the input, not by its
/// length: a playlist lists every segment of a title of up to 100 hours.
const fn playlist(mut target: Target) -> Target {
    target.limits.alloc_base = 48 << 20;
    // One input builds two dozen of them.
    target.limits.time_base = std::time::Duration::from_secs(10);
    target
}

/// Picture decodes are priced from the header and capped at the server's own
/// 256 MiB budget, whatever the file's length; three copies can be live.
const fn picture(mut target: Target) -> Target {
    target.limits.alloc_base = 768 << 20;
    target.limits.time_base = std::time::Duration::from_secs(10);
    target
}

const fn seeded(mut target: Target, seeds: &'static [&'static [u8]]) -> Target {
    target.seeds = seeds;
    target
}

pub static ALL: &[Target] = &[
    // Guide data.
    t("xmltv", iptv::fuzz_api::xmltv, &[g::xmltv]),
    seeded(t("xmltv_time", iptv::fuzz_api::xmltv_time, &[g::times, g::text]), &[
        b"20261016123000 +0000",
    ]),
    t("epg_resolve", iptv::fuzz_api::epg_resolve, &[g::lines]),
    // Playlists and provider JSON.
    t("xtream_json", iptv::fuzz_api::xtream_json, &[g::json, g::json_rows]),
    t("m3u", iptv::fuzz_api::m3u, &[g::lines, g::headers]),
    t("hls_manifest", iptv::fuzz_api::hls_manifest, &[g::hls]),
    t("remux_manifest", iptv::fuzz_api::remux_manifest, &[g::hls]),
    t("live_feed", iptv::fuzz_api::live_feed, &[g::transport, g::headers, g::bytes]),
    // ffmpeg output read by iptv.
    t("ffmpeg_stderr", iptv::fuzz_api::ffmpeg_stderr, &[g::stderr]),
    t("picture_sample", iptv::fuzz_api::picture_sample, &[g::framecrc, g::hls]),
    t("frame_bytes", iptv::fuzz_api::frame_bytes, &[g::bytes]),
    // Requests to iptv.
    seeded(t("range_header", iptv::fuzz_api::range_header, &[g::range]), &[
        b"\0\x04\0\0\0\0\0\0bytes=0-499",
    ]),
    seeded(t("dvr_body", iptv::fuzz_api::dvr_body, &[g::json]), &[
        br#"{"channel_stream_id":42,"channel_name":"CNN","title":"News","start_utc":"2030-01-01T00:00:00.000Z","stop_utc":"2030-01-01T01:00:00.000Z"}"#,
    ]),
    t("iptv_query", iptv::fuzz_api::iptv_query, &[g::uri, g::text]),
    t("iptv_stream_token", iptv::fuzz_api::iptv_stream_token, &[g::token, g::text]),
    // Subtitles.
    t("subtitle", media_core::fuzz_api::subtitle, &[g::subtitles]),
    t("subtitle_name", media_core::fuzz_api::subtitle_name, &[g::text, g::lines]),
    seeded(t("subtitle_search", media_core::fuzz_api::subtitle_search, &[g::json]), &[
        br#"{"data":[{"attributes":{"download_count":5,"files":[{"file_id":7}]}}]}"#,
    ]),
    // The library.
    t("library_path", media_core::fuzz_api::library_path, &[g::path]),
    seeded(t("nfo", media_core::fuzz_api::nfo, &[g::rss]), &[
        b"<tvshow><tvdbid>123</tvdbid><uniqueid type=\"tvdb\">9</uniqueid></tvshow>",
    ]),
    seeded(t("media_tags", media_core::fuzz_api::media_tags, &[g::tags]), &[
        b"stem\nartist=A\n2023:06:14 10:20:30",
    ]),
    t("youtube_info", media_core::fuzz_api::youtube_info, &[g::json]),
    t("ffprobe_json", media_core::fuzz_api::ffprobe_json, &[g::ffprobe, g::json]),
    t("fingerprint", media_core::fuzz_api::fingerprint, &[g::bytes]),
    picture(t("media_file", media_core::fuzz_api::media_file, &[g::bytes])),
    // Feeds and third-party JSON.
    t("rss", media_core::fuzz_api::rss, &[g::rss]),
    t("rss_fields", media_core::fuzz_api::rss_fields, &[g::text, g::lines]),
    t("tmdb_groups", media_core::fuzz_api::tmdb_json, &[g::json, g::json_rows]),
    t("principal", media_core::fuzz_api::principal, &[g::token]),
    t("search_box", media_core::fuzz_api::search_box, &[g::text]),
    // The transcoder.
    playlist(t("keyframe_csv", transcoder::fuzz_api::keyframe_csv, &[g::keyframes])),
    t("tool_output", transcoder::fuzz_api::tool_output, &[g::ffprobe, g::stderr]),
    t("grant_body", transcoder::fuzz_api::grant_body, &[g::grant]),
    t("asset_name", transcoder::fuzz_api::asset_name, &[g::text, g::uri]),
    // Sign-in.
    t("auth_tokens", auth::fuzz_api::tokens, &[g::token, g::json]),
    t("auth_headers", auth::fuzz_api::headers, &[g::headers]),
    t("plex_payload", auth::fuzz_api::plex_payload, &[g::plex_xml, g::http_date, g::json]),
    t("auth_bodies", auth::fuzz_api::bodies, &[g::json, g::text]),
    // The gateway.
    t("request_uri", gateway::fuzz_api::request_uri, &[g::uri, g::text]),
    t("forwarded_headers", gateway::fuzz_api::forwarded_headers, &[g::lines, g::text]),
    t("token_manifest", gateway::fuzz_api::token_manifest, &[g::hls]),
    t("arr_json", gateway::fuzz_api::arr_json, &[g::json_rows, g::json]),
    t("tmdb_json", gateway::fuzz_api::tmdb_json, &[g::json_rows, g::json]),
    t("stored_json", gateway::fuzz_api::stored_json, &[g::json_rows, g::json]),
    t("foreign_text", gateway::fuzz_api::foreign_text, &[g::plex_xml, g::text]),
    t("media_token", gateway::fuzz_api::media_token, &[g::token]),
];

pub fn find(name: &str) -> Option<&'static Target> {
    ALL.iter().find(|t| t.name == name)
}
