//! Fuzz entry points: one function per parser of bytes this service did not
//! produce (guide data, provider JSON, HLS manifests, ffmpeg output, request
//! decoders). Each takes raw bytes, must never panic, hang or balloon, and
//! asserts the parser's own invariants. Driven by `crates/fuzz-harness`
//! (cargo test and the stable engine) and by the libFuzzer crate in `/fuzz`.

use std::collections::{HashMap, HashSet};

use serde_json::Value;

use crate::epg_resolve::{self, CatalogChannel};
use crate::xmltv::{self, ChannelDef, Parser, Programme};
use crate::{hls, playlist, remux_map, xtream};

fn text(data: &[u8]) -> std::borrow::Cow<'_, str> {
    String::from_utf8_lossy(data)
}

/// Every ffmpeg argv iptv builds, with `v` as each value from outside.
pub fn launch_sites(v: &str) -> Vec<media_core::launch::Site> {
    use media_core::launch::{Site, Tool};
    let proxy = ["-http_proxy".to_string(), "http://127.0.0.1:1".to_string()];
    let creds = xtream::Creds {
        host: "http://host.example.test".into(),
        username: v.into(),
        password: v.into(),
    };
    let url = crate::dvr::live_url(&creds, 42);
    // The provider's own text as the whole URL, too: refused unless it is one.
    let raw = v.to_string();
    let mut out = crate::remux::fuzz::launch_sites(v);
    for u in [&url, &raw] {
        let file = crate::dvr::Output::File("/dvr/01J.ts");
        let record = crate::dvr::build_record_args(u, file, 60.0, &proxy);
        out.push(Site::new("iptv dvr", Some(Tool::Ffmpeg), &record));
        let append = crate::dvr::Output::Append { offset_secs: 88.7 };
        let resume = crate::dvr::build_record_args(u, append, 60.0, &proxy);
        out.push(Site::new("iptv dvr (resume)", Some(Tool::Ffmpeg), &resume));
        let live = crate::fingerprint::live_capture_args(u, 15, "ua", &proxy);
        out.push(Site::new(
            "iptv feed check (live)",
            Some(Tool::Ffmpeg),
            &live,
        ));
    }
    // Nothing from outside is in these: the broadcast comes through a pipe.
    let antenna = crate::dvr::build_hub_record_args("/dvr/01J.ts", 60.0);
    out.push(Site::new("iptv dvr (tuner)", Some(Tool::Ffmpeg), &antenna));
    let watch = crate::dvr::watch::fuzz_args();
    out.push(Site::new("iptv recording play", Some(Tool::Ffmpeg), &watch));
    let segs = crate::fingerprint::segment_capture_args(&["/tmp/a/seg_00001.ts".into()]);
    out.push(Site::new(
        "iptv feed check (segments)",
        Some(Tool::Ffmpeg),
        &segs,
    ));
    for path in [raw, format!("/dvr/{v}.ts")] {
        let decode = crate::ad_detect::signal::decode_args(std::path::Path::new(&path));
        out.push(Site::new("iptv ad detection", Some(Tool::Ffmpeg), &decode));
    }
    out
}

fn xmltv_run(
    data: &[u8],
    chunk: usize,
    keep: Option<&[String]>,
) -> Result<(Vec<Programme>, Vec<ChannelDef>), String> {
    let mut parser = Parser::new(true);
    if let Some(ids) = keep {
        parser.keep_channels(ids.iter().cloned());
    }
    let mut programmes = Vec::new();
    let mut channels = Vec::new();
    for piece in data.chunks(chunk.max(1)) {
        let batch = parser.push(piece)?;
        programmes.extend(batch.programmes);
        channels.extend(batch.channels);
    }
    let batch = parser.finish()?;
    programmes.extend(batch.programmes);
    channels.extend(batch.channels);
    Ok((programmes, channels))
}

/// An XMLTV feed (plain or gzip) through the streaming parser. However the
/// bytes are chunked, the programmes and channels are the same.
pub fn xmltv(data: &[u8]) {
    let whole = xmltv_run(data, usize::MAX, None);
    let chunk = 1 + usize::from(data.last().copied().unwrap_or(0));
    let chunked = xmltv_run(data, chunk, None);
    match (&whole, &chunked) {
        (Ok(a), Ok(b)) => {
            assert_eq!(a.0, b.0, "chunking changed the programmes");
            assert_eq!(a.1, b.1, "chunking changed the channels");
            for p in &a.0 {
                assert!(p.start_utc.ends_with('Z') && p.stop_utc.ends_with('Z'));
                assert_eq!(p.channel_id, xmltv::normalize_epg_channel_id(&p.channel_id));
            }
            let keep: Vec<String> = a.0.iter().take(1).map(|p| p.channel_id.clone()).collect();
            if let Ok(kept) = xmltv_run(data, chunk, Some(&keep)) {
                assert!(kept.0.iter().all(|p| keep.contains(&p.channel_id)));
            }
        }
        (Err(_), Err(_)) => {}
        (a, b) => panic!(
            "chunking changed the verdict: whole ok={} chunked ok={}",
            a.is_ok(),
            b.is_ok()
        ),
    }
}

