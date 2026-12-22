//! Minimal WebVTT reading and writing for prepared subtitle tracks.
//!
//! ffmpeg's `webvtt` muxer is the producer for embedded and external tracks, so
//! the parser accepts what it emits (plus hand-written files): optional cue
//! identifiers, `mm:ss.mmm` or `hh:mm:ss.mmm` timestamps, cue settings after the
//! end time, and NOTE / STYLE / REGION blocks, which are skipped.

use super::Cue;

/// Parse a timestamp (`01:02:03.456`, `02:03.456`, comma accepted as the
/// millisecond separator so SubRip times parse too).
pub fn parse_timestamp(s: &str) -> Option<u64> {
    let s = s.trim();
    let (clock, millis) = match s.rsplit_once(['.', ',']) {
        Some((c, m)) => (c, m),
        None => (s, "0"),
    };
    if millis.is_empty() || millis.len() > 3 || !millis.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let mut ms: u64 = millis.parse().ok()?;
    for _ in millis.len()..3 {
        ms *= 10;
    }
    let parts: Vec<&str> = clock.split(':').collect();
    if !(2..=3).contains(&parts.len()) {
        return None;
    }
    let mut secs: u64 = 0;
    for p in &parts {
        if p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        secs = secs.checked_mul(60)?.checked_add(p.parse().ok()?)?;
    }
    secs.checked_mul(1000)?.checked_add(ms)
}

/// Format milliseconds as `hh:mm:ss.mmm`.
pub fn format_timestamp(ms: u64) -> String {
    let (h, rem) = (ms / 3_600_000, ms % 3_600_000);
    let (m, rem) = (rem / 60_000, rem % 60_000);
    format!("{h:02}:{m:02}:{:02}.{:03}", rem / 1000, rem % 1000)
}

/// Parse a WebVTT document into cues, in file order. Malformed blocks are
/// skipped rather than failing the whole track.
pub fn parse(doc: &str) -> Vec<Cue> {
    let doc = doc
        .trim_start_matches('\u{feff}')
        .replace("\r\n", "\n")
        .replace('\r', "\n");
    let mut cues = Vec::new();
    for block in doc.split("\n\n") {
        let mut lines = block.lines().skip_while(|l| l.trim().is_empty());
        let Some(mut first) = lines.next() else {
            continue;
        };
        if !first.contains("-->") {
            // Cue identifier, or a header / NOTE / STYLE block.
            match lines.next() {
                Some(l) if l.contains("-->") => first = l,
                _ => continue,
            }
        }
        let Some((start, rest)) = first.split_once("-->") else {
            continue;
        };
        let end = rest.split_whitespace().next().unwrap_or("");
        let (Some(start_ms), Some(end_ms)) = (parse_timestamp(start), parse_timestamp(end)) else {
            continue;
        };
        let text = lines.collect::<Vec<_>>().join("\n");
        if end_ms > start_ms && !text.trim().is_empty() {
            cues.push(Cue {
                start_ms,
                end_ms,
                text,
            });
        }
    }
    cues
}

/// Serialize cues as a WebVTT document.
pub fn write(cues: &[Cue]) -> String {
    let mut out = String::from("WEBVTT\n");
    for c in cues {
        out.push('\n');
        out.push_str(&format_timestamp(c.start_ms));
        out.push_str(" --> ");
        out.push_str(&format_timestamp(c.end_ms));
        out.push('\n');
        // A blank line would end the cue early; "-->" inside text is illegal.
        for line in c.text.lines().filter(|l| !l.trim().is_empty()) {
            out.push_str(&line.replace("-->", "->"));
            out.push('\n');
        }
    }
    out
}

/// Re-time cues as `new = old * scale - offset_ms`, dropping any cue that ends
/// at or before zero and clamping a start that would go negative.
pub fn retime(cues: &[Cue], offset_ms: i64, scale: f64) -> Vec<Cue> {
    let map = |t: u64| (t as f64 * scale).round() as i64 - offset_ms;
    cues.iter()
        .filter_map(|c| {
            let (s, e) = (map(c.start_ms), map(c.end_ms));
            (e > 0 && e > s).then(|| Cue {
                start_ms: s.max(0) as u64,
                end_ms: e as u64,
                text: c.text.clone(),
            })
        })
        .collect()
}

/// Cue text with WebVTT / SSA markup removed, for comparison and language checks.
pub fn plain_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut depth = 0usize;
    for ch in text.chars() {
        match ch {
            '<' => depth += 1,
            '>' if depth > 0 => depth -= 1,
            _ if depth == 0 => out.push(ch),
            _ => {}
        }
    }
    out.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&nbsp;", " ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timestamps_round_trip_and_reject_garbage() {
        assert_eq!(parse_timestamp("00:01.000"), Some(1000));
        assert_eq!(parse_timestamp("01:02:03.456"), Some(3_723_456));
        assert_eq!(parse_timestamp("00:00:01,5"), Some(1500));
        assert_eq!(parse_timestamp("1.000"), None);
        assert_eq!(parse_timestamp("aa:bb.ccc"), None);
        assert_eq!(format_timestamp(3_723_456), "01:02:03.456");
        assert_eq!(
            parse_timestamp(&format_timestamp(86_399_999)),
            Some(86_399_999)
        );
    }

    #[test]
    fn parses_ffmpeg_output_with_identifiers_settings_and_notes() {
        let doc = "WEBVTT\n\nNOTE made by ffmpeg\n\n1\n00:01.000 --> 00:02.500 line:90%\nHello\nthere\n\n00:00:03.000 --> 00:00:04.000\n<i>Bye</i>\n\nbroken --> block\nx\n";
        let cues = parse(doc);
        assert_eq!(cues.len(), 2);
        assert_eq!(
            cues[0],
            Cue {
                start_ms: 1000,
                end_ms: 2500,
                text: "Hello\nthere".into()
            }
        );
        assert_eq!(plain_text(&cues[1].text), "Bye");
        assert_eq!(parse(&write(&cues)), cues);
    }

    #[test]
    fn retime_shifts_scales_and_drops_cues_before_zero() {
        let cues = vec![
            Cue {
                start_ms: 500,
                end_ms: 1500,
                text: "a".into(),
            },
            Cue {
                start_ms: 2500,
                end_ms: 4000,
                text: "b".into(),
            },
            Cue {
                start_ms: 10_000,
                end_ms: 11_000,
                text: "c".into(),
            },
        ];
        let out = retime(&cues, 2000, 1.0);
        assert_eq!(out.len(), 2);
        assert_eq!((out[0].start_ms, out[0].end_ms), (500, 2000));
        assert_eq!((out[1].start_ms, out[1].end_ms), (8000, 9000));
        let scaled = retime(&cues[2..], 0, 25.0 / 23.976);
        assert_eq!(scaled[0].start_ms, 10_427);
    }
}
