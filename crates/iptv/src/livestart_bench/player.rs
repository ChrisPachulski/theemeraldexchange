//! The bench's client side: playlist parsing, the keyframe check on a fetched
//! segment, and a player model that turns "when was each segment in hand"
//! into a playback start, stalls and stalled seconds.

/// One playlist entry.
#[derive(Clone, Debug, PartialEq)]
pub struct Listed {
    pub seq: u64,
    pub dur_s: f64,
    pub uri: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Playlist {
    pub target_s: f64,
    pub segments: Vec<Listed>,
}

pub fn parse_playlist(text: &str) -> Playlist {
    let mut p = Playlist {
        target_s: 2.0,
        ..Default::default()
    };
    let (mut seq, mut dur) = (0u64, 0.0);
    for line in text.lines().map(str::trim) {
        if let Some(v) = line.strip_prefix("#EXT-X-TARGETDURATION:") {
            p.target_s = v.parse().unwrap_or(2.0);
        } else if let Some(v) = line.strip_prefix("#EXT-X-MEDIA-SEQUENCE:") {
            seq = v.parse().unwrap_or(0);
        } else if let Some(v) = line.strip_prefix("#EXTINF:") {
            dur = v.split(',').next().unwrap_or("").parse().unwrap_or(0.0);
        } else if !line.is_empty() && !line.starts_with('#') {
            p.segments.push(Listed {
                seq,
                dur_s: dur,
                uri: line.to_string(),
            });
            seq += 1;
        }
    }
    p
}

/// True when the segment's first coded picture is an H.264 IDR, i.e. a player
/// can decode from its first byte.
pub fn starts_with_keyframe(ts: &[u8]) -> bool {
    let (mut pmt, mut video) = (None, None);
    let mut es: Vec<u8> = Vec::new();
    for p in ts.chunks_exact(188) {
        if p[0] != 0x47 {
            return false;
        }
        let pid = (u16::from(p[1] & 0x1f) << 8) | u16::from(p[2]);
        let start = p[1] & 0x40 != 0;
        let mut at = 4;
        if p[3] & 0x20 != 0 {
            at += 1 + usize::from(p[4]);
        }
        if p[3] & 0x10 == 0 || at >= 188 {
            continue;
        }
        let body = &p[at..];
        if pid == 0 && start && body.len() > 13 {
            let s = &body[1 + usize::from(body[0])..];
            pmt = Some((u16::from(s[10] & 0x1f) << 8) | u16::from(s[11]));
        } else if Some(pid) == pmt && video.is_none() && start {
            let s = &body[1 + usize::from(body[0])..];
            let len = ((usize::from(s[1]) & 0x0f) << 8) | usize::from(s[2]);
            let end = (3 + len).saturating_sub(4).min(s.len());
            let mut i = 12 + (((usize::from(s[10]) & 0x0f) << 8) | usize::from(s[11]));
            while i + 5 <= end {
                if s[i] == 0x1b {
                    video = Some((u16::from(s[i + 1] & 0x1f) << 8) | u16::from(s[i + 2]));
                    break;
                }
                i += 5 + (((usize::from(s[i + 3]) & 0x0f) << 8) | usize::from(s[i + 4]));
            }
        } else if Some(pid) == video {
            let skip = if start && body.len() > 9 {
                9 + usize::from(body[8])
            } else {
                0
            };
            es.extend_from_slice(body.get(skip..).unwrap_or(&[]));
            if es.len() > 256 * 1024 {
                break;
            }
        }
    }
    // The first slice NAL decides: 5 is IDR, 1 is a picture that needs others.
    es.windows(4)
        .filter(|w| w[..3] == [0, 0, 1])
        .map(|w| w[3] & 0x1f)
        .find(|t| *t == 1 || *t == 5)
        == Some(5)
}

/// A segment the client holds: `ready_ms` is when its last byte arrived,
/// measured from the client's first playlist request.
#[derive(Clone, Debug)]
pub struct Held {
    pub seq: u64,
    pub dur_s: f64,
    pub ready_ms: f64,
}

/// When a player starts and where.
#[derive(Clone, Debug)]
pub struct Rule {
    pub name: String,
    /// Start this far behind the end of the first playlist; None starts at
    /// its first segment.
    pub start_behind_s: Option<f64>,
    /// Segments in hand, from the start segment on, before playback begins.
    pub needs_segments: usize,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Playback {
    pub start_seq: u64,
    pub start_ms: f64,
    pub watched_s: f64,
    pub stalls: u32,
    pub stalled_s: f64,
}

/// Play `held` (in sequence order) under `rule` for `watch_s` of wall time
/// after playback starts. The playhead runs in real time; reaching the end of
/// what is in hand is a stall that lasts until the next segment arrives.
/// `first` is the first playlist the client saw. None if it never starts.
pub fn play(held: &[Held], first: &Playlist, rule: &Rule, watch_s: f64) -> Option<Playback> {
    let mut start_seq = first.segments.first()?.seq;
    if let Some(behind) = rule.start_behind_s {
        let mut tail = 0.0;
        for s in first.segments.iter().rev() {
            tail += s.dur_s;
            start_seq = s.seq;
            if tail >= behind {
                break;
            }
        }
    }
    let from = held.iter().position(|h| h.seq == start_seq)?;
    let need = held.get(from..from + rule.needs_segments.max(1))?;
    let start_ms = need.iter().map(|h| h.ready_ms).fold(0.0, f64::max);
    let end_ms = start_ms + watch_s * 1000.0;
    let (mut now, mut stalls, mut stalled) = (start_ms, 0u32, 0.0);
    for h in &held[from..] {
        if now >= end_ms {
            break;
        }
        if h.ready_ms > now {
            stalls += 1;
            stalled += h.ready_ms.min(end_ms) - now;
            now = h.ready_ms;
        }
        now += h.dur_s * 1000.0;
    }
    Some(Playback {
        start_seq,
        start_ms,
        watched_s: (now.min(end_ms) - start_ms) / 1000.0,
        stalls,
        stalled_s: stalled / 1000.0,
    })
}

#[test]
fn a_playlist_lists_its_segments_in_sequence() {
    let p = parse_playlist(
        "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:7\n#EXTINF:2.000000,\n/a?t=1\n#EXTINF:1.5,\n/b?t=2\n",
    );
    assert_eq!(p.target_s, 2.0);
    let got: Vec<_> = p
        .segments
        .iter()
        .map(|s| (s.seq, s.dur_s, s.uri.as_str()))
        .collect();
    assert_eq!(got, [(7, 2.0, "/a?t=1"), (8, 1.5, "/b?t=2")]);
}

#[test]
fn the_player_model_counts_stalls_and_honours_its_start_rule() {
    let held = |ready: &[f64]| -> Vec<Held> {
        ready
            .iter()
            .enumerate()
            .map(|(i, r)| Held {
                seq: i as u64,
                dur_s: 2.0,
                ready_ms: *r,
            })
            .collect()
    };
    let listing = |n: u64| Playlist {
        target_s: 2.0,
        segments: (0..n)
            .map(|seq| Listed {
                seq,
                dur_s: 2.0,
                uri: String::new(),
            })
            .collect(),
    };
    let rule = |behind, needs| Rule {
        name: "t".into(),
        start_behind_s: behind,
        needs_segments: needs,
    };
    // One segment at a time, each ready as the previous ends, the fourth 1.5 s late.
    let h = held(&[1000.0, 3000.0, 5000.0, 8500.0, 10500.0]);
    let p = play(&h, &listing(1), &rule(None, 1), 60.0).unwrap();
    assert_eq!(
        (p.start_ms, p.stalls, p.stalled_s, p.watched_s),
        (1000.0, 1, 1.5, 11.5)
    );
    // Needing two segments starts later and rides out the same gap.
    let p = play(&h, &listing(1), &rule(None, 2), 60.0).unwrap();
    assert_eq!((p.start_ms, p.stalls, p.stalled_s), (3000.0, 0, 0.0));
    // Four listed at once: 6 s behind the edge starts at the second.
    let h = held(&[9000.0, 9001.0, 9002.0, 9003.0, 11000.0]);
    let p = play(&h, &listing(4), &rule(Some(6.0), 1), 4.0).unwrap();
    assert_eq!(
        (p.start_seq, p.start_ms, p.stalls, p.watched_s),
        (1, 9001.0, 0, 4.0)
    );
    assert!(play(&h, &listing(0), &rule(None, 1), 4.0).is_none());
}
