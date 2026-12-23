//! Running time as match evidence: a file's probed duration against the
//! runtime TMDB lists for a film or a series.
//!
//! A name cannot tell two works of the same name apart. "Aladdin.mkv" is the
//! 90-minute 1992 film or the 128-minute 2019 one; a "Teenage Mutant Ninja
//! Turtles" folder is a 22-minute cartoon or a 45-minute live-action series.
//! The file already says which: ffprobe measured its duration when the scanner
//! indexed it.
//!
//! The house rule of [`crate::show_match`] holds here too: runtime narrows only
//! when it splits the candidates, and a candidate with no listed runtime is
//! never ruled out by it. A file whose length fits several candidates, or
//! none, says nothing and the earlier pick stands.
//!
//! Everything here is pure.

/// Film: the file may be this much shorter than TMDB's runtime, as a
/// fraction. A PAL transfer plays 24 fps film at 25 fps, which shortens it by
/// 4 % (1 - 24/25); the other 2 % covers a runtime TMDB rounded up or took
/// from a longer regional release.
const FILM_SHORTER: f64 = 0.06;

/// Film: the file may be this much longer than TMDB's runtime, as a fraction.
/// TMDB lists the theatrical cut; an extended or director's cut usually adds
/// 5-20 % (Aliens 137 to 154 min: 12 %; Blade Runner's cuts: under 2 %; The
/// Fellowship of the Ring 179 to 228 min: 27 %, among the largest in general
/// circulation). 25 % keeps nearly every extended cut inside its own film
/// while a remake a third longer or shorter still falls outside.
const FILM_LONGER: f64 = 0.25;

/// Film: slack in seconds added to both ends: TMDB's runtime is whole
/// minutes, and rips differ in studio logos and trimmed credits.
const FILM_SLACK_SECS: f64 = 120.0;

/// Series: the folder's median episode may be this fraction of TMDB's episode
/// runtime at the least. TMDB often lists the broadcast slot rather than the
/// programme: a "30" sitcom runs 21-22 min without adverts and a "60" drama
/// 42-44 (both 0.70), so 0.65 keeps those and the PAL 4 % besides.
const SHOW_SHORTEST: f64 = 0.65;

/// Series: the folder's median episode may be this multiple of TMDB's episode
/// runtime at the most. A median is already blind to the odd double-length
/// premiere; 1.25 covers a streaming series whose episodes outgrew the
/// runtime TMDB took from its first season.
const SHOW_LONGEST: f64 = 1.25;

/// Fewer probed regular episodes than this give no median: one file can be a
/// double-length pilot or a clip show.
pub const MIN_SHOW_FILES: usize = 3;

/// Durations under this are not programmes (samples, trailers, extras) and
/// are left out of a folder's median.
const MIN_EPISODE_SECS: i64 = 120;

/// Whether a file of `file_secs` can be the film TMDB lists at
/// `runtime_min` minutes: within 6 % + 2 min under and 25 % + 2 min over.
pub fn film_fits(file_secs: i64, runtime_min: i64) -> bool {
    let listed = runtime_min as f64 * 60.0;
    let secs = file_secs as f64;
    secs >= listed * (1.0 - FILM_SHORTER) - FILM_SLACK_SECS
        && secs <= listed * (1.0 + FILM_LONGER) + FILM_SLACK_SECS
}

/// Whether a folder whose median episode runs `median_secs` can be a series
/// TMDB lists at `runtime_min` minutes an episode: 0.65 to 1.25 times it.
pub fn episode_fits(median_secs: i64, runtime_min: i64) -> bool {
    let listed = runtime_min as f64 * 60.0;
    let secs = median_secs as f64;
    secs >= listed * SHOW_SHORTEST && secs <= listed * SHOW_LONGEST
}

/// The median of a folder's probed episode durations (seconds), or `None`
/// with fewer than [`MIN_SHOW_FILES`] programme-length ones. An even count
/// takes the lower middle, so the value is always a real file's.
pub fn median_secs(durations: &[i64]) -> Option<i64> {
    let mut kept: Vec<i64> = durations
        .iter()
        .copied()
        .filter(|d| *d >= MIN_EPISODE_SECS)
        .collect();
    if kept.len() < MIN_SHOW_FILES {
        return None;
    }
    kept.sort_unstable();
    Some(kept[(kept.len() - 1) / 2])
}

/// A positive whole-minute runtime out of a TMDB `runtime` field; TMDB
/// writes 0 or null for "not known".
pub fn listed_minutes(value: &serde_json::Value) -> Option<i64> {
    value.as_i64().filter(|m| *m > 0)
}

