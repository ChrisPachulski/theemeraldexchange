//! Speech spans and the gaps between them.

use serde::{Deserialize, Serialize};

/// A half-open stretch of film time, `start_ms..end_ms`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Span {
    pub start_ms: u64,
    pub end_ms: u64,
}

impl Span {
    pub fn len_ms(&self) -> u64 {
        self.end_ms.saturating_sub(self.start_ms)
    }
    pub fn overlap_ms(&self, other: &Span) -> u64 {
        let s = self.start_ms.max(other.start_ms);
        let e = self.end_ms.min(other.end_ms);
        e.saturating_sub(s)
    }
}

/// One detected stretch of voice, as `tools/transcribe.py` writes it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpeechSpan {
    pub start_ms: u64,
    pub end_ms: u64,
    /// `vad` (voice-activity model) or `word` (recogniser word timing).
    #[serde(default)]
    pub source: String,
}

/// A recognised line of dialogue.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Cue {
    pub start_ms: u64,
    pub end_ms: u64,
    pub text: String,
}

/// Everything heard in one film.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Speech {
    pub duration_ms: u64,
    pub spans: Vec<SpeechSpan>,
    #[serde(default)]
    pub cues: Vec<Cue>,
}

/// A recogniser "word" longer than this with no voice-activity support is the
/// recogniser stretching or inventing text over music, not speech.
pub const MAX_UNSUPPORTED_WORD_MS: u64 = 2_000;

/// How the gaps are cut.
#[derive(Debug, Clone, Copy)]
pub struct GapRules {
    /// Silence kept clear on each side of speech.
    pub guard_ms: u64,
    /// Gaps shorter than this hold no line.
    pub min_gap_ms: u64,
    /// Words per minute the voice speaks at; sets each gap's word budget.
    pub voice_wpm: u32,
}

impl Default for GapRules {
    fn default() -> Self {
        GapRules {
            guard_ms: 250,
            min_gap_ms: 1_500,
            voice_wpm: 165,
        }
    }
}

/// A stretch with no speech where a line may go.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Gap {
    pub id: u32,
    pub start_ms: u64,
    pub end_ms: u64,
    /// Most words that fit at the voice's pace.
    pub word_budget: u32,
}

/// The speech that counts: every voice-activity span, plus every recogniser
/// word that is short or overlaps voice activity. Sorted and merged.
pub fn speech_spans(speech: &Speech) -> Vec<Span> {
    let vad: Vec<Span> = speech
        .spans
        .iter()
        .filter(|s| s.source != "word")
        .map(|s| Span {
            start_ms: s.start_ms,
            end_ms: s.end_ms,
        })
        .collect();
    let mut all = vad.clone();
    for s in speech.spans.iter().filter(|s| s.source == "word") {
        let w = Span {
            start_ms: s.start_ms,
            end_ms: s.end_ms,
        };
        let supported = vad.iter().any(|v| v.overlap_ms(&w) > 0);
        if supported || w.len_ms() <= MAX_UNSUPPORTED_WORD_MS {
            all.push(w);
        }
    }
    merge(all)
}

/// Sort and join touching or overlapping spans; drops empty ones.
pub fn merge(mut spans: Vec<Span>) -> Vec<Span> {
    spans.retain(|s| s.end_ms > s.start_ms);
    spans.sort_by_key(|s| (s.start_ms, s.end_ms));
    let mut out: Vec<Span> = Vec::with_capacity(spans.len());
    for s in spans {
        match out.last_mut() {
            Some(last) if s.start_ms <= last.end_ms => last.end_ms = last.end_ms.max(s.end_ms),
            _ => out.push(s),
        }
    }
    out
}

/// Most words that fit in `len_ms` at `wpm`.
pub fn word_budget(len_ms: u64, wpm: u32) -> u32 {
    ((len_ms as u128 * wpm as u128) / 60_000) as u32
}

