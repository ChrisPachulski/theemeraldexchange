//! Seeded synthetic households, for finding bugs in the predictor and grader.
//!
//! Nothing here is data. The predictable household was written to have the
//! habits the predictor looks for, so its hit rate says the code works, not
//! that pre-encoding will pay off in a real home. The unpredictable household
//! picks every play at random; the honest score there is close to zero.

use std::collections::{BTreeMap, BTreeSet};

use super::history::Dataset;
use super::predict::{
    AudioFacts, FileFacts, FileId, PROFILE_APPLE_NATIVE, PROFILE_WEB_H264, PlayEvent, PlaySource,
    TitleClass, Ts, weekday,
};

const DAY: Ts = 86_400;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Household {
    /// Series watched in order, weekly shows followed, movie nights.
    Predictable,
    /// The same library and members; every play a uniformly random file.
    Unpredictable,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SynthConfig {
    pub seed: u64,
    pub weeks: u32,
    pub household: Household,
    /// Midnight UTC of the first simulated day.
    pub start: Ts,
}

impl Default for SynthConfig {
    fn default() -> Self {
        SynthConfig {
            seed: 11,
            weeks: 26,
            household: Household::Predictable,
            start: 20_000 * DAY,
        }
    }
}

/// SplitMix64: small, seedable, and the same on every platform.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn unit(&mut self) -> f64 {
        (self.next() >> 11) as f64 / (1u64 << 53) as f64
    }

    fn chance(&mut self, p: f64) -> bool {
        self.unit() < p
    }

    /// Uniform in `lo..=hi`.
    fn between(&mut self, lo: i64, hi: i64) -> i64 {
        lo + (self.next() % (hi - lo + 1) as u64) as i64
    }

    fn pick<T: Copy>(&mut self, items: &[T]) -> Option<T> {
        if items.is_empty() {
            None
        } else {
            Some(items[(self.next() % items.len() as u64) as usize])
        }
    }
}

/// (container, codec, tag, profile, height, hdr, audio codec, channels, Mbps).
type Format = (
    &'static str,
    &'static str,
    Option<&'static str>,
    &'static str,
    i64,
    Option<&'static str>,
    &'static str,
    i64,
    i64,
);

/// A spread of the formats a library holds: some direct-play everywhere,
/// some remux, some re-encode, and which is which depends on the client.
const FORMATS: [(u64, Format); 5] = [
    (
        35,
        (
            "matroska", "hevc", None, "Main 10", 1080, None, "eac3", 6, 6,
        ),
    ),
    (
        15,
        (
            "matroska",
            "hevc",
            None,
            "Main 10",
            2160,
            Some("HDR10"),
            "eac3",
            6,
            25,
        ),
    ),
    (
        25,
        ("mov", "h264", Some("avc1"), "High", 1080, None, "aac", 2, 8),
    ),
    (
        20,
        ("matroska", "h264", None, "High", 1080, None, "ac3", 6, 8),
    ),
    (
        5,
        (
            "matroska",
            "hevc",
            None,
            "Main 10",
            2160,
            Some("Dolby Vision"),
            "eac3",
            6,
            25,
        ),
    ),
];

fn pick_format(rng: &mut Rng) -> Format {
    let mut roll = rng.next() % 100;
    for (weight, format) in FORMATS {
        if roll < weight {
            return format;
        }
        roll -= weight;
    }
    FORMATS[0].1
}

fn file(
    file_id: FileId,
    kind: TitleClass,
    show: Option<(i64, i64, i64)>,
    added_at: Ts,
    duration_secs: i64,
    format: Format,
) -> FileFacts {
    let (container, codec, tag, profile, height, hdr, audio, channels, mbps) = format;
    FileFacts {
        file_id,
        kind,
        show_id: show.map(|s| s.0),
        season: show.map(|s| s.1),
        episode: show.map(|s| s.2),
        added_at,
        container: Some(container.into()),
        video_codec: Some(codec.into()),
        video_codec_tag: tag.map(Into::into),
        video_profile: Some(profile.into()),
        video_height: Some(height),
        hdr_format: hdr.map(Into::into),
        duration_secs: Some(duration_secs),
        size_bytes: duration_secs * mbps * 125_000,
        audio: vec![AudioFacts {
            codec: Some(audio.into()),
            channels: Some(channels),
            language: Some("eng".into()),
        }],
    }
}

struct Library {
    files: Vec<FileFacts>,
    /// Finished series, each a list of file ids in play order.
    series: Vec<Vec<FileId>>,
    /// Series that gain an episode a week during the simulation.
    airing: Vec<Vec<FileId>>,
    movies: Vec<FileId>,
    added: BTreeMap<FileId, Ts>,
    length: BTreeMap<FileId, i64>,
}