/// The film to move to from the current pick, given the same-name candidates
/// in TMDB's order (`tied[0]` is the current pick) as `(tmdb id, runtime in
/// minutes when TMDB lists one)` and the file's duration.
///
/// `None` keeps the current pick: it fits, or TMDB lists no runtime for it
/// (it cannot be ruled out), or no other candidate fits either (the runtime
/// splits nothing). `Some(id)` only when the current pick's listed runtime
/// cannot be this file and another candidate's can: the first such in TMDB's
/// order.
pub fn better_film(tied: &[(i64, Option<i64>)], file_secs: i64) -> Option<i64> {
    let (_, current) = tied.first()?;
    let current = (*current)?;
    if file_secs <= 0 || film_fits(file_secs, current) {
        return None;
    }
    tied[1..]
        .iter()
        .find(|(_, runtime)| runtime.is_some_and(|r| film_fits(file_secs, r)))
        .map(|(id, _)| *id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_film_fits_its_own_cuts_and_transfers() {
        // Theatrical, to the minute and a little either side.
        assert!(film_fits(128 * 60, 128));
        assert!(film_fits(126 * 60 + 40, 128));
        // PAL speed-up: 128 min at 25/24 is 122 min 53 s.
        assert!(film_fits(122 * 60 + 53, 128));
        // Extended cuts: Aliens 137 -> 154, Fellowship 179 -> 208 (the
        // 228-minute cut with fan credits is 27 % over and does not fit).
        assert!(film_fits(154 * 60, 137));
        assert!(film_fits(208 * 60, 179));
        assert!(!film_fits(228 * 60, 179));
    }

    #[test]
    fn a_remake_of_another_length_does_not_fit() {
        // Aladdin 1992 is 90 min, 2019 is 128.
        assert!(!film_fits(128 * 60, 90));
        assert!(!film_fits(90 * 60, 128));
        // A sample or trailer fits no feature.
        assert!(!film_fits(150, 90));
    }

    #[test]
    fn better_film_moves_only_from_a_ruled_out_pick_to_a_fitting_one() {
        let aladdin = [(812, Some(90)), (420817, Some(128))];
        // The 2019 file: 1992 is ruled out, 2019 fits.
        assert_eq!(better_film(&aladdin, 128 * 60), Some(420817));
        // The 1992 file: the current pick fits.
        assert_eq!(better_film(&aladdin, 90 * 60 + 30), None);
        // A file neither fits (a 45-minute TV edit): no information.
        assert_eq!(better_film(&aladdin, 45 * 60), None);
        // Both fit (runtimes too close to tell apart): no information.
        assert_eq!(
            better_film(&[(1, Some(100)), (2, Some(104))], 103 * 60),
            None
        );
        // The current pick has no listed runtime: it cannot be ruled out.
        assert_eq!(better_film(&[(1, None), (2, Some(128))], 128 * 60), None);
        // The only fitting alternative has none listed: nothing to move to.
        assert_eq!(better_film(&[(1, Some(90)), (2, None)], 128 * 60), None);
        // Several alternatives fit: TMDB's order among them.
        assert_eq!(
            better_film(
                &[(1, Some(90)), (2, None), (3, Some(130)), (4, Some(126))],
                128 * 60
            ),
            Some(3)
        );
        // No duration, or a lone candidate.
        assert_eq!(better_film(&aladdin, 0), None);
        assert_eq!(better_film(&[(812, Some(90))], 128 * 60), None);
        assert_eq!(better_film(&[], 128 * 60), None);
    }

    #[test]
    fn an_episode_fits_its_slot_and_not_one_twice_as_long() {
        // A 22-minute cartoon listed as 22, 25 or its 30-minute slot.
        for listed in [22, 25, 30] {
            assert!(episode_fits(22 * 60, listed), "{listed}");
        }
        // A 43-minute drama listed as 43, 45 or its 60-minute slot.
        for listed in [43, 45, 60] {
            assert!(episode_fits(43 * 60, listed), "{listed}");
        }
        // The cartoon is not the 45-minute series, nor the drama the cartoon.
        assert!(!episode_fits(22 * 60, 45));
        assert!(!episode_fits(43 * 60, 22));
        assert!(!episode_fits(43 * 60, 30));
        // An 11-minute segment show is not a 22-minute one.
        assert!(!episode_fits(11 * 60, 22));
    }

    #[test]
    fn median_needs_three_programme_length_files() {
        assert_eq!(median_secs(&[]), None);
        assert_eq!(median_secs(&[1300, 1310]), None);
        // Samples and extras under two minutes do not count.
        assert_eq!(median_secs(&[1300, 1310, 40, 90]), None);
        assert_eq!(median_secs(&[1310, 1300, 1320]), Some(1310));
        // A double-length premiere does not move it; even counts take the
        // lower middle.
        assert_eq!(median_secs(&[2640, 1300, 1310, 1320]), Some(1310));
    }

    #[test]
    fn listed_minutes_reads_zero_and_null_as_unknown() {
        assert_eq!(listed_minutes(&json!(128)), Some(128));
        assert_eq!(listed_minutes(&json!(0)), None);
        assert_eq!(listed_minutes(&json!(null)), None);
        assert_eq!(listed_minutes(&json!("128")), None);
    }
}
