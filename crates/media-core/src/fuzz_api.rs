//! Fuzz entry points: one function per parser of bytes media-core did not
//! produce (subtitles, file names, tags, ffprobe output, feeds, TMDB JSON,
//! bearer tokens). Each takes raw bytes, must never panic, hang or balloon,
//! and asserts the parser's own invariants. Driven by `crates/fuzz-harness`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::filename::{self, RootKind};
use crate::{scanner, subtitles};

fn text(data: &[u8]) -> std::borrow::Cow<'_, str> {
    String::from_utf8_lossy(data)
}

fn json(data: &[u8]) -> Option<Value> {
    serde_json::from_slice(data).ok()
}

/// Every argv media-core builds, with `v` as each value from outside: the
/// file's name, its whole path, the requested language.
pub fn launch_sites(v: &str) -> Vec<crate::launch::Site> {
    use crate::launch::{Site, Tool};
    let mut out = Vec::new();
    for path in [v.to_string(), format!("/media/{v}.mkv")] {
        let path = Path::new(&path);
        let probe = crate::probe::probe_args(path);
        out.push(Site::new("media-core probe", Some(Tool::Ffprobe), &probe));
        let window = crate::dup_gate::window_plan(3_600_000).expect("an hour is long enough")[0];
        let decode = crate::dup_gate::decode_args(path, window);
        out.push(Site::new(
            "media-core duplicate gate",
            Some(Tool::Ffmpeg),
            &decode,
        ));
        for (from, len) in [(None, None), (None, Some(720_000)), (Some(3_000_000), None)] {
            let decode = crate::marker_pass::decode_args(path, from, len);
            out.push(Site::new(
                "media-core skip markers",
                Some(Tool::Ffmpeg),
                &decode,
            ));
        }
        // Only the data directory is not ours; the layout is one of three.
        let room = room();
        for impulses in [None, Some((path, &room))] {
            let programme =
                crate::routes::programme_args(room.layout(), path, impulses, Path::new("/room/p"));
            out.push(Site::new(
                "media-core room programme",
                Some(Tool::Ffmpeg),
                &programme,
            ));
        }
        out.push(Site::new(
            "media-core room probe",
            Some(Tool::Ffmpeg),
            &crate::room::probe_args(2, 512),
        ));
        let lang = subtitles::sanitize_token(v);
        let whisper = subtitles::whisper_args(path, Path::new("/subs/.w"), None, Some(&lang));
        out.push(Site::new("media-core whisper", None, &whisper));
    }
    out
}

/// A room correction that changes nothing.
pub fn room() -> crate::room::PlayableRoom {
    use crate::room::{FilterMatrix, FirGain, Layout, PlayableRoom, RoomMatrix};
    let matrix = RoomMatrix::new(Layout::Stereo, &FilterMatrix::identity(2, 8));
    PlayableRoom::new(matrix.expect("fits"), FirGain::new(1.0).expect("sane"))
}

/// A downloaded SRT: advert stripping, then the WebVTT conversion.
pub fn subtitle(data: &[u8]) {
    let srt = text(data);
    let kept = subtitles::strip_ads(&srt);
    assert!(kept.len() <= srt.len(), "stripping adverts grew the file");
    let vtt = subtitles::srt_to_vtt(&kept);
    assert!(vtt.starts_with("WEBVTT\n\n"));
    assert!(vtt.len() <= kept.len() + 16);
    for line in vtt.lines().filter(|l| l.contains("-->")) {
        assert!(!line.contains(','), "a timing line kept its comma");
    }
}

/// The sidecar name and Whisper argv built from request fields: line 1 the
/// language, line 2 the source.
pub fn subtitle_name(data: &[u8]) {
    let s = text(data);
    let (lang, source) = s.split_once('\n').unwrap_or((&s, ""));
    let name = subtitles::sidecar_name("movie", 1, lang, source);
    assert!(
        name.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b)),
        "{name}"
    );
    let token = subtitles::sanitize_token(lang);
    assert!(!token.is_empty() && !token.starts_with('-'), "{token}");
    let _ = subtitles::imdb_numeric(lang);
    let _ = subtitles::whisper_output_path(Path::new("/out"), Path::new(lang));
}

