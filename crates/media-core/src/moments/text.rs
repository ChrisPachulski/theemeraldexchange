//! Subtitle text to spoken lines: SRT, WebVTT and ASS/SSA in, one [`Line`]
//! per cue out, with markup, speaker labels, sound descriptions, music notes
//! and uploaders' adverts gone.

use std::sync::LazyLock;

use regex::Regex;

use crate::subtitles::{AD_EDGE, is_ad};

/// One cue's spoken words and when they are on screen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Line {
    pub start_ms: u32,
    pub end_ms: u32,
    pub text: String,
}

/// More cues than any film holds; past it the file is not dialogue.
const MAX_LINES: usize = 20_000;

/// The bytes of a sidecar as text: UTF-8 or UTF-16 by their mark, UTF-8 when
/// valid, else Windows-1252, which old subtitle files are written in.
pub fn decode(bytes: &[u8]) -> String {
    let utf16 = |rest: &[u8], unit: fn([u8; 2]) -> u16| {
        let units: Vec<u16> = rest.chunks_exact(2).map(|c| unit([c[0], c[1]])).collect();
        String::from_utf16_lossy(&units)
    };
    match bytes {
        [0xEF, 0xBB, 0xBF, rest @ ..] => String::from_utf8_lossy(rest).into_owned(),
        [0xFF, 0xFE, rest @ ..] => utf16(rest, u16::from_le_bytes),
        [0xFE, 0xFF, rest @ ..] => utf16(rest, u16::from_be_bytes),
        _ => match std::str::from_utf8(bytes) {
            Ok(s) => s.to_string(),
            Err(_) => bytes
                .iter()
                .map(|&b| match b {
                    0x85 => '\u{2026}',
                    0x91 | 0x92 => '\'',
                    0x93 | 0x94 => '"',
                    0x96 | 0x97 => '-',
                    _ => b as char,
                })
                .collect(),
        },
    }
}

/// Every spoken line of a subtitle document, in time order.
pub fn parse(raw: &str) -> Vec<Line> {
    let raw = raw.replace('\r', "");
    let mut cues = if raw.contains("[Script Info]") || raw.contains("\nDialogue:") {
        ass_cues(&raw)
    } else {
        timed_cues(&raw)
    };
    cues.truncate(MAX_LINES);
    let total = cues.len();
    let mut out: Vec<Line> = Vec::with_capacity(total);
    for (i, (start_ms, end_ms, text)) in cues.into_iter().enumerate() {
        if is_ad(&text, i < AD_EDGE || i + AD_EDGE >= total) {
            continue;
        }
        let text = clean(&text);
        if text.is_empty() {
            continue;
        }
        // Layered ASS and some converters repeat a cue on top of itself.
        if let Some(last) = out.last_mut()
            && last.text == text
            && start_ms <= last.end_ms
        {
            last.end_ms = last.end_ms.max(end_ms);
            continue;
        }
        out.push(Line {
            start_ms,
            end_ms: end_ms.max(start_ms),
            text,
        });
    }
    out
}

type Cue = (u32, u32, String);

/// SRT and WebVTT: a `-->` line opens a cue, a blank line closes it.
fn timed_cues(raw: &str) -> Vec<Cue> {
    let mut cues: Vec<Cue> = Vec::new();
    let mut open = false;
    for line in raw.lines() {
        let line = line.trim();
        if let Some((from, to)) = line.split_once("-->") {
            // A file without blank lines leaves this cue's number on the last.
            if open && let Some((_, _, text)) = cues.last_mut() {
                let body = text.trim_end();
                let cut = body.rfind('\n').map_or(0, |i| i + 1);
                if !body[cut..].is_empty() && body[cut..].bytes().all(|b| b.is_ascii_digit()) {
                    text.truncate(cut);
                }
            }
            let end = to.split_whitespace().next().unwrap_or("");
            open = match (clock(from), clock(end)) {
                (Some(a), Some(b)) => {
                    cues.push((a, b, String::new()));
                    true
                }
                _ => false,
            };
        } else if line.is_empty() {
            open = false;
        } else if open && let Some((_, _, text)) = cues.last_mut() {
            text.push_str(line);
            text.push('\n');
        }
    }
    cues.sort_by_key(|c| c.0);
    cues
}