fn library(cfg: &SynthConfig, rng: &mut Rng) -> Library {
    let mut lib = Library {
        files: Vec::new(),
        series: Vec::new(),
        airing: Vec::new(),
        movies: Vec::new(),
        added: BTreeMap::new(),
        length: BTreeMap::new(),
    };
    let mut next_id = 1;
    let days = i64::from(cfg.weeks) * 7;
    let mut add = |lib: &mut Library, kind, show, added_at, secs, format| {
        let id = next_id;
        next_id += 1;
        lib.files.push(file(id, kind, show, added_at, secs, format));
        lib.added.insert(id, added_at);
        lib.length.insert(id, secs);
        id
    };
    for show in 1..=24 {
        let format = pick_format(rng);
        let secs = rng.between(22, 55) * 60;
        let added_at = cfg.start - rng.between(30, 400) * DAY;
        let mut eps = Vec::new();
        for season in 1..=rng.between(1, 3) {
            for ep in 1..=rng.between(8, 12) {
                let show = Some((show, season, ep));
                eps.push(add(
                    &mut lib,
                    TitleClass::Episode,
                    show,
                    added_at,
                    secs,
                    format,
                ));
            }
        }
        lib.series.push(eps);
    }
    for show in 25..=28 {
        let format = pick_format(rng);
        let secs = rng.between(40, 58) * 60;
        // Six episodes on the shelf, then one a week at a fixed hour.
        let first_new = cfg.start + rng.between(0, 6) * DAY + 9 * 3600;
        let mut eps = Vec::new();
        for ep in 1..=6 + days / 7 {
            let added_at = if ep <= 6 {
                cfg.start - 60 * DAY
            } else {
                first_new + (ep - 7) * 7 * DAY
            };
            let show = Some((show, 1, ep));
            eps.push(add(
                &mut lib,
                TitleClass::Episode,
                show,
                added_at,
                secs,
                format,
            ));
        }
        lib.airing.push(eps);
    }
    for _ in 0..240 {
        let (format, secs) = (pick_format(rng), rng.between(85, 150) * 60);
        let added_at = cfg.start - rng.between(10, 900) * DAY;
        let id = add(&mut lib, TitleClass::Movie, None, added_at, secs, format);
        lib.movies.push(id);
    }
    for _ in 0..2 * cfg.weeks {
        let (format, secs) = (pick_format(rng), rng.between(85, 150) * 60);
        let added_at = cfg.start + rng.between(0, days - 1) * DAY + 10 * 3600;
        let id = add(&mut lib, TitleClass::Movie, None, added_at, secs, format);
        lib.movies.push(id);
    }
    lib
}

struct Member {
    name: &'static str,
    profile: &'static str,
    /// Chance of a series session, Monday first.
    active: [f64; 7],
    episodes: (i64, i64),
    /// Indexes into `Library::airing`.
    follows: &'static [usize],
    /// Chance of a movie, Monday first.
    movie: [f64; 7],
    /// Replays one series over and over, in order.
    comfort: bool,
}

const MEMBERS: [Member; 4] = [
    Member {
        name: "m1",
        profile: PROFILE_WEB_H264,
        active: [0.7, 0.7, 0.7, 0.7, 0.5, 0.3, 0.6],
        episodes: (1, 2),
        follows: &[0, 1],
        movie: [0.0, 0.0, 0.0, 0.0, 0.5, 0.5, 0.0],
        comfort: false,
    },
    Member {
        name: "m2",
        profile: PROFILE_APPLE_NATIVE,
        active: [0.2, 0.2, 0.2, 0.2, 0.6, 0.9, 0.9],
        episodes: (2, 4),
        follows: &[2],
        movie: [0.0, 0.0, 0.0, 0.0, 0.0, 0.7, 0.2],
        comfort: false,
    },
    Member {
        name: "m3",
        profile: PROFILE_WEB_H264,
        active: [0.5; 7],
        episodes: (1, 1),
        follows: &[0, 3],
        movie: [0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.4],
        comfort: false,
    },
    Member {
        name: "m4",
        profile: PROFILE_WEB_H264,
        active: [0.8; 7],
        episodes: (2, 3),
        follows: &[],
        movie: [0.0, 0.0, 0.0, 0.0, 0.0, 0.3, 0.0],
        comfort: true,
    },
];

struct State {
    watched: BTreeSet<FileId>,
    /// (series index, next episode index).
    current: Option<(usize, usize)>,
    /// A title left part-way, to come back to.
    partial: Option<(FileId, i64)>,
}

struct Clock {
    at: Ts,
}

fn emit(
    out: &mut Vec<PlayEvent>,
    member: &Member,
    clock: &mut Clock,
    file_id: FileId,
    from_secs: i64,
    to_secs: i64,
    completed: bool,
) {
    let start = clock.at;
    let end = start + (to_secs - from_secs).max(60);
    clock.at = end + 90;
    out.push(PlayEvent {
        member: member.name.to_string(),
        file_id,
        start,
        end,
        position_secs: to_secs,
        completed,
        profile: None,
        source: PlaySource::Synthetic,
    });
}

