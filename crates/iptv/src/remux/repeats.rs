//! Spot a feed stuck on one clip: the provider sends the same few seconds over
//! and over (2027-01-01: six seconds of a commercial, without sound, while two
//! other feeds of the channel were fine). Copied video then comes out in
//! segments of the same length and the same size to the byte, cycle after
//! cycle, which a broadcast never does. Nothing is decoded.

use super::{Plan, picture};

/// Whole cycles that must match.
const CYCLES: usize = 3;
/// Longest cycle looked for, in segments: three of them fit the playlist.
const LONGEST: usize = 13;
/// A few equal segments prove nothing; the cycles must fill this long.
const SECONDS: f64 = 12.0;

/// The playlist's segments, newest first: seconds and file name.
fn listed(playlist: &str) -> Vec<(f64, &str)> {
    let mut seconds = None;
    let mut out = Vec::new();
    for line in playlist.lines().map(str::trim) {
        if let Some(rest) = line.strip_prefix("#EXTINF:") {
            seconds = rest.split(',').next().and_then(|v| v.parse().ok());
        } else if picture::sequence(line).is_some()
            && let Some(s) = seconds.take()
        {
            out.push((s, line));
        }
    }
    out.reverse();
    out
}

/// Whether the newest segments (seconds, bytes) are one cycle repeated.
fn repeats(newest: &[(f64, u64)]) -> bool {
    (1..=LONGEST).any(|cycle| {
        newest.get(..CYCLES * cycle).is_some_and(|s| {
            s.iter().zip(&s[cycle..]).all(|(a, b)| a == b)
                && s.iter().map(|(seconds, _)| seconds).sum::<f64>() >= SECONDS
        })
    })
}

/// Whether the session's published segments are one clip over and over.
pub(super) async fn stuck(plan: &Plan) -> bool {
    let Ok(playlist) = tokio::fs::read_to_string(&plan.manifest_path).await else {
        return false;
    };
    let mut newest = Vec::new();
    for (seconds, file) in listed(&playlist).into_iter().take(CYCLES * LONGEST) {
        let Ok(meta) = tokio::fs::metadata(plan.dir.join(file)).await else {
            break;
        };
        newest.push((seconds, meta.len()));
    }
    repeats(&newest)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The Adult Swim feed of 2027-01-01, as the server cut it.
    const CLIP: [(f64, u64); 3] = [
        (2.852700, 1_989_604),
        (1.484867, 1_043_400),
        (1.702289, 1_194_364),
    ];

    #[test]
    fn three_cycles_of_the_recorded_clip_are_a_loop_and_two_are_not() {
        assert!(repeats(&CLIP.repeat(3)));
        assert!(!repeats(&CLIP.repeat(2)));
    }

    #[test]
    fn a_loop_counts_from_any_point_in_it_and_after_other_footage() {
        let mut s = CLIP.repeat(4);
        s.remove(0);
        s.push((2.0, 7));
        assert!(repeats(&s));
    }

    #[test]
    fn one_different_segment_or_too_short_a_stretch_is_not_a_loop() {
        let mut s = CLIP.repeat(3);
        s[4].1 += 188;
        assert!(!repeats(&s));
        assert!(!repeats(&[(1.0, 9_400); 11]));
        assert!(!repeats(&[]));
    }

    #[test]
    fn the_playlist_is_read_newest_first() {
        let text = "#EXTM3U\n#EXT-X-DISCONTINUITY\n#EXTINF:2.5,\nseg_00000.ts\n#EXTINF:1.5,\nseg_00001.ts\n";
        assert_eq!(listed(text), [(1.5, "seg_00001.ts"), (2.5, "seg_00000.ts")]);
    }
}