/// OpenSubtitles search JSON.
pub fn subtitle_search(data: &[u8]) {
    if let Some(v) = json(data) {
        let c = subtitles::parse_search_results(&v);
        assert_eq!(subtitles::pick_best(&c).is_some(), !c.is_empty());
    }
}

/// A library path through every name parser the scanner runs.
pub fn library_path(data: &[u8]) {
    // What a file system can hold: 255 bytes a name, 4096 a path. The name
    // patterns rescan from each match, so an endless name would take seconds.
    let kept: Vec<&[u8]> = data[..data.len().min(4096)]
        .split(|&b| b == b'/')
        .map(|part| &part[..part.len().min(255)])
        .collect();
    let joined = kept.join(&b'/');
    let s = text(&joined);
    let path = PathBuf::from(s.as_ref());
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let dirs = |_: &Path| Some(vec![1i64, 2, 3]);
    for kind in [RootKind::Auto, RootKind::Movies, RootKind::Shows] {
        for seasons in [&dirs as &dyn Fn(&Path) -> Option<Vec<i64>>, &|_: &Path| {
            None
        }] {
            let _ = filename::classify_with(kind, &path, &name, seasons);
        }
    }
    let _ = filename::year_season_marker(&name);
    let _ = filename::after_marker(&name);
    let _ = filename::normalize_show_name(&name);
    let _ = filename::is_corrupt_reversed(&name);
    let _ = filename::absolute_number(&name);
    let numbers = filename::bare_numbers(&name);
    let _ = filename::season_digits_episode(&numbers, 1);
    let _ = filename::has_resolution_token(&name);
    let _ = filename::is_season_pack_folder(&name);
    let _ = scanner::name_title(&path);
    let _ = scanner::movie_key(&path);
    let _ = scanner::placeholder_title(&name);
    let _ = scanner::run_key(&name);
    let _ = scanner::past_range(&name);
    for w in scanner::lead_words(&name) {
        let _ = scanner::release_token(w);
    }
    let _ = scanner::is_video_file(&name);
    let _ = scanner::is_sample_file(&name);
    let _ = scanner::is_audio_file(&name);
    let _ = scanner::is_image_file(&name);
    let _ = scanner::is_audiobook_file(&name);
    let _ = scanner::in_extras_dir(&path, Path::new("/"));
    let _ = scanner::youtube_channel(&[PathBuf::from("/")], &path);
    let _ = crate::show_match::show_folder(&path);
    let _ = crate::show_match::season_dir_number(&name);
    let _ = crate::show_match::folder_tvdb_tag(&name);
    let _ = crate::show_match::folder_year(&name);
    let _ = crate::tmdb_split::normalized_name(&name);
}

/// A `tvshow.nfo`.
pub fn nfo(data: &[u8]) {
    if let Some(id) = crate::show_match::nfo_tvdb(&text(data)) {
        assert!(id > 0);
    }
}

/// Embedded tags as `key=value` lines plus a file stem on the first line, and
/// an EXIF date string.
pub fn media_tags(data: &[u8]) {
    let s = text(data);
    let mut lines = s.split('\n');
    let stem = lines.next().unwrap_or("");
    let tags: BTreeMap<String, String> = lines
        .filter_map(|l| l.split_once('='))
        .map(|(k, v)| (k.to_lowercase(), v.to_string()))
        .collect();
    let _ = scanner::classify_music(&tags, stem);
    let _ = scanner::classify_audiobook(&tags, stem, Some(stem));
    for line in s.split('\n') {
        if let Some(d) = scanner::exif_datetime_to_sortable(line) {
            assert_eq!(d.as_bytes()[4], b'-');
        }
        let _ = scanner::parse_leading_int(line);
        let _ = scanner::parse_leading_year(line);
        let _ = scanner::classify_youtube(None, line);
    }
}

/// A video's `.info.json`.
pub fn youtube_info(data: &[u8]) {
    if let Some(v) = json(data) {
        let m = scanner::classify_youtube(Some(&v), "s2018.e022201 - Title");
        assert!(!m.title.is_empty());
    }
}