/// ASS/SSA events, without signs, songs and drawings.
fn ass_cues(raw: &str) -> Vec<Cue> {
    let mut at = AssColumns::default();
    let mut cues = Vec::new();
    for line in raw.lines() {
        if let Some(format) = line.strip_prefix("Format:") {
            // [V4+ Styles] has a Format line too; only the events' has Text.
            at = AssColumns::read(format).unwrap_or(at);
        } else if let Some(event) = line.strip_prefix("Dialogue:") {
            let f: Vec<&str> = event.trim_start().splitn(at.count, ',').collect();
            let (Some(from), Some(to), Some(style), Some(text)) = (
                f.get(at.start),
                f.get(at.end),
                f.get(at.style),
                f.get(at.text),
            ) else {
                continue;
            };
            let (Some(from), Some(to)) = (clock(from), clock(to)) else {
                continue;
            };
            if !not_dialogue(style) && !ASS_DRAWING.is_match(text) {
                cues.push((from, to, text.replace("\\N", "\n").replace("\\n", "\n")));
            }
        }
    }
    cues.sort_by_key(|c| c.0);
    cues
}

#[derive(Clone, Copy)]
struct AssColumns {
    count: usize,
    start: usize,
    end: usize,
    style: usize,
    text: usize,
}

impl Default for AssColumns {
    fn default() -> Self {
        AssColumns {
            count: 10,
            start: 1,
            end: 2,
            style: 3,
            text: 9,
        }
    }
}

impl AssColumns {
    fn read(format: &str) -> Option<Self> {
        let names: Vec<&str> = format.split(',').map(str::trim).collect();
        let at = |name: &str| names.iter().position(|n| n.eq_ignore_ascii_case(name));
        Some(AssColumns {
            count: names.len(),
            start: at("Start")?,
            end: at("End")?,
            style: at("Style")?,
            text: at("Text")?,
        })
    }
}

/// Style names typesetters use for on-screen signs and song lyrics.
fn not_dialogue(style: &str) -> bool {
    style
        .to_lowercase()
        .split(|c: char| !c.is_alphabetic())
        .any(|w| {
            matches!(
                w,
                "sign"
                    | "signs"
                    | "op"
                    | "ed"
                    | "opening"
                    | "ending"
                    | "song"
                    | "songs"
                    | "lyrics"
                    | "karaoke"
                    | "kara"
                    | "credit"
                    | "credits"
                    | "title"
                    | "titles"
            )
        })
}

/// `H:MM:SS,mmm`, `MM:SS.mmm` or `H:MM:SS.cc` in milliseconds.
fn clock(s: &str) -> Option<u32> {
    let s = s.trim().replace(',', ".");
    let (hms, frac) = s.split_once('.').unwrap_or((&s, "0"));
    let mut secs: u32 = 0;
    for part in hms.split(':') {
        secs = secs
            .checked_mul(60)?
            .checked_add(part.trim().parse().ok()?)?;
    }
    let digits: String = frac
        .chars()
        .take_while(char::is_ascii_digit)
        .take(3)
        .collect();
    let ms: u32 = format!("{digits:0<3}").parse().ok()?;
    secs.checked_mul(1000)?.checked_add(ms)
}

static ASS_DRAWING: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\{[^}]*\\p[1-9]").unwrap());
static MARKUP: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"<[^<>]*>|\{[^{}]*\}").unwrap());
/// [door slams], (sighs): what the hearing-impaired track adds.
static SOUNDS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\[[^\[\]]*\]|\([^()]*\)").unwrap());
/// `MAN #2:` or `DR. JONES:` opening a line. Capitals only, so that
/// "Remember: ..." stays.
static SPEAKER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^[\s\-\u{2010}-\u{2015}>]*(?:\p{Lu}[\p{Lu}\d .'#&-]{1,30}:\s*)?").unwrap()
});