/// An XMLTV timestamp and a channel id.
pub fn xmltv_time(data: &[u8]) {
    let s = text(data);
    if let Some(iso) = xmltv::xmltv_time_to_iso(&s) {
        assert!(
            iso.is_ascii() && iso.ends_with('Z') && iso.len() >= 24,
            "{iso}"
        );
    }
    let id = xmltv::normalize_epg_channel_id(&s);
    assert_eq!(id, xmltv::normalize_epg_channel_id(&id));
    crate::epg::fuzz_titles(&s);
}

/// Guide-id resolution over provider names and feed channel definitions.
/// Line 1 is a channel name, line 2 its tvg-id, every other line a feed
/// channel `id<TAB>name<TAB>name...`.
pub fn epg_resolve(data: &[u8]) {
    let s = text(data);
    let mut lines = s.split('\n');
    let name = lines.next().unwrap_or("");
    let tvg = lines.next().filter(|t| !t.is_empty());
    let defs: Vec<ChannelDef> = lines
        .take(64)
        .map(|l| {
            let mut cols = l.split('\t');
            ChannelDef {
                id: cols.next().unwrap_or("").to_string(),
                names: cols.map(String::from).collect(),
            }
        })
        .collect();
    let with_epg: HashSet<String> = defs
        .iter()
        .filter_map(|d| epg_resolve::epg_id(Some(&d.id)))
        .collect();
    let channel = CatalogChannel {
        name: name.to_string(),
        epg_channel_id: tvg.map(String::from),
    };
    let twins = [
        CatalogChannel {
            name: name.to_string(),
            epg_channel_id: tvg.map(String::from),
        },
        CatalogChannel {
            name: name.to_string(),
            epg_channel_id: tvg.map(String::from),
        },
    ];
    let mut index = epg_resolve::build_epg_name_index(&defs, with_epg.clone());
    index.catalog_tvg = epg_resolve::catalog_tvg_index(&twins, &with_epg);
    let _ = epg_resolve::normalize_channel_name(Some(name));
    let _ = epg_resolve::resolve_epg_id(&channel, &index);
    let _ = epg_resolve::callsign_ids(&channel, &index);
    for d in &defs {
        let ch = CatalogChannel {
            name: d.names.first().cloned().unwrap_or_default(),
            epg_channel_id: Some(d.id.clone()),
        };
        let _ = epg_resolve::resolve_epg_id(&ch, &index);
        let _ = crate::siblings::sibling_feed_key(&ch.name);
    }
}

/// Provider `player_api.php` JSON through every list parser and coercion.
pub fn xtream_json(data: &[u8]) {
    let Ok(v) = serde_json::from_slice::<Value>(data) else {
        return;
    };
    let at = "2026-01-01T00:00:00.000Z";
    let _ = xtream::parse_account_info(&v);
    let _ = xtream::parse_categories(&v);
    let _ = xtream::parse_live_streams(&v, at);
    let _ = xtream::parse_vod_streams(&v, at);
    let _ = xtream::parse_series_list(&v, at);
    let _ = xtream::parse_series_info(&v, 1);
    let mut stack = vec![&v];
    let mut seen = 0;
    while let Some(x) = stack.pop() {
        seen += 1;
        if seen > 4096 {
            break;
        }
        let n = xtream::num(x);
        assert!(n.is_finite());
        let _ = xtream::num_or_null(x);
        let _ = xtream::str_(x);
        if let Some(d) = xtream::safe_epoch(x) {
            let _ = xtream::iso(d);
        }
        match x {
            Value::Array(a) => stack.extend(a),
            Value::Object(o) => stack.extend(o.values()),
            Value::String(s) => {
                let _ = xtream::retry_at(s, 1_800_000_000);
                let _ = xtream::normalize_epg_channel_id(Some(s.clone()));
            }
            _ => {}
        }
    }
}

/// A provider channel name written into an M3U attribute, and the forwarded
/// host headers a playlist URL is minted from. Line 1 is the name, line 2
/// `X-Forwarded-Host`, line 3 `Host`, line 4 `X-Forwarded-Proto`.
pub fn m3u(data: &[u8]) {
    let s = text(data);
    let escaped = playlist::escape_m3u_attr(&s);
    assert!(
        !escaped.contains(['\r', '\n', '\t', '"']),
        "an escaped attribute can break out of its line or quotes"
    );
    let mut headers = axum::http::HeaderMap::new();
    let mut lines = data.split(|&b| b == b'\n').skip(1);
    for name in ["x-forwarded-host", "host", "x-forwarded-proto"] {
        if let Some(v) = lines
            .next()
            .and_then(|l| axum::http::HeaderValue::from_bytes(l).ok())
        {
            headers.insert(name, v);
        }
    }
    let allowed = vec!["https://tv.example.test".to_string()];
    let base = playlist::public_base_url(&headers, &allowed);
    // What a client would connect to, not what the text looks like.
    if let Ok(url) = emerald_fetch::Url::parse(&base) {
        let host = url.host_str().unwrap_or_default();
        assert!(
            host == "tv.example.test" || host.ends_with(".tv.example.test"),
            "an unlisted host was echoed: {base}"
        );
        assert!(url.query().is_none() && url.fragment().is_none() && url.username().is_empty());
    }
    let open = playlist::public_base_url(&headers, &[]);
    assert!(open.starts_with("http://") || open.starts_with("https://"));
    let host = s.lines().next().unwrap_or("");
    if playlist::is_allowed_public_host(host, &allowed) {
        let h = host.to_lowercase();
        let h = h.rsplit_once(':').map_or(h.as_str(), |(h, _)| h);
        assert!(h == "tv.example.test" || h.ends_with(".tv.example.test"));
    }
}