/// `ffprobe -print_format json` output.
pub fn ffprobe_json(data: &[u8]) {
    if let Some(v) = json(data) {
        let p = crate::probe::parse_ffprobe_json(&v);
        if let Some(d) = p.duration_secs {
            assert!(d >= 0, "negative duration {d}");
        }
    }
}

/// Raw PCM from an audio window decode, through hashing and comparison, and a
/// stored fingerprint blob.
pub fn fingerprint(data: &[u8]) {
    use crate::dup_gate as gate;
    let pcm: Vec<i16> = data
        .chunks_exact(2)
        .map(|c| i16::from_le_bytes([c[0], c[1]]))
        .cycle()
        .take(if data.len() < 2 { 0 } else { 40_000 })
        .collect();
    let _ = gate::hash_window(&pcm);
    let words = gate::from_blob(data);
    let (a, b) = words.split_at(words.len() / 2);
    let _ = gate::best_alignment(a, b);
    let fp = |w: &[u32]| gate::Fingerprint {
        starts_ms: [0, 1000],
        windows: [Some(w.to_vec()), Some(w.to_vec())],
    };
    let _ = gate::compare(&fp(a), &fp(b));
}

/// A picture or audio file from the library, as the scanner and the artwork
/// route read it: embedded cover, EXIF fields, header pricing and decode.
pub fn media_file(data: &[u8]) {
    let path = std::env::temp_dir().join(format!("eex-fuzz-media-{}", std::process::id()));
    if std::fs::write(&path, data).is_err() {
        return;
    }
    let _ = scanner::read_embedded_art(&path);
    let _ = scanner::read_photo_meta(&path);
    if let Ok((decoder, _cost)) = crate::artwork::open(&path)
        && let Ok((img, turn)) = crate::artwork::decode(decoder)
        && let Ok(webp) = crate::artwork::variant(&img, turn, 96)
    {
        assert!(webp.starts_with(b"RIFF"));
    }
}

/// A podcast RSS document.
pub fn rss(data: &[u8]) {
    if let Ok(feed) = crate::podcasts::parse_rss(&text(data)) {
        for e in &feed.episodes {
            assert!(!e.audio_url.is_empty());
            assert!(!e.guid.is_empty());
        }
    }
}

/// `itunes:duration` and `pubDate`, one per line.
pub fn rss_fields(data: &[u8]) {
    for line in text(data).split('\n') {
        let _ = crate::podcasts::parse_itunes_duration(line);
        let _ = crate::podcasts::parse_pub_date(line);
    }
}

/// TMDB listings, episode groups and search results.
pub fn tmdb_json(data: &[u8]) {
    use crate::episode_group as g;
    let Some(v) = json(data) else { return };
    let _ = g::air_date_groups(&v);
    let _ = g::tvdb_order_id(&v);
    let _ = g::tv_order_id(&v);
    let _ = g::other_order_ids(&v);
    for eps in [
        g::group_episodes(&v),
        g::every_group_episode(&v),
        g::season_listing(&v),
    ] {
        let _ = g::keeps_own_seasons(&eps, &[1, 2]);
        let _ = g::season_is_own(&eps, 1);
        let _ = g::titled_episode(&eps, "s01e01 - Pilot.mkv", None, 1);
    }
}

/// A bearer principal as a caller sends it, checked with a fixed test secret.
pub fn principal(data: &[u8]) {
    let forged =
        crate::auth::verify_principal("fuzz-secret-fuzz-secret-fuzz-secret", &text(data), 0);
    assert!(forged.is_err(), "an unsigned token was accepted");
}

/// The search box, turned into an FTS5 expression.
pub fn search_box(data: &[u8]) {
    let q = text(data);
    if let Some(m) = crate::routes::fts_query(&q) {
        // Only the quotes the builder writes: two per word.
        assert_eq!(m.matches('"').count() % 2, 0);
        assert!(m.starts_with('"') && m.ends_with("\"*"));
    }
    let _ = crate::cron::parse_cron(&q);
    let _ = crate::lang_gate::whisper_code(&q);
}
