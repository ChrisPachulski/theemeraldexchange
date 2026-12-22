//! The checks a description must pass before anyone hears it.

use std::collections::HashSet;

use serde::Serialize;

use crate::script::{Name, Script, word_count};
use crate::timing::{Span, word_budget};

/// One thing wrong with one line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Violation {
    pub line: u32,
    pub kind: Kind,
    pub detail: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    /// The voice is heard while someone in the film speaks.
    SpeechOverlap,
    /// Two described lines are heard at once.
    LineOverlap,
    /// The voice runs past the end of the film.
    PastEnd,
    /// No proving frame recorded.
    NoFrame,
    /// The proving frame is more than the allowed distance from the line.
    FrameFarAway,
    /// A name the film never gives.
    UnknownName,
    /// A name used before the film gives it.
    NameTooEarly,
    /// Not voiced yet, and too many words for the silence before the next speech.
    TooLong,
    /// Empty text.
    Empty,
}

/// Limits for [`check`].
#[derive(Debug, Clone, Copy)]
pub struct Rules {
    /// How far the proving frame may sit from the line's own time span.
    pub frame_window_ms: u64,
    /// Pace used to estimate a line that has no voiced clip yet.
    pub voice_wpm: u32,
}

impl Default for Rules {
    fn default() -> Self {
        Rules {
            frame_window_ms: 8_000,
            voice_wpm: 165,
        }
    }
}

/// Words that start sentences without being names.
const OPENERS: &[&str] = &[
    "a",
    "an",
    "the",
    "he",
    "she",
    "it",
    "they",
    "his",
    "her",
    "its",
    "their",
    "in",
    "on",
    "at",
    "as",
    "by",
    "from",
    "with",
    "into",
    "inside",
    "outside",
    "above",
    "below",
    "behind",
    "beyond",
    "before",
    "after",
    "now",
    "then",
    "later",
    "night",
    "day",
    "dawn",
    "dusk",
    "morning",
    "evening",
    "one",
    "two",
    "three",
    "both",
    "all",
    "some",
    "another",
    "others",
    "each",
    "this",
    "that",
    "these",
    "those",
    "there",
    "here",
    "up",
    "down",
    "back",
    "still",
    "suddenly",
    "slowly",
    "nearby",
    "far",
    "close",
    "over",
    "under",
    "across",
    "through",
    "along",
    "around",
    "against",
    "between",
    "beside",
    "past",
    "toward",
    "towards",
    "while",
    "when",
    "where",
    "years",
    "title",
    "titles",
    "credits",
    "text",
    "words",
    "white",
    "black",
    "no",
    "not",
    "nothing",
    "someone",
    "something",
    "alone",
    "together",
    "again",
    "once",
    "out",
    "off",
    "away",
    "ahead",
];

/// Capitalised words in `text` that read as names.
///
/// Any capitalised word inside a sentence is a candidate. A sentence's first
/// word is a candidate unless it is a common opener or `lowercase_seen` holds
/// it (the same word written in lower case elsewhere in the script). The rule
/// leans towards flagging: a false flag costs a rewrite, a missed wrong name
/// reaches a listener.
pub fn name_candidates(text: &str, lowercase_seen: &HashSet<String>) -> Vec<String> {
    let mut out = Vec::new();
    let mut sentence_start = true;
    for raw in text.split_whitespace() {
        let word: String = raw
            .trim_matches(|c: char| !c.is_alphanumeric())
            .trim_end_matches("'s")
            .trim_end_matches("’s")
            .to_string();
        let ends_sentence = raw.ends_with(['.', '!', '?', ':']) || raw.ends_with(".\"");
        if let Some(first) = word.chars().next() {
            if first.is_uppercase() && word != "I" {
                let lower = word.to_lowercase();
                let common = OPENERS.contains(&lower.as_str()) || lowercase_seen.contains(&lower);
                if !(sentence_start && common) {
                    out.push(word);
                }
            }
            sentence_start = false;
        }
        if ends_sentence {
            sentence_start = true;
        }
    }
    out
}

/// Every lower-case word in the script, for [`name_candidates`].
pub fn lowercase_words(script: &Script) -> HashSet<String> {
    let mut seen = HashSet::new();
    for l in &script.lines {
        for raw in l.text.split_whitespace() {
            let w = raw.trim_matches(|c: char| !c.is_alphanumeric());
            if w.chars().next().is_some_and(char::is_lowercase) {
                seen.insert(w.to_string());
            }
        }
    }
    seen
}

