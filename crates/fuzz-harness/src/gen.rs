//! Grammar-aware generators: inputs that are mostly well formed, so a parser
//! gets past its first check, with hostile values in the leaves.

use crate::engine::{NASTY, Rng};

pub type Generator = fn(&mut Rng) -> Vec<u8>;

fn nasty(r: &mut Rng) -> String {
    String::from_utf8_lossy(NASTY[r.below(NASTY.len())]).into_owned()
}

const WORDS: &[&str] = &[
    "Show",
    "The",
    "Movie",
    "CNN",
    "West",
    "HD",
    "4K",
    "(US)",
    "é",
    "日本",
    "\u{1F600}",
    "a",
    "S01E02",
    "1080p",
    "2024",
    "East",
    "WCBS",
    "Bob's",
    "&",
    "-",
    "x265",
    "[Grp]",
];

fn words(r: &mut Rng, max: usize) -> String {
    let n = r.below(max + 1);
    let mut out = String::new();
    for i in 0..n {
        if i > 0 {
            out.push_str(r.pick(&[" ", ".", "_", " - "]));
        }
        if r.chance(12) {
            out.push_str(&nasty(r));
        } else {
            out.push_str(r.pick(WORDS));
        }
    }
    out
}

fn number(r: &mut Rng) -> String {
    match r.below(10) {
        0..=4 => r.below(100).to_string(),
        5 => r.range(-5, 5).to_string(),
        6 => format!("{}.{}", r.below(5000), r.below(1000)),
        7 => (r.next_u64() as i64).to_string(),
        8 => format!("1e{}", r.below(400)),
        _ => r
            .pick(&[
                "NaN",
                "inf",
                "-0",
                "",
                "1e308",
                "9007199254740993",
                "0x10",
                "+5",
                "٣",
            ])
            .into(),
    }
}

/// Now and then repeat a generated piece many times, so a list long enough to
/// trip a sort or a quadratic scan turns up.
fn count(r: &mut Rng) -> usize {
    match r.below(8) {
        0 => 0,
        1..=5 => 1 + r.below(6),
        6 => 20 + r.below(60),
        _ => 100 + r.below(300),
    }
}

fn xmltv_time(r: &mut Rng) -> String {
    let mut s = format!(
        "{:04}{:02}{:02}{:02}{:02}{:02}",
        r.range(0, 3000),
        r.below(14),
        r.below(34),
        r.below(26),
        r.below(62),
        r.below(62)
    );
    s.push_str(r.pick(&[" ", "", "\t", "\u{a0}", "  "]));
    s.push_str(r.pick(&[
        "+0000",
        "-0500",
        "+9999",
        "0000",
        "+00",
        "+\u{1F600}00",
        "é000",
        "Z",
    ]));
    s
}

fn xml_text(r: &mut Rng) -> String {
    let mut t = words(r, 5);
    if r.chance(3) {
        t.push_str(r.pick(&[
            "&amp;",
            "&#233;",
            "&#x1F600;",
            "&bogus;",
            "&#xD800;",
            "<![CDATA[x]]>",
            "&",
        ]));
    }
    t
}

pub fn xmltv(r: &mut Rng) -> Vec<u8> {
    let mut s = String::from("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE tv>\n<tv>\n");
    for i in 0..count(r) {
        if r.chance(4) {
            s.push_str(&format!(
                "<channel id=\"ch{i}.us\"><display-name lang=\"en\">{}</display-name><icon src=\"{}\"/></channel>\n",
                xml_text(r),
                nasty(r)
            ));
        } else {
            s.push_str(&format!(
                "<programme start=\"{}\" stop='{}' channel=\"ch{}.us\">",
                xmltv_time(r),
                xmltv_time(r),
                r.below(4)
            ));
            for tag in [
                "title",
                "sub-title",
                "desc",
                "category",
                "date",
                "episode-num",
                "new",
            ] {
                if r.chance(2) {
                    s.push_str(&format!("<{tag}>{}</{tag}>", xml_text(r)));
                }
            }
            s.push_str(r.pick(&["</programme>\n", "</programme>", "</program>", ""]));
        }
    }
    s.push_str("</tv>");
    s.into_bytes()
}