fn predictable_day(
    lib: &Library,
    member: &Member,
    st: &mut State,
    day_start: Ts,
    rng: &mut Rng,
    out: &mut Vec<PlayEvent>,
) {
    let dow = weekday(day_start, 0);
    let mut clock = Clock {
        at: day_start + 19 * 3600 + rng.between(0, 3 * 3600),
    };
    let watch = |st: &mut State, clock: &mut Clock, rng: &mut Rng, id: FileId, out: &mut _| {
        let secs = lib.length[&id];
        // Now and then something is left part-way.
        if rng.chance(0.06) {
            let at = rng.between(secs / 5, secs * 3 / 5);
            emit(out, member, clock, id, 0, at, false);
            st.partial = Some((id, at));
            return false;
        }
        emit(out, member, clock, id, 0, secs, true);
        st.watched.insert(id);
        true
    };

    if let Some((id, at)) = st.partial {
        if rng.chance(0.7) {
            emit(out, member, &mut clock, id, at, lib.length[&id], true);
            st.watched.insert(id);
            st.partial = None;
        } else if rng.chance(0.3) {
            st.partial = None;
        }
    }
    // The week's new episode, usually within a day or two of landing.
    for show in member.follows {
        let eps = &lib.airing[*show];
        let next = eps.iter().position(|id| !st.watched.contains(id));
        if let Some(i) = next
            && lib.added[&eps[i]] < clock.at
            && st.partial.is_none()
            && rng.chance(if i < 6 { 0.5 } else { 0.6 })
        {
            watch(st, &mut clock, rng, eps[i], out);
        }
    }
    if rng.chance(member.active[dow]) && st.partial.is_none() {
        let count = rng.between(member.episodes.0, member.episodes.1);
        for _ in 0..count {
            if member.comfort {
                // Series 0, round and round.
                let (_, i) = st.current.unwrap_or((0, 0));
                let eps = &lib.series[0];
                let secs = lib.length[&eps[i % eps.len()]];
                emit(out, member, &mut clock, eps[i % eps.len()], 0, secs, true);
                st.current = Some((0, i + 1));
                continue;
            }
            let (series, i) = match st.current {
                Some((s, i)) if i < lib.series[s].len() => (s, i),
                _ => {
                    let fresh: Vec<usize> = (1..lib.series.len())
                        .filter(|s| !st.watched.contains(&lib.series[*s][0]))
                        .collect();
                    let Some(s) = rng.pick(&fresh) else { break };
                    (s, 0)
                }
            };
            st.current = Some((series, i + 1));
            if !watch(st, &mut clock, rng, lib.series[series][i], out) {
                st.current = Some((series, i));
                break;
            }
        }
    }
    if rng.chance(member.movie[dow]) && st.partial.is_none() {
        let here: Vec<FileId> = lib
            .movies
            .iter()
            .copied()
            .filter(|id| lib.added[id] < clock.at)
            .collect();
        let fresh: Vec<FileId> = here
            .iter()
            .copied()
            .filter(|id| lib.added[id] > clock.at - 14 * DAY && !st.watched.contains(id))
            .collect();
        let seen: Vec<FileId> = here
            .iter()
            .copied()
            .filter(|id| st.watched.contains(id))
            .collect();
        let unseen: Vec<FileId> = here
            .iter()
            .copied()
            .filter(|id| !st.watched.contains(id))
            .collect();
        let choice = if rng.chance(0.5) && !fresh.is_empty() {
            rng.pick(&fresh)
        } else if rng.chance(0.12) && !seen.is_empty() {
            rng.pick(&seen)
        } else {
            rng.pick(&unseen)
        };
        if let Some(id) = choice {
            watch(st, &mut clock, rng, id, out);
        }
    }
}

fn unpredictable_day(
    lib: &Library,
    member: &Member,
    day_start: Ts,
    rng: &mut Rng,
    out: &mut Vec<PlayEvent>,
) {
    if !rng.chance(0.6) {
        return;
    }
    let mut clock = Clock {
        at: day_start + rng.between(8 * 3600, 20 * 3600),
    };
    let here: Vec<FileId> = lib
        .files
        .iter()
        .filter(|f| f.added_at < clock.at)
        .map(|f| f.file_id)
        .collect();
    for _ in 0..rng.between(1, 3) {
        let Some(id) = rng.pick(&here) else { return };
        let secs = lib.length[&id];
        if rng.chance(0.8) {
            emit(out, member, &mut clock, id, 0, secs, true);
        } else {
            let at = rng.between(secs / 10, secs / 2);
            emit(out, member, &mut clock, id, 0, at, false);
        }
    }
}