/// When a line's voice is heard: measured clip length when voiced, else an
/// estimate from the word count.
pub fn voiced_span(start_ms: u64, text: &str, audio_ms: Option<u64>, wpm: u32) -> Span {
    let len = audio_ms.unwrap_or_else(|| word_count(text) as u64 * 60_000 / wpm.max(1) as u64);
    Span {
        start_ms,
        end_ms: start_ms + len,
    }
}

/// Check every line. `speech` must be sorted and merged.
pub fn check(
    script: &Script,
    speech: &[Span],
    duration_ms: u64,
    names: &[Name],
    rules: Rules,
) -> Vec<Violation> {
    let mut out = Vec::new();
    let lower = lowercase_words(script);
    let mut prev: Option<(u32, Span)> = None;
    let mut lines: Vec<_> = script.lines.iter().collect();
    lines.sort_by_key(|l| l.start_ms);
    for l in lines {
        let mut bad = |kind, detail: String| {
            out.push(Violation {
                line: l.id,
                kind,
                detail,
            })
        };
        if l.text.trim().is_empty() {
            bad(Kind::Empty, String::new());
            continue;
        }
        let span = voiced_span(l.start_ms, &l.text, l.audio_ms, rules.voice_wpm);
        for s in speech {
            let over = s.overlap_ms(&span);
            if over > 0 {
                bad(
                    Kind::SpeechOverlap,
                    format!("{over} ms over speech at {}..{}", s.start_ms, s.end_ms),
                );
            }
        }
        if span.end_ms > duration_ms {
            bad(
                Kind::PastEnd,
                format!("ends {} ms after the film", span.end_ms - duration_ms),
            );
        }
        if let Some((pid, p)) = prev {
            let over = p.overlap_ms(&span);
            if over > 0 {
                bad(Kind::LineOverlap, format!("{over} ms over line {pid}"));
            }
        }
        if l.audio_ms.is_none() {
            let next_speech = speech
                .iter()
                .find(|s| s.end_ms > l.start_ms)
                .map_or(duration_ms, |s| s.start_ms);
            let room = next_speech.saturating_sub(l.start_ms);
            let budget = word_budget(room, rules.voice_wpm);
            if word_count(&l.text) > budget {
                bad(
                    Kind::TooLong,
                    format!("{} words, room for {budget}", word_count(&l.text)),
                );
            }
        }
        match l.frame_ms {
            None => bad(Kind::NoFrame, String::new()),
            Some(f) => {
                let lo = span.start_ms.saturating_sub(rules.frame_window_ms);
                let hi = span.end_ms + rules.frame_window_ms;
                if f < lo || f > hi {
                    bad(
                        Kind::FrameFarAway,
                        format!("frame at {f}, line at {}..{}", span.start_ms, span.end_ms),
                    );
                }
            }
        }
        if l.frame.as_deref().is_none_or(str::is_empty) && l.frame_ms.is_some() {
            bad(
                Kind::NoFrame,
                "frame time given but no picture stored".into(),
            );
        }
        for cand in name_candidates(&l.text, &lower) {
            match names.iter().find(|n| n.name.eq_ignore_ascii_case(&cand)) {
                None => bad(Kind::UnknownName, cand),
                Some(n) if n.first_ms > span.start_ms => {
                    bad(
                        Kind::NameTooEarly,
                        format!("{cand} is first given at {} ms", n.first_ms),
                    );
                }
                Some(_) => {}
            }
        }
        prev = Some((l.id, span));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::script::Line;

    fn line(id: u32, start: u64, text: &str, audio_ms: Option<u64>) -> Line {
        Line {
            id,
            start_ms: start,
            text: text.into(),
            frame_ms: Some(start + 500),
            frame: Some(format!("frames/{id}.jpg")),
            audio: None,
            audio_ms,
        }
    }
    fn script(lines: Vec<Line>) -> Script {
        Script {
            film: "t".into(),
            lines,
        }
    }
    fn name(n: &str, at: u64) -> Name {
        Name {
            name: n.into(),
            first_ms: at,
            source: "dialogue".into(),
            quote: String::new(),
        }
    }
    fn kinds(v: &[Violation]) -> Vec<Kind> {
        v.iter().map(|x| x.kind).collect()
    }
    const SPEECH: &[Span] = &[
        Span {
            start_ms: 10_000,
            end_ms: 12_000,
        },
        Span {
            start_ms: 20_000,
            end_ms: 21_000,
        },
    ];

    #[test]
    fn clean_script_passes() {
        let s = script(vec![
            line(1, 1_000, "A young woman climbs a snowy ridge.", Some(3_000)),
            line(2, 13_000, "She kneels beside a small dragon.", Some(2_500)),
        ]);
        assert!(check(&s, SPEECH, 60_000, &[], Rules::default()).is_empty());
    }

    #[test]
    fn one_millisecond_over_speech_is_caught() {
        let s = script(vec![line(1, 7_000, "She draws her spear.", Some(3_001))]);
        let v = check(&s, SPEECH, 60_000, &[], Rules::default());
        assert_eq!(kinds(&v), vec![Kind::SpeechOverlap]);
        assert!(v[0].detail.starts_with("1 ms"));
        let s = script(vec![line(1, 7_000, "She draws her spear.", Some(3_000))]);
        assert!(check(&s, SPEECH, 60_000, &[], Rules::default()).is_empty());
    }

    #[test]
    fn lines_may_not_collide_or_run_past_the_end() {
        let s = script(vec![
            line(1, 30_000, "She runs.", Some(2_000)),
            line(2, 31_500, "It follows.", Some(1_000)),
            line(3, 59_500, "It is dark.", Some(1_000)),
        ]);
        assert_eq!(
            kinds(&check(&s, SPEECH, 60_000, &[], Rules::default())),
            vec![Kind::LineOverlap, Kind::PastEnd]
        );
    }

    #[test]
    fn unvoiced_line_must_fit_before_next_speech() {
        // 2 s of room at 165 wpm is 5 words.
        let s = script(vec![line(
            1,
            8_000,
            "She slowly draws a long spear from her back.",
            None,
        )]);
        let v = check(&s, SPEECH, 60_000, &[], Rules::default());
        assert!(kinds(&v).contains(&Kind::TooLong));
    }

    #[test]
    fn every_line_needs_a_nearby_frame_with_a_picture() {
        let mut a = line(1, 1_000, "The snow falls.", Some(1_000));
        a.frame_ms = None;
        let mut b = line(2, 3_000, "The wind blows.", Some(1_000));
        b.frame_ms = Some(40_000);
        let mut c = line(3, 5_000, "The light fades.", Some(1_000));
        c.frame = None;
        let s = script(vec![a, b, c]);
        assert_eq!(
            kinds(&check(&s, SPEECH, 60_000, &[], Rules::default())),
            vec![Kind::NoFrame, Kind::FrameFarAway, Kind::NoFrame]
        );
    }

    #[test]
    fn names_must_come_from_the_film_and_not_early() {
        let names = [name("Sintel", 22_000), name("Scales", 5_000)];
        let s = script(vec![
            line(1, 1_000, "Sintel climbs the ridge.", Some(2_000)), // before the film names her
            line(2, 6_000, "The girl feeds Scales.", Some(2_000)),
            line(3, 23_000, "Sintel's spear breaks.", Some(2_000)),
            line(4, 30_000, "She meets Gandalf.", Some(2_000)), // never given
            line(
                5,
                40_000,
                "Snow covers the path. Dragons circle.",
                Some(3_000),
            ),
        ]);
        let v = check(&s, SPEECH, 60_000, &names, Rules::default());
        assert_eq!(
            v.iter().map(|x| (x.line, x.kind)).collect::<Vec<_>>(),
            vec![
                (1, Kind::NameTooEarly),
                (4, Kind::UnknownName),
                (5, Kind::UnknownName),
                (5, Kind::UnknownName)
            ]
        );
    }

    #[test]
    fn sentence_openers_are_not_names() {
        let seen: HashSet<String> = ["snow".to_string()].into();
        assert!(name_candidates("The girl waits. Snow falls. She turns.", &seen).is_empty());
        assert_eq!(
            name_candidates("The girl waits. Ishtar falls.", &seen),
            vec!["Ishtar"]
        );
        assert_eq!(
            name_candidates("She calls to Scales, then runs.", &seen),
            vec!["Scales"]
        );
    }
}
