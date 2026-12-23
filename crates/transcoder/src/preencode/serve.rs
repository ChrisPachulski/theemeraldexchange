//! Playlist views over a store entry (pure text transforms).
//!
//! An entry holds ffmpeg's own finished playlist for the WHOLE title from 0.
//! A play served from it must look to the player exactly like the live
//! session it replaces, and the two kinds of client see a resumed session
//! differently today:
//!
//! * **Native (AVPlayer)** already gets the full `[0, total]` timeline with
//!   `#EXT-X-START` at the resume point ([`crate::vod_manifest`]).
//!   [`native_view`] is that: the entry's playlist, typed `VOD`, with
//!   `#EXT-X-START` added when the play resumes.
//! * **Web (hls.js)** gets the raw `-ss` session: a timeline that starts at 0
//!   = the resume point (the SPA adds the offset back for display).
//!   [`web_view`] reproduces it without ffmpeg by listing the entry's
//!   segments from the one containing the resume point onward — a file-read
//!   `-ss`. Like the live `-ss` it starts on a segment boundary at or before
//!   the requested offset.
//!
//! Either way the playlist is complete and ends in `#EXT-X-ENDLIST`, so every
//! seek inside it is a file read.

/// One media segment of a playlist: its tags and URI line, verbatim.
struct Segment<'a> {
    start: f64,
    lines: Vec<&'a str>,
}

struct Parsed<'a> {
    header: Vec<&'a str>,
    segments: Vec<Segment<'a>>,
    total: f64,
    ended: bool,
}

/// Tags that belong to the segment that follows them.
fn is_segment_tag(line: &str) -> bool {
    line.starts_with("#EXTINF:")
        || line.starts_with("#EXT-X-DISCONTINUITY")
        || line.starts_with("#EXT-X-BYTERANGE")
        || line.starts_with("#EXT-X-PROGRAM-DATE-TIME")
        || line.starts_with("#EXT-X-KEY")
}

fn parse(text: &str) -> Parsed<'_> {
    let mut header = Vec::new();
    let mut segments = Vec::new();
    let mut current: Vec<&str> = Vec::new();
    let mut current_dur = 0.0f64;
    let mut clock = 0.0f64;
    let mut ended = false;
    let mut in_segments = false;
    for line in text.lines() {
        let t = line.trim();
        if t.is_empty() {
            continue;
        }
        if t == "#EXT-X-ENDLIST" {
            ended = true;
            continue;
        }
        if !in_segments && !is_segment_tag(t) && t.starts_with('#') {
            header.push(t);
            continue;
        }
        in_segments = true;
        if let Some(rest) = t.strip_prefix("#EXTINF:") {
            current_dur = rest
                .split(',')
                .next()
                .and_then(|d| d.trim().parse::<f64>().ok())
                .unwrap_or(0.0);
        }
        current.push(t);
        if !t.starts_with('#') {
            segments.push(Segment {
                start: clock,
                lines: std::mem::take(&mut current),
            });
            clock += current_dur;
            current_dur = 0.0;
        }
    }
    Parsed {
        header,
        segments,
        total: clock,
        ended,
    }
}