pub fn times(r: &mut Rng) -> Vec<u8> {
    xmltv_time(r).into_bytes()
}

pub fn lines(r: &mut Rng) -> Vec<u8> {
    (0..1 + r.below(8))
        .map(|_| {
            if r.chance(2) {
                format!("{}\t{}", words(r, 2), words(r, 4))
            } else {
                words(r, 6)
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
        .into_bytes()
}

fn url(r: &mut Rng) -> String {
    let scheme = r.pick(&[
        "http://", "https://", "", "/", "//", "file:", "concat:", "data:", "HTTP://", "../",
    ]);
    let host = r.pick(&[
        "host.example.test",
        "[::1]",
        "10.0.0.1:80",
        "",
        "é.test",
        "a@b",
    ]);
    format!("{scheme}{host}/{}?x={}", words(r, 2), nasty(r))
}

pub fn hls(r: &mut Rng) -> Vec<u8> {
    let mut s = url(r);
    s.push_str(r.pick(&["\n#EXTM3U\n", "\n#EXTM3U\r\n", "\n"]));
    for i in 0..count(r) {
        match r.below(8) {
            0 => s.push_str(&format!(
                "#EXT-X-KEY:METHOD=AES-128,URI=\"{}\",IV=0x{i}\n",
                url(r)
            )),
            1 => s.push_str(&format!("#EXT-X-MAP:URI='{}'\n", url(r))),
            2 => s.push_str(&format!(
                "#EXT-X-STREAM-INF:BANDWIDTH={},CODECS=\"a,b\"\n{}\n",
                number(r),
                url(r)
            )),
            3 => s.push_str(&format!(
                "#EXT-X-MEDIA-SEQUENCE:{}\n#EXT-X-DISCONTINUITY-SEQUENCE:{}\n",
                number(r),
                number(r)
            )),
            4 => s.push_str("#EXT-X-DISCONTINUITY\n"),
            5 => s.push_str(&format!(
                "#EXTINF:{},{}\n{}\n",
                number(r),
                words(r, 2),
                url(r)
            )),
            _ => s.push_str(&format!(
                "#EXTINF:{},\nseg_{:05}.ts\n",
                r.pick(&["2.000000", "4.0", "0", "1e9", "NaN", ""]),
                i + r.below(3)
            )),
        }
    }
    if r.chance(2) {
        s.push_str("#EXT-X-ENDLIST\n");
    }
    s.into_bytes()
}

pub fn subtitles(r: &mut Rng) -> Vec<u8> {
    let nl = r.pick(&["\n", "\r\n", "\r"]);
    let mut s = String::from(r.pick(&["", "\u{feff}", "WEBVTT\n\n"]));
    for i in 0..count(r) {
        s.push_str(&format!(
            "{}{nl}{:02}:{:02}:{:02},{:03} {} 00:{:02}:{:02}{}{:03}{nl}{}{nl}{nl}",
            i + 1,
            r.below(30),
            r.below(70),
            r.below(70),
            r.below(1000),
            r.pick(&["-->", "->", "-->-->"]),
            r.below(60),
            r.below(60),
            r.pick(&[",", "."]),
            r.below(1000),
            if r.chance(4) {
                r.pick(&[
                    "www.example.test",
                    "Subtitles by x",
                    "<i>- synced by y",
                    "{\\an8}Hi",
                ])
                .to_string()
            } else {
                words(r, 8)
            }
        ));
    }
    s.into_bytes()
}

pub fn path(r: &mut Rng) -> Vec<u8> {
    let show = words(r, 4);
    let marker = match r.below(9) {
        0 => format!("S{:02}E{:02}", r.below(30), r.below(100)),
        1 => format!(
            "S{:02}E{:02}-E{:02}",
            r.below(30),
            r.below(100),
            r.below(100)
        ),
        2 => format!("{}x{}", r.below(30), r.below(1000)),
        3 => format!("- {}", r.below(2000)),
        4 => format!("({})", r.range(1880, 2110)),
        5 => format!("E{}", number(r)),
        6 => format!("Season {} Episode {}", number(r), number(r)),
        7 => format!("s{}.e{}", r.range(1990, 2030), r.below(999_999)),
        _ => nasty(r),
    };
    let ext = r.pick(&[
        ".mkv", ".mp4", ".avi", "", ".é", ".mkv.mkv", ".jpg", ".m4b", ".flac",
    ]);
    format!(
        "/{}/{show} ({}){}/Season {}/{show}{}{marker}{}{}{ext}",
        r.pick(&["tv", "movies", "Shows", "-i"]),
        r.range(1890, 2110),
        r.pick(&["", " {tvdb-123}", " [tvdbid=99999999999999999999]"]),
        number(r),
        r.pick(&[" ", ".", " - ", ""]),
        r.pick(&[" ", ".", " - ", ""]),
        words(r, 6)
    )
    .into_bytes()
}

pub fn rss(r: &mut Rng) -> Vec<u8> {
    let mut s = String::from(
        "<?xml version=\"1.0\"?><rss xmlns:itunes=\"http://www.itunes.com/dtds/podcast-1.0.dtd\"><channel>",
    );
    s.push_str(&format!(
        "<title>{}</title><image><url>{}</url></image>",
        xml_text(r),
        nasty(r)
    ));
    for _ in 0..count(r) {
        s.push_str("<item>");
        for tag in ["title", "guid", "itunes:duration", "pubDate", "description"] {
            if !r.chance(4) {
                let v = match tag {
                    "itunes:duration" => format!("{}:{}", number(r), number(r)),
                    "pubDate" => "Tue, 10 Jun 2025 04:00:00 +0000".into(),
                    _ => xml_text(r),
                };
                s.push_str(&format!("<{tag}>{v}</{tag}>"));
            }
        }
        s.push_str(&format!(
            "<enclosure url=\"{}\" type=\"audio/mpeg\"/>",
            url(r).replace('"', "")
        ));
        s.push_str(r.pick(&["</item>", "</item>", "</item>", ""]));
    }
    s.push_str("</channel></rss>");
    s.into_bytes()
}

/// Every key any of the JSON parsers looks up; a random object draws from it.
const KEYS: &[&str] = &[
    "attributes",
    "files",
    "file_id",
    "data",
    "download_count",
    "streams",
    "format",
    "chapters",
    "index",
    "codec_type",
    "codec_name",
    "codec_tag_string",
    "duration",
    "bit_rate",
    "tags",
    "language",
    "title",
    "start_time",
    "end_time",
    "disposition",
    "default",
    "forced",
    "attached_pic",
    "side_data_list",
    "side_data_type",
    "color_transfer",
    "profile",
    "height",
    "width",
    "channels",
    "dv_profile",
    "groups",
    "episodes",
    "season_number",
    "episode_number",
    "air_date",
    "name",
    "order",
    "type",
    "id",
    "network",
    "results",
    "overview",
    "popularity",
    "vote_average",
    "vote_count",
    "media_type",
    "crew",
    "job",
    "cast",
    "still_path",
    "poster_path",
    "release_date",
    "first_air_date",
    "logos",
    "images",
    "iso_639_1",
    "file_path",
    "seasons",
    "content",
    "author_details",
    "rating",
    "avatar_path",
    "created_at",
    "author",
    "guid",
    "indexerId",
    "size",
    "qualityWeight",
    "quality",
    "rejected",
    "fullSeason",
    "seasonNumber",
    "mappedSeasonNumber",
    "episodeNumbers",
    "mappedEpisodeNumbers",
    "records",
    "date",
    "eventType",
    "sourceTitle",
    "tmdbId",
    "year",
    "alternateTitles",
    "originalTitle",
    "genres",
    "user_info",
    "server_info",
    "category_id",
    "category_name",
    "stream_id",
    "stream_icon",
    "epg_channel_id",
    "added",
    "num",
    "container_extension",
    "series_id",
    "info",
    "exp_date",
    "max_connections",
    "active_cons",
    "status",
    "last_modified",
    "cover",
    "plot",
    "season",
    "episode_num",
    "username",
    "email",
    "friends",
    "pinId",
    "code",
    "label",
    "expiresInDays",
    "maxUses",
    "role",
    "Ratings",
    "Source",
    "Value",
    "imdbRating",
    "Metascore",
    "stop_reason",
    "input",
    "picks",
    "usage",
    "upload_date",
    "description",
    "keys",
    "kid",
    "kty",
    "n",
    "e",
    "maxContentRating",
    "allowedSections",
    "live",
    "downloads",
    "arr",
    "Guid",
    "ratingKey",
    "channel_stream_id",
    "channel_name",
    "start_utc",
    "stop_utc",
    "external_ids",
    "episode_groups",
    "group_count",
    "episode_count",
    "monitored",
    "qualityProfileId",
    "rootFolderPath",
    "added_at",
];

fn json_string(r: &mut Rng) -> String {
    let s = match r.below(12) {
        0 => nasty(r),
        1 | 2 => number(r),
        3 => r
            .pick(&[
                "movie", "tv", "video", "audio", "subtitle", "tool_use", "Director", "en", "RSA",
            ])
            .into(),
        4 => r
            .pick(&[
                "2026-01-01",
                "2026-10-16T12:30:00.000Z",
                "20260101",
                "2026-1-1",
                "N/A",
            ])
            .into(),
        5 => "\n\"é\\".into(),
        _ => words(r, 4),
    };
    serde_json::Value::String(s).to_string()
}

fn json_value(r: &mut Rng, depth: usize, out: &mut String) {
    match if depth == 0 {
        4 + r.below(6)
    } else {
        r.below(10)
    } {
        0 | 1 => {
            out.push('{');
            for i in 0..r.below(12) {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(&format!("\"{}\":", r.pick(KEYS)));
                json_value(r, depth - 1, out);
            }
            out.push('}');
        }
        2 | 3 => {
            let n = if depth > 1 { r.below(5) } else { count(r) };
            out.push('[');
            for i in 0..n {
                if i > 0 {
                    out.push(',');
                }
                json_value(r, depth - 1, out);
            }
            out.push(']');
        }
        4 => out.push_str(r.pick(&["null", "true", "false"])),
        5 | 6 => {
            let n = number(r);
            let ok = serde_json::from_str::<serde_json::Number>(&n).is_ok();
            out.push_str(if ok { &n } else { "7" });
        }
        _ => out.push_str(&json_string(r)),
    }
}

pub fn json(r: &mut Rng) -> Vec<u8> {
    let mut out = String::new();
    json_value(r, 4, &mut out);
    out.into_bytes()
}

/// A list of like rows, each with a random subset of the same few keys: what
/// sorting and de-duplicating code sees.
pub fn json_rows(r: &mut Rng) -> Vec<u8> {
    let keys: Vec<&str> = (0..3 + r.below(8)).map(|_| r.pick(KEYS)).collect();
    let row = |r: &mut Rng| {
        let fields: Vec<String> = keys
            .iter()
            .chain(&[
                "title",
                "id",
                "size",
                "qualityWeight",
                "popularity",
                "media_type",
            ])
            .filter_map(|k| {
                if r.chance(4) {
                    return None;
                }
                let v = match *k {
                    "id" | "size" | "qualityWeight" | "popularity" => r.below(2000).to_string(),
                    "media_type" => "\"tv\"".into(),
                    _ => {
                        let mut v = String::new();
                        json_value(r, 1, &mut v);
                        v
                    }
                };
                Some(format!("\"{k}\":{v}"))
            })
            .collect();
        format!("{{{}}}", fields.join(","))
    };
    let list = (0..count(r)).map(|_| row(r)).collect::<Vec<_>>().join(",");
    match r.below(3) {
        0 => format!("{{\"results\":[{list}]}}"),
        1 => format!("{{\"streams\":[{list}],\"episodes\":[{list}]}}"),
        _ => format!("[{list}]"),
    }
    .into_bytes()
}

pub fn ffprobe(r: &mut Rng) -> Vec<u8> {
    let mut streams = Vec::new();
    for i in 0..r.below(8) {
        streams.push(format!(
            "{{\"index\":{i},\"codec_type\":\"{}\",\"codec_name\":{},\"codec_tag_string\":{},\"profile\":{},\"height\":{},\"channels\":{},\"color_transfer\":{},\"start_time\":{},\"disposition\":{{\"default\":{},\"forced\":1,\"attached_pic\":{}}},\"tags\":{{\"language\":{},\"title\":{}}},\"side_data_list\":[{{\"side_data_type\":{},\"dv_profile\":{}}}]}}",
            r.pick(&["video", "audio", "subtitle", "data"]),
            json_string(r),
            json_string(r),
            json_string(r),
            r.range(-1, 5000),
            r.range(-1, 40),
            r.pick(&["\"smpte2084\"", "\"arib-std-b67\"", "\"bt709\"", "null"]),
            json_string(r),
            r.below(3),
            r.below(2),
            json_string(r),
            json_string(r),
            r.pick(&["\"DOVI configuration record\"", "\"x\"", "3"]),
            r.below(12)
        ));
    }
    format!(
        "{{\"streams\":[{}],\"chapters\":[{{\"start_time\":{},\"end_time\":{},\"tags\":{{\"title\":{}}}}}],\"format\":{{\"format_name\":{},\"duration\":\"{}\",\"bit_rate\":\"{}\",\"tags\":{{\"TITLE\":{}}}}}}}",
        streams.join(","),
        json_string(r),
        json_string(r),
        json_string(r),
        json_string(r),
        number(r),
        number(r),
        json_string(r)
    )
    .into_bytes()
}

pub fn grant(r: &mut Rng) -> Vec<u8> {
    let track = |r: &mut Rng, i: usize| {
        format!(
            "{{\"index\":{},\"codec\":{},\"channels\":{},\"language\":{},\"title\":{},\"forced\":true}}",
            i + r.below(2),
            r.pick(&[
                "\"eac3\"",
                "\"aac\"",
                "\"subrip\"",
                "\"ass\"",
                "null",
                "\"truehd\""
            ]),
            r.below(9),
            if r.chance(2) {
                "\"eng\"".into()
            } else {
                json_string(r)
            },
            json_string(r)
        )
    };
    let tracks = |r: &mut Rng| {
        let n = r.below(5);
        let l: Vec<String> = (0..n).map(|i| track(r, i)).collect();
        serde_json::Value::String(format!("[{}]", l.join(","))).to_string()
    };
    let file = format!(
        "{{\"path\":{},\"container\":{},\"size_bytes\":{},\"duration_secs\":{},\"video_codec\":\"{}\",\"video_height\":{},\"video_profile\":{},\"video_codec_tag\":\"{}\",\"hdr_format\":{},\"audio_tracks_json\":{},\"subtitle_tracks_json\":{}}}",
        serde_json::Value::String(String::from_utf8_lossy(&path(r)).into_owned()),
        r.pick(&["\"mkv\"", "\"mp4\"", "null", "\"\""]),
        r.next_u64() as i64,
        r.range(-10, 100_000),
        r.pick(&["hevc", "h264", "av1", "vp9", "mpeg4", ""]),
        r.range(-1, 4320),
        r.pick(&["\"High\"", "\"High 10\"", "\"Main 10\"", "null"]),
        r.pick(&["hev1", "hvc1", "avc1", ""]),
        r.pick(&[
            "\"HDR10\"",
            "\"HLG\"",
            "\"Dolby Vision (P5)\"",
            "\"Dolby Vision (P8)\"",
            "null",
            "\"\""
        ]),
        tracks(r),
        tracks(r)
    );
    let flag = |r: &mut Rng| r.pick(&["true", "false"]);
    format!(
        "{{\"file\":{file},\"caps\":{{\"containers\":[\"mp4\"],\"video_codecs\":[\"h264\",\"{}\"],\"max_height\":{},\"hdr\":{},\"max_bitrate\":{},\"audio_codecs\":[\"aac\",\"eac3\"],\"aac_max_channels\":{},\"hls_fmp4_hevc\":{},\"native_hls\":{},\"alt_audio\":{},\"dolby_vision\":{}}},\"media_kind\":{},\"media_id\":{},\"start_secs\":{},\"force_transcode\":{}}}",
        r.pick(&["hevc", "av1", "x"]),
        r.pick(&["null", "0", "-7", "480", "1080", "9223372036854775807"]),
        flag(r),
        r.pick(&["null", "0", "-1", "4000000", "9223372036854775807"]),
        r.range(-1, 9),
        flag(r),
        flag(r),
        flag(r),
        flag(r),
        json_string(r),
        r.next_u64() as i64,
        r.pick(&["0", "7", "3601", "18446744073709551615"]),
        flag(r)
    )
    .into_bytes()
}

pub fn keyframes(r: &mut Rng) -> Vec<u8> {
    let mut s = format!("{}\n", number(r));
    let mut t = 0.0;
    for _ in 0..count(r) * 3 {
        t += r.below(12_000) as f64 / 1000.0;
        let pts = if r.chance(20) {
            number(r)
        } else {
            format!("{t:.6}")
        };
        s.push_str(&format!("{pts},{}\n", r.pick(&["K__", "___", "K_", ""])));
    }
    s.into_bytes()
}

pub fn framecrc(r: &mut Rng) -> Vec<u8> {
    let mut s = String::from("\u{10}\u{20}\u{70}\0#software: Lavf\n");
    for i in 0..2 {
        s.push_str(&format!(
            "#tb {i}: 1/{}\n#media_type {i}: {}\n",
            number(r),
            r.pick(&["video", "audio"])
        ));
    }
    for i in 0..r.below(40) {
        let pts = if r.chance(15) {
            number(r)
        } else {
            (i * 90_000).to_string()
        };
        s.push_str(&format!(
            "{}, {pts}, {pts}, 1, 2304, 0x{i:08x}\n",
            r.below(2)
        ));
    }
    s.into_bytes()
}

pub fn stderr(r: &mut Rng) -> Vec<u8> {
    let mut s = String::from("usr-name\npa.ss*word\n");
    for _ in 0..count(r) {
        s.push_str(&match r.below(7) {
            0 => format!(
                "  Stream #0:0[0x100]: Video: {} (Main), yuv420p, 1920x1080\n",
                r.pick(&["hevc", "h264", "mpeg2video"])
            ),
            1 => format!(
                "Input #0, mpegts, from 'http://h/live/usr-name/pa.ss*word/{}.ts':\n",
                number(r)
            ),
            2 => format!(
                "frame={} fps={} time={}:{}:{} speed={}x\n",
                number(r),
                number(r),
                number(r),
                number(r),
                number(r),
                number(r)
            ),
            3 => format!("[http @ 0x5] HTTP error {} {}\n", number(r), words(r, 2)),
            4 => format!(
                "[hls @ 0x5] Opening 'seg_{:05}.ts' for writing\n",
                r.below(100_000)
            ),
            5 => format!(
                "auto-detected language: {} (p = {})\n",
                r.pick(&["en", "he", "EN", ""]),
                number(r)
            ),
            _ => format!(
                " V....D {} {}\n",
                r.pick(&["libx264", "h264_vaapi", "aac"]),
                words(r, 4)
            ),
        });
    }
    s.into_bytes()
}

pub fn uri(r: &mut Rng) -> Vec<u8> {
    let mut s = String::new();
    for _ in 0..1 + r.below(6) {
        s.push_str(r.pick(&["/", "//", "\\", "/api", ""]));
        s.push_str(&match r.below(6) {
            0 => r.pick(&["..", "%2e%2E", ".", "%2e.", "%5c"]).to_string(),
            1 => format!("%{:02x}", r.below(256)),
            2 => nasty(r),
            3 => number(r),
            _ => r
                .pick(&[
                    "movie",
                    "tt0111161",
                    "dQw4w9WgXcQ",
                    "-dQw4w9WgXc",
                    "seg_00001.ts",
                ])
                .to_string(),
        });
    }
    if r.chance(2) {
        s.push('?');
        for _ in 0..r.below(6) {
            s.push_str(&format!(
                "{}={}&",
                r.pick(&[
                    "t", "u", "id", "q", "category", "from", "to", "limit", "token", "hours"
                ]),
                if r.chance(2) { number(r) } else { nasty(r) }
            ));
        }
    }
    s.into_bytes()
}

pub fn headers(r: &mut Rng) -> Vec<u8> {
    let mut s = String::from_utf8_lossy(&uri(r)).replace('\n', "");
    for _ in 0..r.below(8) {
        let name = r.pick(&[
            "cookie",
            "authorization",
            "origin",
            "host",
            "cf-connecting-ip",
            "true-client-ip",
            "range",
            "x-forwarded-host",
            "x-forwarded-proto",
        ]);
        let value = match r.below(8) {
            0 => format!("eex.session=\"{}\"; other={}", nasty(r), nasty(r)),
            1 => "Bearer ".to_string() + &nasty(r),
            2 => url(r),
            3 => " \t ".into(),
            4 => format!("{}, {}", nasty(r), nasty(r)),
            _ => words(r, 3),
        };
        s.push_str(&format!("\n{name}:{}", value.replace('\n', "")));
    }
    s.into_bytes()
}

pub fn token(r: &mut Rng) -> Vec<u8> {
    use base64::Engine as _;
    let b64 = |s: &[u8]| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(s);
    let parts = [
        b64(r
            .pick(&[
                "{\"alg\":\"dir\",\"enc\":\"A256GCM\",\"kid\":\"v1\"}",
                "{\"alg\":\"none\"}",
                "{}",
                "[1]",
            ])
            .as_bytes()),
        r.pick(&["", "AAAA", "!!"]).to_string(),
        b64(&[7; 12][..r.below(13)]),
        b64(&json(r)),
        b64(&[9; 16][..r.below(17)]),
        b64(&json(r)),
    ];
    let n = 1 + r.below(6);
    parts[..n].join(".").into_bytes()
}

pub fn range(r: &mut Rng) -> Vec<u8> {
    let mut v = (r.next_u64() >> r.below(64)).to_le_bytes().to_vec();
    v.extend_from_slice(
        format!(
            "{}{}-{}{}",
            r.pick(&["bytes=", "bytes =", "items=", "BYTES="]),
            number(r),
            number(r),
            r.pick(&["", ",5-6", " ", "-"])
        )
        .as_bytes(),
    );
    v
}

pub fn plex_xml(r: &mut Rng) -> Vec<u8> {
    let mut s = String::from("<MediaContainer size=\"1\">");
    for _ in 0..count(r) {
        s.push_str(&format!(
            "<{} id=\"{}\" userID=\"{}\" username=\"{}\" title=\"{}\" email=\"{}\" accepted=\"{}\" value=\"x\"{}",
            r.pick(&["User", "SharedServer", "Account", "Setting"]),
            number(r),
            number(r),
            words(r, 2).replace('"', ""),
            xml_text(r).replace('"', ""),
            words(r, 1).replace('"', ""),
            r.below(2),
            r.pick(&["/>", ">", " />", ""])
        ));
    }
    s.push_str("</MediaContainer>");
    s.into_bytes()
}

pub fn http_date(r: &mut Rng) -> Vec<u8> {
    match r.below(5) {
        0 => format!(
            "Tue, {:02} Jun {:04} {:02}:{:02}:{:02} GMT",
            r.below(40),
            r.below(10_000),
            r.below(30),
            r.below(70),
            r.below(70)
        ),
        1 => format!(
            "Tuesday, {:02}-Jun-{:02} 04:00:00 GMT",
            r.below(40),
            r.below(100)
        ),
        2 => format!("Tue Jun {:2} 04:00:00 {:04}", r.below(40), r.below(10_000)),
        3 => format!(
            "{:04}:{:02}:{:02} {:02}:{:02}:{}",
            r.below(3000),
            r.below(20),
            r.below(40),
            r.below(30),
            r.below(70),
            nasty(r)
        ),
        _ => number(r),
    }
    .into_bytes()
}

pub fn tags(r: &mut Rng) -> Vec<u8> {
    let mut s = words(r, 4);
    for _ in 0..r.below(12) {
        s.push('\n');
        match r.below(4) {
            0 => s.push_str(&String::from_utf8_lossy(&http_date(r))),
            _ => s.push_str(&format!(
                "{}={}",
                r.pick(&[
                    "artist", "ALBUM", "title", "track", "date", "year", "disc", "author", "genre"
                ]),
                if r.chance(2) { number(r) } else { words(r, 3) }
            )),
        }
    }
    s.into_bytes()
}

pub fn bytes(r: &mut Rng) -> Vec<u8> {
    let n = r.below(6000);
    let flat = r.chance(3);
    let b = r.next_u64() as u8;
    (0..n)
        .map(|_| if flat { b } else { r.next_u64() as u8 })
        .collect()
}

/// A transport stream: programme tables and picture and sound packets with
/// plausible headers over random contents, now and then cut short.
pub fn transport(r: &mut Rng) -> Vec<u8> {
    let mut out = vec![r.next_u64() as u8];
    for i in 0..r.below(60) {
        let mut p: Vec<u8> = (0..188).map(|_| r.next_u64() as u8).collect();
        let (pid, start): (u16, &[u8]) = match if i < 2 { i } else { r.below(5) } {
            0 => (0, &[0, 0, 0xB0, 13, 0, 1, 0xC1, 0, 0, 0, 1, 0xF0, 0]),
            1 => (
                0x1000,
                &[
                    0, 2, 0xB0, 23, 0, 1, 0xC1, 0, 0, 0xE1, 0, 0xF0, 0, 0x1B, 0xE1, 0, 0xF0, 0,
                    0x0F, 0xE1, 1, 0xF0, 0,
                ],
            ),
            2 => (0x100, &[0, 0, 1, 0xE0, 0, 0, 0x80, 0x80, 5]),
            3 => (0x101, &[0, 0, 1, 0xC0, 0, 0, 0x80, 0xC0, 10]),
            _ => (r.below(0x2000) as u16, &[]),
        };
        p[..4].copy_from_slice(&[0x47, 0x40 | (pid >> 8) as u8, pid as u8, 0x10]);
        p[4..4 + start.len()].copy_from_slice(start);
        // An adaptation field of any length, a table length out of range.
        if r.chance(6) {
            p[3] = 0x30;
        }
        if r.chance(8) {
            p[7] = r.next_u64() as u8;
        }
        if r.chance(20) {
            p.truncate(r.below(188));
        }
        out.extend(p);
    }
    out
}

pub fn text(r: &mut Rng) -> Vec<u8> {
    match r.below(4) {
        0 => nasty(r).into_bytes(),
        1 => number(r).into_bytes(),
        2 => http_date(r),
        _ => words(r, 10).into_bytes(),
    }
}