/// A synthetic household's library and plays. The same config always gives
/// the same dataset.
pub fn generate(cfg: &SynthConfig) -> Dataset {
    let mut rng = Rng(cfg.seed);
    let lib = library(cfg, &mut rng);
    let mut plays = Vec::new();
    let mut states: Vec<State> = MEMBERS
        .iter()
        .map(|_| State {
            watched: BTreeSet::new(),
            current: None,
            partial: None,
        })
        .collect();
    for day in 0..i64::from(cfg.weeks) * 7 {
        let day_start = cfg.start + day * DAY;
        for (member, st) in MEMBERS.iter().zip(&mut states) {
            match cfg.household {
                Household::Predictable => {
                    predictable_day(&lib, member, st, day_start, &mut rng, &mut plays);
                }
                Household::Unpredictable => {
                    unpredictable_day(&lib, member, day_start, &mut rng, &mut plays);
                }
            }
        }
    }
    plays.sort_by(|a, b| {
        (a.start, a.member.as_str(), a.file_id).cmp(&(b.start, b.member.as_str(), b.file_id))
    });
    let mut files = lib.files;
    files.sort_by_key(|f| f.file_id);
    Dataset {
        files,
        plays,
        member_profiles: MEMBERS
            .iter()
            .map(|m| (m.name.to_string(), m.profile.to_string()))
            .collect(),
        tz_offset_secs: 0,
        ..Dataset::default()
    }
}

#[cfg(test)]
mod tests {
    use super::super::history::{Record, parse_jsonl, to_jsonl};
    use super::super::predict::{Need, PROFILES, encode_shape, profile_caps};
    use super::*;

    fn small(household: Household, seed: u64) -> Dataset {
        generate(&SynthConfig {
            seed,
            weeks: 8,
            household,
            ..SynthConfig::default()
        })
    }

    #[test]
    fn the_same_seed_gives_the_same_household_and_another_seed_another() {
        let a = small(Household::Predictable, 3);
        assert_eq!(a, small(Household::Predictable, 3));
        assert_ne!(a.plays, small(Household::Predictable, 4).plays);
        assert_ne!(a.plays, small(Household::Unpredictable, 3).plays);
    }

    #[test]
    fn plays_are_ordered_well_formed_and_of_files_already_added() {
        for household in [Household::Predictable, Household::Unpredictable] {
            let ds = small(household, 5);
            assert!(ds.plays.len() > 200, "{household:?}: {}", ds.plays.len());
            assert!(ds.plays.windows(2).all(|w| w[0].start <= w[1].start));
            let added: BTreeMap<FileId, Ts> =
                ds.files.iter().map(|f| (f.file_id, f.added_at)).collect();
            for p in &ds.plays {
                assert!(p.start < p.end);
                assert!(added[&p.file_id] < p.start, "played before it was added");
            }
            let members: BTreeSet<&str> = ds.plays.iter().map(|p| p.member.as_str()).collect();
            assert_eq!(members.len(), 4);
        }
    }

    #[test]
    fn a_predictable_member_watches_a_series_in_order() {
        let ds = small(Household::Predictable, 5);
        let episode: BTreeMap<FileId, (i64, i64, i64)> = ds
            .files
            .iter()
            .filter_map(|f| Some((f.file_id, (f.show_id?, f.season?, f.episode?))))
            .collect();
        let mut last: BTreeMap<i64, (i64, i64)> = BTreeMap::new();
        let mut in_order = 0;
        for p in ds.plays.iter().filter(|p| p.member == "m1") {
            let Some((show, season, ep)) = episode.get(&p.file_id).copied() else {
                continue;
            };
            if let Some(prev) = last.insert(show, (season, ep)) {
                assert!((season, ep) >= prev, "went backwards in show {show}");
                in_order += 1;
            }
        }
        assert!(in_order > 30);
    }

    #[test]
    fn the_library_mixes_direct_play_remux_and_reencode() {
        let ds = small(Household::Predictable, 5);
        for profile in PROFILES {
            let caps = profile_caps(profile).unwrap();
            let needs: BTreeSet<Need> = ds
                .files
                .iter()
                .map(|f| encode_shape(f, &caps).need)
                .collect();
            assert!(needs.contains(&Need::DirectPlay), "{profile}");
            assert!(needs.contains(&Need::Reencode), "{profile}");
            assert!(needs.contains(&Need::Remux), "{profile}");
        }
    }

    #[test]
    fn a_synthetic_household_survives_the_export_format() {
        let ds = small(Household::Predictable, 9);
        let text = to_jsonl(&ds.to_records(ds.last_event().unwrap()));
        let records = parse_jsonl(&text).unwrap();
        assert!(matches!(records[0], Record::Meta { .. }));
        assert_eq!(Dataset::from_records(&records), ds);
    }
}