/// An upstream HLS manifest rewritten to proxy URLs. Line 1 is the base URL.
pub fn hls_manifest(data: &[u8]) {
    let s = text(data);
    let (base, manifest) = s.split_once('\n').unwrap_or(("", &s));
    let owner = hls::parse_owner(Some("vod"), Some(base))
        .or_else(|| hls::parse_owner(Some("series"), Some("7")));
    let sign = |u: &str| crate::streams::encode_uri_component(u);
    for owner in [None, owner.as_ref()] {
        let out = hls::rewrite_manifest(manifest, base, sign, "/p", owner);
        let (inp, outp): (Vec<&str>, Vec<&str>) =
            (manifest.split('\n').collect(), out.split('\n').collect());
        assert_eq!(inp.len(), outp.len(), "the rewrite added or lost a line");
        for (i, o) in inp.iter().zip(&outp) {
            let i = i.strip_suffix('\r').unwrap_or(i);
            if !i.is_empty() && !i.starts_with('#') {
                assert!(
                    o.starts_with("/p?u="),
                    "a media line escaped the proxy: {o}"
                );
                assert!(!o.contains([' ', '\r', '"']), "{o}");
            }
        }
    }
    let _ = hls::parse_owner(Some(base), Some(manifest));
    let _ = hls::is_word_id(base);
}

/// ffmpeg's own live playlist rewritten for the client, across a session
/// swap, plus the segment-token shape. Line 1 is the session id.
pub fn remux_manifest(data: &[u8]) {
    let s = text(data);
    let (session, manifest) = s.split_once('\n').unwrap_or(("s1", &s));
    let mut conts = HashMap::new();
    let mut cache = HashMap::new();
    let mut sign = |rid: &str| format!("tok.{}", rid.len());
    for sid in [session, "other", session] {
        let out = remux_map::rewrite_remux_manifest(
            manifest,
            "42",
            sid,
            "sub",
            &mut conts,
            Some(&mut cache),
            &mut sign,
        );
        for line in out.split('\n') {
            // Every segment the client is sent is a tokenised URL of this API.
            if !line.starts_with('#') && remux_map::is_seg_file(line.trim()) {
                panic!("a raw segment name reached the client");
            }
        }
        assert!(cache.keys().all(|k| remux_map::is_seg_file(k)));
    }
    if let Some((sess, seg)) = remux_map::segment_resource(&s) {
        assert!(!sess.is_empty() && remux_map::is_seg_file(seg));
    }
    let _ = remux_map::reconnect_delay(data.len() as u32);
}

/// ffmpeg stderr through the launch probe and the credential scrubber.
pub fn ffmpeg_stderr(data: &[u8]) {
    crate::remux::fuzz::stderr(data);
}

/// A live feed on its way to ffmpeg: HTTP framing and transport stream packets.
pub fn live_feed(data: &[u8]) {
    crate::egress::tap::fuzz(data);
}

/// The freeze watcher's sample: thumbnails, framecrc text, playlist window.
pub fn picture_sample(data: &[u8]) {
    crate::remux::fuzz::picture(data);
}

/// Raw thumbnail frames from ffmpeg: cadence, stillness and fingerprint match.
pub fn frame_bytes(data: &[u8]) {
    crate::remux::fuzz::cadence(data);
    let _ = crate::fingerprint::is_still(data);
    let (a, b) = data.split_at(data.len() / 2);
    for min in [0, 1, crate::fingerprint::MIN_OVERLAP_FRAMES] {
        if let Some(m) = crate::fingerprint::compare(a, b, min) {
            assert!(m.overlap >= min.max(1) || min == 0);
            assert!(m.score.is_finite(), "score {}", m.score);
        }
    }
}

/// A `Range` request header.
pub fn range_header(data: &[u8]) {
    crate::dvr::fuzz::range(data);
}

/// The DVR schedule body.
pub fn dvr_body(data: &[u8]) {
    crate::dvr::fuzz::body(data);
}

/// Query-string and header decoders of the catalog, guide and stream routes.
pub fn iptv_query(data: &[u8]) {
    crate::api::fuzz_query(data);
    crate::catalog::fuzz_search(data);
    crate::streams::fuzz_decoders(data);
}

/// A stream token as a caller sends it, checked with a fixed test secret.
pub fn iptv_stream_token(data: &[u8]) {
    let s = text(data);
    let _ = playlist::verify("fuzz-secret", &s);
}