/// The gaps in `0..duration_ms` once every speech span is widened by the guard.
pub fn gaps(speech: &[Span], duration_ms: u64, rules: GapRules) -> Vec<Gap> {
    let widened = merge(
        speech
            .iter()
            .map(|s| Span {
                start_ms: s.start_ms.saturating_sub(rules.guard_ms),
                end_ms: (s.end_ms + rules.guard_ms).min(duration_ms),
            })
            .collect(),
    );
    let mut out = Vec::new();
    let mut cursor = 0u64;
    let push = |start: u64, end: u64, out: &mut Vec<Gap>| {
        if end > start && end - start >= rules.min_gap_ms {
            out.push(Gap {
                id: out.len() as u32 + 1,
                start_ms: start,
                end_ms: end,
                word_budget: word_budget(end - start, rules.voice_wpm),
            });
        }
    };
    for s in &widened {
        if s.start_ms > cursor {
            push(cursor, s.start_ms.min(duration_ms), &mut out);
        }
        cursor = cursor.max(s.end_ms);
    }
    if cursor < duration_ms {
        push(cursor, duration_ms, &mut out);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sp(a: u64, b: u64) -> Span {
        Span {
            start_ms: a,
            end_ms: b,
        }
    }
    fn ss(a: u64, b: u64, src: &str) -> SpeechSpan {
        SpeechSpan {
            start_ms: a,
            end_ms: b,
            source: src.into(),
        }
    }

    #[test]
    fn merge_joins_overlaps_and_sorts() {
        assert_eq!(
            merge(vec![sp(5, 9), sp(0, 3), sp(3, 4), sp(8, 12), sp(7, 7)]),
            vec![sp(0, 4), sp(5, 12)]
        );
    }

    #[test]
    fn gaps_respect_guard_and_minimum() {
        let rules = GapRules {
            guard_ms: 250,
            min_gap_ms: 1_500,
            voice_wpm: 180,
        };
        let g = gaps(
            &[sp(2_000, 3_000), sp(4_000, 5_000), sp(9_000, 9_500)],
            12_000,
            rules,
        );
        // 0..1750 kept; 3250..3750 too short; 5250..8750; 9750..12000.
        assert_eq!(g.len(), 3);
        assert_eq!((g[0].start_ms, g[0].end_ms), (0, 1_750));
        assert_eq!((g[1].start_ms, g[1].end_ms), (5_250, 8_750));
        assert_eq!((g[2].start_ms, g[2].end_ms), (9_750, 12_000));
        assert_eq!(g[1].word_budget, 10); // 3.5 s at 180 wpm
        assert_eq!(g.iter().map(|x| x.id).collect::<Vec<_>>(), vec![1, 2, 3]);
    }

    #[test]
    fn no_gap_ever_touches_speech() {
        // Deterministic pseudo-random spans; every gap must be clear of all of them.
        let mut x = 0x2545F4914F6CDD1Du64;
        let mut next = || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        for _ in 0..200 {
            let dur = 60_000 + next() % 600_000;
            let spans: Vec<Span> = (0..(next() % 40))
                .map(|_| {
                    let a = next() % dur;
                    sp(a, (a + 1 + next() % 8_000).min(dur))
                })
                .collect();
            let rules = GapRules::default();
            for g in gaps(&spans, dur, rules) {
                assert!(g.end_ms <= dur && g.end_ms - g.start_ms >= rules.min_gap_ms);
                for s in &spans {
                    let widened = sp(
                        s.start_ms.saturating_sub(rules.guard_ms),
                        s.end_ms + rules.guard_ms,
                    );
                    assert_eq!(widened.overlap_ms(&sp(g.start_ms, g.end_ms)), 0);
                }
            }
        }
    }

    #[test]
    fn stretched_recogniser_words_need_voice_support() {
        let speech = Speech {
            duration_ms: 100_000,
            cues: vec![],
            spans: vec![
                ss(10_000, 12_000, "vad"),
                ss(11_000, 16_000, "word"), // long, but voice activity backs it
                ss(30_000, 30_400, "word"), // short, kept on its own
                ss(50_000, 64_000, "word"), // 14 s "word" over music: dropped
            ],
        };
        assert_eq!(
            speech_spans(&speech),
            vec![sp(10_000, 16_000), sp(30_000, 30_400)]
        );
    }
}