fn clean(cue: &str) -> String {
    let text = MARKUP.replace_all(cue, "");
    // Across the cue's own line break too.
    let text = SOUNDS.replace_all(&text, " ");
    let text = text
        .replace("&nbsp;", " ")
        .replace("\\h", " ")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&amp;", "&");
    let mut out = String::with_capacity(text.len());
    for line in text.lines() {
        let line = SPEAKER.replace(line, "");
        for word in line.split_whitespace() {
            let word = word.trim_matches(|c| matches!(c, '\u{2669}'..='\u{266F}' | '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{FEFF}'));
            if word.is_empty() || word == "#" {
                continue;
            }
            if !out.is_empty() {
                out.push(' ');
            }
            out.push_str(word);
        }
    }
    if out.chars().any(char::is_alphanumeric) {
        out
    } else {
        String::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texts(raw: &str) -> Vec<String> {
        parse(raw).into_iter().map(|l| l.text).collect()
    }

    #[test]
    fn srt_cues_become_clean_timed_lines() {
        let srt = "1\r\n00:01:02,500 --> 00:01:04,000\r\n<i>You're a fool</i>\r\nfor traveling alone.\r\n\r\n\
                   2\r\n01:00:00,000 --> 01:00:01,250\r\n{\\an8}- MAN #2: Tea &amp; cake?\r\n- No.\r\n";
        assert_eq!(
            parse(srt),
            [
                Line {
                    start_ms: 62_500,
                    end_ms: 64_000,
                    text: "You're a fool for traveling alone.".into()
                },
                Line {
                    start_ms: 3_600_000,
                    end_ms: 3_601_250,
                    text: "Tea & cake? No.".into()
                },
            ]
        );
    }

    #[test]
    fn webvtt_headers_notes_settings_and_short_clocks_are_read() {
        let vtt = "WEBVTT\n\nNOTE made by hand\n\nintro\n00:05.250 --> 00:07.000 align:start position:0%\n\
                   <v Roger>Where are we?\n";
        assert_eq!(
            parse(vtt),
            [Line {
                start_ms: 5_250,
                end_ms: 7_000,
                text: "Where are we?".into()
            }]
        );
    }

    #[test]
    fn ass_keeps_dialogue_and_drops_signs_songs_and_drawings() {
        let ass = "[Script Info]\nTitle: x\n[V4+ Styles]\nFormat: Name, Fontname\nStyle: Default,Arial\n[Events]\n\
            Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
            Dialogue: 0,0:00:09.00,0:00:10.00,Default,,0,0,0,,Second, with a comma\n\
            Dialogue: 0,0:00:01.50,0:00:03.00,Default,,0,0,0,,{\\i1}First{\\i0}\\Nline\n\
            Dialogue: 1,0:00:01.50,0:00:03.50,Default,,0,0,0,,{\\blur3}First\\Nline\n\
            Dialogue: 0,0:00:04.00,0:00:05.00,Signs - Main,,0,0,0,,EXIT\n\
            Dialogue: 0,0:00:04.00,0:00:05.00,ED2,,0,0,0,,la la\n\
            Dialogue: 0,0:00:06.00,0:00:07.00,Default,,0,0,0,,{\\an7\\p1}m 0 0 l 100 0\n";
        assert_eq!(
            parse(ass),
            [
                Line {
                    start_ms: 1_500,
                    end_ms: 3_500,
                    text: "First line".into()
                },
                Line {
                    start_ms: 9_000,
                    end_ms: 10_000,
                    text: "Second, with a comma".into()
                },
            ]
        );
    }

    #[test]
    fn sounds_music_labels_and_adverts_go_but_words_with_colons_stay() {
        let cue = |n: u32, t: &str| format!("{n}\n00:00:{n:02},000 --> 00:00:{n:02},900\n{t}\n\n");
        let raw = [
            "[DOOR\nSLAMS]",
            "(sighs) Fine.",
            "\u{266A} \u{266A}",
            "\u{266A} Happy days \u{266A}",
            "Remember: no lights.",
            "DR. JONES: Run!",
            ">> JANE: Now.",
            "Subtitles by someone",
            "...",
        ];
        let srt: String = raw.iter().zip(1..).map(|(t, n)| cue(n, t)).collect();
        assert_eq!(
            texts(&srt),
            [
                "Fine.",
                "Happy days",
                "Remember: no lights.",
                "Run!",
                "Now."
            ]
        );
    }

    #[test]
    fn a_file_without_blank_lines_keeps_cue_numbers_out_of_the_words() {
        let srt = "1\n00:00:01,000 --> 00:00:02,000\nOne\n2\n00:00:03,000 --> 00:00:04,000\nTwo\n";
        assert_eq!(texts(srt), ["One", "Two"]);
    }

    #[test]
    fn old_encodings_are_read() {
        assert_eq!(decode(b"caf\xe9 \x93hi\x94"), "caf\u{e9} \"hi\"");
        assert_eq!(decode(&[0xFF, 0xFE, b'h', 0, b'i', 0]), "hi");
        assert_eq!(decode("\u{FEFF}na\u{ef}ve".as_bytes()), "na\u{ef}ve");
    }

    #[test]
    fn rubbish_gives_no_lines() {
        assert!(parse("").is_empty());
        assert!(parse("a --> b\nwords\n").is_empty());
        assert!(parse("99999999:00:00,000 --> 1\nwords\n").is_empty());
    }
}