/// Index of the segment playback from `secs` starts in: the last one that
/// begins at or before it (the final segment for an offset past the end).
fn segment_at(segments: &[Segment<'_>], secs: f64) -> usize {
    // A hair of slack so 4.0 lands on the segment starting at 3.999999….
    segments
        .iter()
        .rposition(|s| s.start <= secs + 1e-3)
        .unwrap_or(0)
}

fn render(p: &Parsed<'_>, first: usize) -> String {
    let mut out = String::new();
    for line in &p.header {
        if first > 0
            && let Some(n) = line.strip_prefix("#EXT-X-MEDIA-SEQUENCE:")
        {
            let base = n.trim().parse::<u64>().unwrap_or(0);
            out.push_str(&format!("#EXT-X-MEDIA-SEQUENCE:{}\n", base + first as u64));
            continue;
        }
        out.push_str(line);
        out.push('\n');
    }
    for seg in &p.segments[first.min(p.segments.len())..] {
        for line in &seg.lines {
            out.push_str(line);
            out.push('\n');
        }
    }
    if p.ended {
        out.push_str("#EXT-X-ENDLIST\n");
    }
    out
}

/// The playlist a web (hls.js) client gets: verbatim from the start, or from
/// the segment containing `resume_secs` onward.
pub(crate) fn web_view(playlist: &str, resume_secs: u64) -> String {
    if resume_secs == 0 {
        return playlist.to_string();
    }
    let p = parse(playlist);
    if p.segments.is_empty() {
        return playlist.to_string();
    }
    let first = segment_at(&p.segments, resume_secs as f64);
    render(&p, first)
}

/// Title time (seconds) at which [`web_view`] of `playlist` begins.
pub(crate) fn web_view_start_secs(playlist: &str, resume_secs: u64) -> f64 {
    if resume_secs == 0 {
        return 0.0;
    }
    let p = parse(playlist);
    if p.segments.is_empty() {
        return 0.0;
    }
    p.segments[segment_at(&p.segments, resume_secs as f64)].start
}

/// A rendition playlist (alternate audio) cut to line up with a video view
/// that begins at `start_secs` of title time.
pub(crate) fn rendition_view(playlist: &str, start_secs: f64) -> String {
    if start_secs <= 0.0 {
        return playlist.to_string();
    }
    let p = parse(playlist);
    if p.segments.is_empty() {
        return playlist.to_string();
    }
    let first = segment_at(&p.segments, start_secs);
    render(&p, first)
}

/// The playlist a native (AVPlayer) client gets: the whole title as `VOD`,
/// positioned at `resume_secs` with `#EXT-X-START`.
pub(crate) fn native_view(playlist: &str, resume_secs: u64) -> String {
    let p = parse(playlist);
    let mut out = String::with_capacity(playlist.len() + 48);
    let start_tag = (resume_secs > 0 && p.total > 0.0).then(|| {
        let off = (resume_secs as f64).min((p.total - 0.001).max(0.0));
        format!("#EXT-X-START:TIME-OFFSET={off:.6}\n")
    });
    let mut start_written = start_tag.is_none();
    let mut typed = false;
    for line in &p.header {
        if line.starts_with("#EXT-X-PLAYLIST-TYPE:") {
            out.push_str("#EXT-X-PLAYLIST-TYPE:VOD\n");
            typed = true;
        } else if line.starts_with("#EXT-X-START:") {
            continue; // ours replaces any the encoder wrote
        } else {
            out.push_str(line);
            out.push('\n');
        }
        // Directly after the type tag, where `vod_manifest::synthesize` puts it.
        if typed
            && !start_written
            && let Some(tag) = &start_tag
        {
            out.push_str(tag);
            start_written = true;
        }
    }
    if !typed {
        out.push_str("#EXT-X-PLAYLIST-TYPE:VOD\n");
    }
    if !start_written && let Some(tag) = &start_tag {
        out.push_str(tag);
    }
    for seg in &p.segments {
        for line in &seg.lines {
            out.push_str(line);
            out.push('\n');
        }
    }
    if p.ended {
        out.push_str("#EXT-X-ENDLIST\n");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ts_playlist() -> String {
        let mut m = String::from(
            "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:0\n#EXT-X-PLAYLIST-TYPE:EVENT\n",
        );
        for i in 0..5 {
            m.push_str(&format!("#EXTINF:2.000000,\nseg_{i:05}.ts\n"));
        }
        m.push_str("#EXT-X-ENDLIST\n");
        m
    }

    fn fmp4_ragged() -> String {
        // A copy-remux: segments cut at the source's own keyframes.
        "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:7\n#EXT-X-MEDIA-SEQUENCE:0\n#EXT-X-PLAYLIST-TYPE:EVENT\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:6.500000,\nseg_00000.m4s\n#EXTINF:3.250000,\nseg_00001.m4s\n#EXTINF:5.000000,\nseg_00002.m4s\n#EXT-X-ENDLIST\n".to_string()
    }

    #[test]
    fn web_view_from_zero_is_the_playlist_verbatim() {
        assert_eq!(web_view(&ts_playlist(), 0), ts_playlist());
    }

    #[test]
    fn web_view_resumes_on_the_segment_containing_the_offset() {
        // 5 s falls in seg 2 ([4, 6)): the timeline now starts there, like a
        // live `-ss` session quantized down to the segment grid.
        let v = web_view(&ts_playlist(), 5);
        assert!(v.contains("#EXT-X-MEDIA-SEQUENCE:2\n"), "{v}");
        assert!(!v.contains("seg_00000.ts") && !v.contains("seg_00001.ts"));
        assert!(v.contains("#EXTINF:2.000000,\nseg_00002.ts\n"));
        assert!(v.contains("seg_00004.ts"));
        assert!(v.trim_end().ends_with("#EXT-X-ENDLIST"));
        assert_eq!(v.matches("#EXTINF").count(), 3);
        assert_eq!(web_view_start_secs(&ts_playlist(), 5), 4.0);
        // An exact boundary starts on that segment.
        assert_eq!(web_view_start_secs(&ts_playlist(), 4), 4.0);
        // Past the end: the last segment, never an empty playlist.
        let end = web_view(&ts_playlist(), 999);
        assert_eq!(end.matches("#EXTINF").count(), 1);
        assert!(end.contains("seg_00004.ts"));
    }

    #[test]
    fn web_view_keeps_the_fmp4_init_map_and_ragged_durations() {
        let v = web_view(&fmp4_ragged(), 8);
        assert!(v.contains("#EXT-X-MAP:URI=\"init.mp4\"\n"));
        assert!(v.contains("#EXT-X-MEDIA-SEQUENCE:1\n"));
        assert!(!v.contains("seg_00000.m4s"));
        assert!(v.contains("#EXTINF:3.250000,\nseg_00001.m4s\n"));
        assert_eq!(web_view_start_secs(&fmp4_ragged(), 8), 6.5);
    }

    #[test]
    fn rendition_view_lines_up_with_the_video_view() {
        let audio = "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:0\n#EXT-X-PLAYLIST-TYPE:VOD\n#EXTINF:2.005333,\naudio_1_00000.ts\n#EXTINF:1.984000,\naudio_1_00001.ts\n#EXTINF:2.005333,\naudio_1_00002.ts\n#EXT-X-ENDLIST\n";
        assert_eq!(rendition_view(audio, 0.0), audio);
        let v = rendition_view(audio, 4.0);
        // Audio seg 2 starts at 3.989 <= 4.0: the view starts there.
        assert!(v.contains("#EXT-X-MEDIA-SEQUENCE:2\n"), "{v}");
        assert_eq!(v.matches("#EXTINF").count(), 1);
        assert!(v.contains("audio_1_00002.ts"));
    }

    #[test]
    fn native_view_is_the_whole_title_as_vod() {
        let v = native_view(&ts_playlist(), 0);
        assert!(v.contains("#EXT-X-PLAYLIST-TYPE:VOD\n"));
        assert!(!v.contains("EVENT"));
        assert!(!v.contains("#EXT-X-START"));
        assert_eq!(v.matches("#EXTINF").count(), 5);
        assert!(v.contains("#EXT-X-MEDIA-SEQUENCE:0\n"));
        assert!(v.trim_end().ends_with("#EXT-X-ENDLIST"));
    }

    #[test]
    fn native_view_resumes_with_ext_x_start_over_the_full_timeline() {
        let v = native_view(&ts_playlist(), 5);
        assert!(
            v.contains("#EXT-X-PLAYLIST-TYPE:VOD\n#EXT-X-START:TIME-OFFSET=5.000000\n"),
            "{v}"
        );
        // Every segment is still listed: a scrub back is a file read.
        assert_eq!(v.matches("#EXTINF").count(), 5);
        assert!(v.contains("seg_00000.ts"));
        // Clamped just inside the title.
        let end = native_view(&ts_playlist(), 999);
        assert!(end.contains("#EXT-X-START:TIME-OFFSET=9.999000\n"), "{end}");
        // fMP4 keeps its map.
        assert!(native_view(&fmp4_ragged(), 3).contains("#EXT-X-MAP:URI=\"init.mp4\"\n"));
    }
}
