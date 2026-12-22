//! Replay grader: would last night's guess have been right?
//!
//! Walks a [`Dataset`] one night at a time. At each night's window the
//! predictor is handed only what was knowable then (plays begun and files
//! added before that moment), its plan is applied to a simulated store, and
//! the following day's plays are scored against that store. Only plays that
//! would have transcoded count; a play that direct-plays is neither a hit nor
//! a miss.

use std::collections::BTreeMap;

use serde::Serialize;

use super::history::Dataset;
use super::predict::{
    ExternalScore, FileFacts, FileId, Need, PROFILE_WEB_H264, Plan, PlayEvent, PredictConfig,
    PredictInput, Signal, StoreEntry, Ts, encode_shape, ladder_size_bytes, predict, profile_caps,
};

const DAY: Ts = 86_400;
pub const GB: u64 = 1_000_000_000;
/// The budgets every sweep reports, in GB.
pub const SWEEP_GB: [u64; 5] = [25, 50, 100, 200, 400];

/// What the grader replays. A trait so a test can stand in a predictor that
/// checks what it is shown.
pub trait Predictor {
    fn plan(&self, input: &PredictInput) -> Plan;
}

/// [`predict`] with the default ladder size estimate.
#[derive(Debug, Clone, Default)]
pub struct RankPredictor {
    pub cfg: PredictConfig,
}

impl Predictor for RankPredictor {
    fn plan(&self, input: &PredictInput) -> Plan {
        predict(input, &self.cfg, &ladder_size_bytes)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ReplayConfig {
    pub budget_bytes: u64,
    /// Local hour the nightly window opens.
    pub window_start_hour: i64,
    pub window_hours: f64,
    /// Seconds of video encoded per second of window.
    pub speed: f64,
    /// The transcoder's session cap (`MAX_CONCURRENT_TRANSCODES`).
    pub max_sessions: usize,
    /// How long a session holds its slot after the play ends.
    pub session_linger_secs: Ts,
    /// Score only nights at or after this; earlier nights still run, so the
    /// store is warm when scoring starts.
    pub score_from: Option<Ts>,
    pub default_profile: String,
    /// Assume every member plays with this profile (a sensitivity check for
    /// the missing device record). A play with a logged profile keeps it.
    pub forced_profile: Option<String>,
    pub wait_secs_reencode: f64,
    pub wait_secs_remux: f64,
}

impl Default for ReplayConfig {
    fn default() -> Self {
        let p = PredictConfig::default();
        ReplayConfig {
            budget_bytes: 100 * GB,
            window_start_hour: 2,
            window_hours: 5.0,
            speed: 2.0,
            max_sessions: 4,
            session_linger_secs: 60,
            score_from: None,
            default_profile: PROFILE_WEB_H264.to_string(),
            forced_profile: None,
            wait_secs_reencode: p.wait_secs_reencode,
            wait_secs_remux: p.wait_secs_remux,
        }
    }
}

impl ReplayConfig {
    pub fn capacity_video_secs(&self) -> f64 {
        self.window_hours * 3600.0 * self.speed
    }
}

/// The first nightly window at or after `ts`.
pub fn night_at_or_after(ts: Ts, window_start_hour: i64, tz_offset_secs: i64) -> Ts {
    let shift = window_start_hour * 3600 - tz_offset_secs;
    (ts - shift + DAY - 1).div_euclid(DAY) * DAY + shift
}

/// Where the held-out weeks begin: the nightly window `weeks` before the
/// last event. `None` with no events.
pub fn holdout_cutoff(ds: &Dataset, weeks: u32, cfg: &ReplayConfig) -> Option<Ts> {
    let last = ds.last_event()?;
    let night = night_at_or_after(last, cfg.window_start_hour, ds.tz_offset_secs);
    Some(night - Ts::from(weeks) * 7 * DAY)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
pub struct Tally {
    pub plays: u64,
    pub hits: u64,
}

impl Tally {
    fn add(&mut self, hit: bool) {
        self.plays += 1;
        self.hits += u64::from(hit);
    }

    /// `None` with no plays: there is no rate to report, and 0% would lie.
    pub fn rate(&self) -> Option<f64> {
        (self.plays > 0).then(|| self.hits as f64 / self.plays as f64)
    }
}

#[derive(Debug, Clone, PartialEq, Default, Serialize)]
pub struct Report {
    pub budget_bytes: u64,
    /// Nights scored.
    pub nights: u64,
    /// Plays in the scored days, of any kind.
    pub plays: u64,
    pub direct_plays: u64,
    /// Plays of a file the export has no facts for; not scored.
    pub unknown_file_plays: u64,
    /// Plays that would have transcoded, and how many were ready.
    pub transcoding: Tally,
    pub by_member: BTreeMap<String, Tally>,
    pub by_class: BTreeMap<String, Tally>,
    pub by_need: BTreeMap<String, Tally>,
    pub peak_bytes: u64,
    pub mean_bytes: f64,
    pub jobs: u64,
    pub encoded_bytes: u64,
    pub max_night_encoded_bytes: u64,
    /// Encoded, then evicted or aged out without ever being played.
    pub wasted_entries: u64,
    pub wasted_bytes: u64,
    /// Still in the store, unplayed, when the replay ended.
    pub pending_entries: u64,
    pub pending_bytes: u64,
    /// Transcoding plays that arrived with `max_sessions` already active.
    pub cap_pressure_without: u64,
    pub cap_pressure_with: u64,
    pub wait_secs_saved: f64,
    /// Nights the store ended over budget. Always 0 for a sound predictor.
    pub budget_violations: u64,
}

impl Report {
    pub fn hit_rate(&self) -> Option<f64> {
        self.transcoding.rate()
    }

    pub fn encoded_bytes_per_night(&self) -> f64 {
        if self.nights == 0 {
            0.0
        } else {
            self.encoded_bytes as f64 / self.nights as f64
        }
    }
}

struct SimEntry {
    bytes: u64,
    created_at: Ts,
    ready_at: Ts,
    hit: bool,
}

struct Session {
    start: Ts,
    end: Ts,
    hit: bool,
}

/// Each member's profile as the predictor may know it at one night: the
/// assumed one, overridden by whatever their logged plays mostly used.
fn profiles_known(
    ds: &Dataset,
    history: &[PlayEvent],
    cfg: &ReplayConfig,
) -> BTreeMap<String, String> {
    let mut out = ds.member_profiles.clone();
    if let Some(forced) = &cfg.forced_profile {
        for p in out.values_mut() {
            p.clone_from(forced);
        }
    }
    let mut logged: BTreeMap<(&str, &str), u64> = BTreeMap::new();
    for e in history {
        if let Some(p) = &e.profile {
            *logged.entry((e.member.as_str(), p.as_str())).or_default() += 1;
        }
    }
    let mut best: BTreeMap<&str, (u64, &str)> = BTreeMap::new();
    for ((member, profile), n) in logged {
        let top = best.entry(member).or_insert((0, profile));
        if n > top.0 {
            *top = (n, profile);
        }
    }
    for (member, (_, profile)) in best {
        out.insert(member.to_string(), profile.to_string());
    }
    out
}

fn count_pressure(sessions: &mut [Session], max_sessions: usize) -> (u64, u64) {
    sessions.sort_by_key(|s| (s.start, s.end));
    let (mut without, mut with) = (0, 0);
    for i in 0..sessions.len() {
        let me = &sessions[i];
        let (mut all, mut cold) = (0, 0);
        for other in sessions[..i].iter().rev() {
            if other.start < me.start - DAY {
                break;
            }
            if other.end > me.start {
                all += 1;
                cold += usize::from(!other.hit);
            }
        }
        without += u64::from(all >= max_sessions);
        with += u64::from(!me.hit && cold >= max_sessions);
    }
    (without, with)
}

/// Replay `ds` night by night and score it. Deterministic.
pub fn replay(ds: &Dataset, predictor: &dyn Predictor, cfg: &ReplayConfig) -> Report {
    let mut report = Report {
        budget_bytes: cfg.budget_bytes,
        ..Report::default()
    };
    let (Some(first), Some(last)) = (ds.first_event(), ds.last_event()) else {
        return report;
    };
    let mut by_added: Vec<FileFacts> = ds.files.clone();
    by_added.sort_by_key(|f| (f.added_at, f.file_id));
    let files: BTreeMap<FileId, &FileFacts> = ds.files.iter().map(|f| (f.file_id, f)).collect();
    let default_profile = cfg
        .forced_profile
        .as_deref()
        .unwrap_or(&cfg.default_profile);
    let external: [ExternalScore; 0] = [];

    let mut store: BTreeMap<(FileId, String), SimEntry> = BTreeMap::new();
    let mut sessions: Vec<Session> = Vec::new();
    let mut bytes_sum = 0.0;
    let mut t = night_at_or_after(first, cfg.window_start_hour, ds.tz_offset_secs);
    while t <= last {
        let scored = cfg.score_from.is_none_or(|from| t >= from);
        let history = ds.plays_before(t);
        let known = &by_added[..by_added.partition_point(|f| f.added_at < t)];
        let profiles = profiles_known(ds, &history, cfg);
        let entries: Vec<StoreEntry> = store
            .iter()
            .map(|((file_id, profile), e)| StoreEntry {
                file_id: *file_id,
                profile: profile.clone(),
                bytes: e.bytes,
                created_at: e.created_at,
            })
            .collect();
        let plan = predictor.plan(&PredictInput {
            now: t,
            files: known,
            history: &history,
            member_profiles: &profiles,
            default_profile,
            store: &entries,
            external: &external,
            budget_bytes: cfg.budget_bytes,
            capacity_video_secs: cfg.capacity_video_secs(),
        });

        for ev in &plan.evict {
            if let Some(e) = store.remove(&(ev.file_id, ev.profile.clone()))
                && scored
                && !e.hit
            {
                report.wasted_entries += 1;
                report.wasted_bytes += e.bytes;
            }
        }
        let mut wall = 0.0;
        let mut night_bytes = 0;
        for job in &plan.jobs {
            let key = (job.file_id, job.profile.clone());
            if store.contains_key(&key) {
                continue;
            }
            wall += job.capacity_secs / cfg.speed.max(1e-9);
            store.insert(
                key,
                SimEntry {
                    bytes: job.est_bytes,
                    created_at: t,
                    ready_at: t + wall.ceil() as Ts,
                    hit: false,
                },
            );
            night_bytes += job.est_bytes;
            report.jobs += u64::from(scored);
        }
        let stored: u64 = store.values().map(|e| e.bytes).sum();
        if scored {
            report.nights += 1;
            report.encoded_bytes += night_bytes;
            report.max_night_encoded_bytes = report.max_night_encoded_bytes.max(night_bytes);
            report.peak_bytes = report.peak_bytes.max(stored);
            report.budget_violations += u64::from(stored > cfg.budget_bytes);
            bytes_sum += stored as f64;
        }

        // The day that follows, scored against the store as it now stands.
        let from = ds.plays.partition_point(|p| p.start < t);
        let to = ds.plays.partition_point(|p| p.start < t + DAY);
        for play in ds.plays[from..to].iter().filter(|_| scored) {
            report.plays += 1;
            let Some(file) = files.get(&play.file_id) else {
                report.unknown_file_plays += 1;
                continue;
            };
            let profile = play
                .profile
                .as_deref()
                .or(cfg.forced_profile.as_deref())
                .or(ds.member_profiles.get(&play.member).map(String::as_str))
                .unwrap_or(&cfg.default_profile);
            let need = profile_caps(profile).map(|caps| encode_shape(file, &caps).need);
            let need = match need {
                Some(Need::DirectPlay) => {
                    report.direct_plays += 1;
                    continue;
                }
                // An unknown profile is scored as a re-encode, never ready.
                None => Need::Reencode,
                Some(need) => need,
            };
            let hit = store
                .get_mut(&(play.file_id, profile.to_string()))
                .filter(|e| e.ready_at <= play.start)
                .map(|e| e.hit = true)
                .is_some();
            report.transcoding.add(hit);
            report
                .by_member
                .entry(play.member.clone())
                .or_default()
                .add(hit);
            report
                .by_class
                .entry(file.kind.label().to_string())
                .or_default()
                .add(hit);
            report
                .by_need
                .entry(need.label().to_string())
                .or_default()
                .add(hit);
            if hit {
                report.wait_secs_saved += match need {
                    Need::Remux => cfg.wait_secs_remux,
                    _ => cfg.wait_secs_reencode,
                };
            }
            sessions.push(Session {
                start: play.start,
                end: play.end + cfg.session_linger_secs,
                hit,
            });
        }
        t += DAY;
    }
    if report.nights > 0 {
        report.mean_bytes = bytes_sum / report.nights as f64;
    }
    for e in store.values().filter(|e| !e.hit) {
        report.pending_entries += 1;
        report.pending_bytes += e.bytes;
    }
    (report.cap_pressure_without, report.cap_pressure_with) =
        count_pressure(&mut sessions, cfg.max_sessions);
    report
}

/// The same replay at each budget, in the order given.
pub fn sweep(
    ds: &Dataset,
    predictor: &dyn Predictor,
    cfg: &ReplayConfig,
    budgets_gb: &[u64],
) -> Vec<Report> {
    budgets_gb
        .iter()
        .map(|gb| {
            let cfg = ReplayConfig {
                budget_bytes: gb * GB,
                ..cfg.clone()
            };
            replay(ds, predictor, &cfg)
        })
        .collect()
}

fn run(ds: &Dataset, pcfg: &PredictConfig, cfg: &ReplayConfig) -> Report {
    replay(ds, &RankPredictor { cfg: pcfg.clone() }, cfg)
}

/// Each signal's contribution: the replay with every signal, with each one
/// removed, and with each one alone. `Habit` only scales the others and
/// `External` has no data in a replay, so neither is run alone.
pub fn ablation(ds: &Dataset, pcfg: &PredictConfig, cfg: &ReplayConfig) -> Vec<(String, Report)> {
    let mut rows = vec![("all signals".to_string(), run(ds, pcfg, cfg))];
    let live: Vec<Signal> = Signal::ALL
        .into_iter()
        .filter(|s| *s != Signal::External && !pcfg.disabled.contains(s))
        .collect();
    for s in &live {
        let mut without = pcfg.clone();
        without.disabled.insert(*s);
        rows.push((format!("without {}", s.label()), run(ds, &without, cfg)));
    }
    for s in live.iter().filter(|s| **s != Signal::Habit) {
        let mut alone = pcfg.clone();
        alone.disabled = Signal::ALL.into_iter().filter(|o| o != s).collect();
        rows.push((format!("only {}", s.label()), run(ds, &alone, cfg)));
    }
    rows
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TuneStep {
    pub param: &'static str,
    pub value: f64,
    pub hit_rate: f64,
    pub chosen: bool,
}

type Setter = fn(&mut PredictConfig, f64);

const TUNE_GRID: &[(&str, &[f64], Setter)] = &[
    ("horizon_days", &[1.0, 2.0, 3.0, 5.0], |c, v| {
        c.horizon_days = v
    }),
    ("next_ep_max_ahead", &[1.0, 2.0, 4.0, 6.0], |c, v| {
        c.next_ep_max_ahead = v as usize
    }),
    ("next_ep_follow_days", &[7.0, 21.0, 42.0], |c, v| {
        c.next_ep_follow_days = v
    }),
    ("new_movie_base", &[0.02, 0.08, 0.2], |c, v| {
        c.new_movie_base = v
    }),
    ("retention_bonus", &[1.0, 1.25, 2.0], |c, v| {
        c.retention_bonus = v
    }),
    ("max_age_days", &[7.0, 14.0, 30.0], |c, v| {
        c.max_age_days = v
    }),
];

/// One pass of coordinate search over a small grid, maximising the hit rate
/// (ties: fewer wasted bytes, then the earlier value). It sees only `ds`, so
/// hand it the tuning side of the split.
pub fn tune(
    ds: &Dataset,
    base: &PredictConfig,
    cfg: &ReplayConfig,
) -> (PredictConfig, Vec<TuneStep>) {
    let mut best = base.clone();
    let mut steps = Vec::new();
    for (param, values, set) in TUNE_GRID {
        let mut winner: Option<(f64, u64, f64)> = None;
        let first = steps.len();
        for value in *values {
            let mut trial = best.clone();
            set(&mut trial, *value);
            let r = run(ds, &trial, cfg);
            let rate = r.hit_rate().unwrap_or(0.0);
            let better = winner.is_none_or(|(w_rate, w_waste, _)| {
                rate > w_rate || (rate == w_rate && r.wasted_bytes < w_waste)
            });
            if better {
                winner = Some((rate, r.wasted_bytes, *value));
            }
            steps.push(TuneStep {
                param,
                value: *value,
                hit_rate: rate,
                chosen: false,
            });
        }
        if let Some((_, _, value)) = winner {
            set(&mut best, value);
            for s in &mut steps[first..] {
                s.chosen = s.value == value;
            }
        }
    }
    (best, steps)
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};

    use super::super::predict::testkit::{D, T0, direct, episode, movie, play};
    use super::super::predict::{PROFILE_APPLE_NATIVE, PlaySource};
    use super::super::synth::{Household, SynthConfig, generate};
    use super::*;

    /// Midnight UTC, so with the default 02:00 window nights fall at +2h.
    const DAY0: Ts = (T0 / D) * D;

    fn evening(day: Ts, slot: Ts) -> Ts {
        DAY0 + day * D + 20 * 3600 + slot * 3000
    }

    /// One member watching one episode of a ten-episode season each evening.
    fn nightly_viewer(days: Ts) -> Dataset {
        let files = (1..=40)
            .map(|e| episode(e, 1, 1, e, DAY0 - 50 * D))
            .collect();
        let plays = (0..days)
            .map(|d| play("m1", d + 1, evening(d, 1), true))
            .collect();
        Dataset {
            files,
            plays,
            ..Dataset::default()
        }
    }

    fn roomy() -> ReplayConfig {
        ReplayConfig {
            budget_bytes: 1000 * GB,
            ..ReplayConfig::default()
        }
    }

    #[test]
    fn night_boundaries_honour_the_hour_and_the_offset() {
        assert_eq!(night_at_or_after(DAY0, 2, 0), DAY0 + 7200);
        assert_eq!(night_at_or_after(DAY0 + 7200, 2, 0), DAY0 + 7200);
        assert_eq!(night_at_or_after(DAY0 + 7201, 2, 0), DAY0 + D + 7200);
        // 02:00 at UTC-5 is 07:00 UTC.
        assert_eq!(night_at_or_after(DAY0, 2, -5 * 3600), DAY0 + 7 * 3600);
    }

    #[test]
    fn a_steady_viewer_is_served_from_the_second_night_on() {
        let ds = nightly_viewer(20);
        let r = replay(&ds, &RankPredictor::default(), &roomy());
        // The first play precedes the first window; nothing is known before it.
        assert_eq!(r.transcoding.plays, 19);
        assert_eq!(r.transcoding.hits, 19);
        assert_eq!(r.hit_rate(), Some(1.0));
        assert_eq!(r.by_class["episode"], r.transcoding);
        assert_eq!(r.by_member["m1"], r.transcoding);
        assert_eq!(r.by_need["reencode"], r.transcoding);
        assert_eq!(r.direct_plays, 0);
        assert_eq!(r.budget_violations, 0);
        assert!((r.wait_secs_saved - 19.0 * 12.0).abs() < 1e-9);
    }

    #[test]
    fn plays_that_direct_play_are_not_scored_and_nothing_is_encoded_for_them() {
        let mut ds = nightly_viewer(20);
        ds.files = ds.files.into_iter().map(direct).collect();
        let r = replay(&ds, &RankPredictor::default(), &roomy());
        assert_eq!(r.transcoding, Tally::default());
        assert_eq!(
            r.hit_rate(),
            None,
            "no transcoding plays is not a 0% hit rate"
        );
        assert_eq!(r.direct_plays, 19);
        assert_eq!((r.jobs, r.encoded_bytes), (0, 0));
    }

    #[test]
    fn a_zero_budget_hits_nothing_and_says_so() {
        let cfg = ReplayConfig {
            budget_bytes: 0,
            ..ReplayConfig::default()
        };
        let r = replay(&nightly_viewer(20), &RankPredictor::default(), &cfg);
        assert_eq!((r.transcoding.plays, r.transcoding.hits), (19, 0));
        assert_eq!(r.hit_rate(), Some(0.0));
        assert_eq!(r.peak_bytes, 0);
    }

    #[test]
    fn the_store_never_exceeds_the_budget_and_bigger_budgets_do_not_hurt() {
        let ds = generate(&SynthConfig {
            weeks: 8,
            ..SynthConfig::default()
        });
        let reports = sweep(
            &ds,
            &RankPredictor::default(),
            &ReplayConfig::default(),
            &[5, 20, 80],
        );
        for r in &reports {
            assert_eq!(r.budget_violations, 0);
            assert!(r.peak_bytes <= r.budget_bytes);
            assert!(r.mean_bytes <= r.peak_bytes as f64);
        }
        assert!(reports[0].transcoding.hits < reports[2].transcoding.hits);
        assert_eq!(reports[0].transcoding.plays, reports[2].transcoding.plays);
    }

    #[test]
    fn an_encode_too_long_for_the_window_is_not_ready_and_capacity_limits_jobs() {
        // One hour of window at 1x fits one 40-minute episode a night.
        let cfg = ReplayConfig {
            window_hours: 1.0,
            speed: 1.0,
            ..roomy()
        };
        let r = replay(&nightly_viewer(20), &RankPredictor::default(), &cfg);
        assert_eq!(r.jobs, r.nights, "one job a night");
        assert_eq!(r.transcoding.hits, 19, "and it is the right one");
        // No window at all: nothing is ever encoded.
        let none = ReplayConfig {
            window_hours: 0.0,
            ..roomy()
        };
        let r = replay(&nightly_viewer(20), &RankPredictor::default(), &none);
        assert_eq!((r.jobs, r.transcoding.hits), (0, 0));
    }

    #[test]
    fn a_play_during_the_window_misses_an_encode_that_is_not_finished() {
        // The member watches at 02:10, ten minutes into the window, while the
        // 40-minute episode (20 minutes at 2x) is still encoding.
        let mut ds = nightly_viewer(1);
        ds.plays = (0..10)
            .map(|d| play("m1", d + 1, DAY0 + d * D + 7200 + 600 + 2400, true))
            .collect();
        let r = replay(&ds, &RankPredictor::default(), &roomy());
        assert!(r.transcoding.plays >= 8);
        // Only an episode encoded on an EARLIER night can be ready.
        let ahead_one = RankPredictor {
            cfg: PredictConfig {
                next_ep_max_ahead: 1,
                ..PredictConfig::default()
            },
        };
        let r1 = replay(&ds, &ahead_one, &roomy());
        assert_eq!(r1.transcoding.hits, 0);
        assert!(r.transcoding.hits > 0);
    }

    #[test]
    fn unwatched_encodes_are_counted_as_waste() {
        // Three episodes watched, then the member stops for good; a later
        // unrelated play keeps the replay running while the store ages.
        let mut ds = nightly_viewer(3);
        ds.files.push(direct(movie(900, DAY0 - 50 * D)));
        ds.plays.push(play("m2", 900, evening(120, 0), true));
        let r = replay(&ds, &RankPredictor::default(), &roomy());
        assert!(r.wasted_entries >= 1, "{r:?}");
        assert!(r.wasted_bytes > 0);
        assert_eq!(
            r.pending_entries, 0,
            "everything aged out long before the end"
        );
        assert!(r.encoded_bytes >= r.wasted_bytes);
    }

    #[test]
    fn entries_still_unplayed_at_the_end_are_pending_not_wasted() {
        let r = replay(&nightly_viewer(5), &RankPredictor::default(), &roomy());
        assert!(r.pending_entries > 0);
        assert!(r.pending_bytes > 0);
    }

    #[test]
    fn cap_pressure_counts_plays_arriving_with_every_slot_taken() {
        // Six members start the same episode within the same half hour, on
        // nine evenings running. With four slots, the fifth and sixth arrive
        // to a full transcoder.
        let files = (1..=40)
            .map(|e| episode(e, 1, 1, e, DAY0 - 50 * D))
            .collect();
        let mut plays = Vec::new();
        for d in 0..9 {
            for m in 0..6 {
                let mut p = play(&format!("m{m}"), d + 1, evening(d, 1) + m * 60, true);
                p.start = evening(d, 0) + m * 60;
                plays.push(p);
            }
        }
        plays.sort_by_key(|p| p.start);
        let ds = Dataset {
            files,
            plays,
            ..Dataset::default()
        };
        let r = replay(&ds, &RankPredictor::default(), &roomy());
        assert_eq!(r.transcoding.plays, 48);
        assert_eq!(r.cap_pressure_without, 16, "two a night over eight nights");
        assert_eq!(r.transcoding.hits, 48);
        assert_eq!(
            r.cap_pressure_with, 0,
            "served from the store, no slot used"
        );
        let none = ReplayConfig {
            budget_bytes: 0,
            ..ReplayConfig::default()
        };
        let cold = replay(&ds, &RankPredictor::default(), &none);
        assert_eq!(cold.cap_pressure_with, cold.cap_pressure_without);
    }

    /// Passes everything on to the real predictor, after checking that
    /// nothing it was shown is at or after the moment it is asked about.
    struct Watchful {
        inner: RankPredictor,
        calls: Cell<u64>,
        seen: Cell<usize>,
    }

    impl Predictor for Watchful {
        fn plan(&self, input: &PredictInput) -> Plan {
            for e in input.history {
                assert!(e.start < input.now, "shown a play that had not begun");
                assert!(e.end < input.now, "shown how a running play ends");
            }
            for f in input.files {
                assert!(f.added_at < input.now, "shown a file not yet added");
            }
            for e in input.store {
                assert!(e.created_at < input.now);
            }
            self.calls.set(self.calls.get() + 1);
            self.seen.set(self.seen.get().max(input.history.len()));
            self.inner.plan(input)
        }
    }

    fn watchful() -> Watchful {
        Watchful {
            inner: RankPredictor::default(),
            calls: Cell::new(0),
            seen: Cell::new(0),
        }
    }

    #[test]
    fn the_predictor_is_never_shown_an_event_at_or_after_the_night() {
        let mut ds = generate(&SynthConfig {
            weeks: 6,
            ..SynthConfig::default()
        });
        // Plays that straddle a window, and one that begins exactly on it.
        let night = night_at_or_after(ds.first_event().unwrap() + 9 * D, 2, 0);
        let mut across = play("m1", ds.files[0].file_id, night + 1800, true);
        across.start = night - 1800;
        let mut on_it = play("m1", ds.files[1].file_id, night + 2400, true);
        on_it.start = night;
        ds.plays.extend([across, on_it]);
        ds.plays.sort_by_key(|p| p.start);
        let w = watchful();
        let r = replay(&ds, &w, &ReplayConfig::default());
        assert!(w.calls.get() >= 40, "ran every night");
        assert!(w.seen.get() > 100, "and was shown real history");
        assert!(w.seen.get() < ds.plays.len(), "but never all of it");
        assert!(r.transcoding.plays > 0);
    }

    #[test]
    #[should_panic(expected = "shown a play that had not begun")]
    fn the_lookahead_guard_fires_when_handed_the_future() {
        let ds = nightly_viewer(5);
        let w = watchful();
        w.plan(&PredictInput {
            now: evening(2, 0),
            files: &ds.files,
            history: &ds.plays,
            member_profiles: &BTreeMap::new(),
            default_profile: PROFILE_WEB_H264,
            store: &[],
            external: &[],
            budget_bytes: GB,
            capacity_video_secs: 3600.0,
        });
    }

    /// Records every plan the real predictor makes, by night.
    struct Recording {
        inner: RankPredictor,
        plans: RefCell<Vec<(Ts, Plan)>>,
    }

    impl Predictor for Recording {
        fn plan(&self, input: &PredictInput) -> Plan {
            let plan = self.inner.plan(input);
            self.plans.borrow_mut().push((input.now, plan.clone()));
            plan
        }
    }

    fn plans_of(ds: &Dataset) -> Vec<(Ts, Plan)> {
        let rec = Recording {
            inner: RankPredictor::default(),
            plans: RefCell::new(Vec::new()),
        };
        replay(ds, &rec, &ReplayConfig::default());
        rec.plans.into_inner()
    }

    #[test]
    fn what_happens_later_cannot_change_an_earlier_plan() {
        let ds = generate(&SynthConfig {
            weeks: 8,
            ..SynthConfig::default()
        });
        let cut = holdout_cutoff(&ds, 3, &ReplayConfig::default()).unwrap();
        // Rewrite everything from the cutoff night on: other files, other
        // endings, and no new arrivals.
        let mut altered = ds.clone();
        let n = altered.files.len();
        for p in altered.plays.iter_mut().filter(|p| p.start >= cut) {
            p.file_id = altered.files[(p.file_id as usize * 7 + 3) % n].file_id;
            p.completed = !p.completed;
        }
        altered.files.retain(|f| f.added_at < cut);
        assert_ne!(altered, ds);
        let (real, other) = (plans_of(&ds), plans_of(&altered));
        let upto = real.iter().filter(|(t, _)| *t <= cut).count();
        assert!(upto > 20 && upto < real.len());
        assert_eq!(real[..upto], other[..upto], "the nights up to the cutoff");
        assert_ne!(
            real[upto..],
            other[upto..],
            "and the rewrite did matter after"
        );
    }

    #[test]
    fn score_from_grades_only_the_held_out_weeks_with_a_warm_store() {
        let ds = nightly_viewer(40);
        let cfg = roomy();
        let cut = holdout_cutoff(&ds, 2, &cfg).unwrap();
        assert_eq!(cut, night_at_or_after(evening(39, 1), 2, 0) - 14 * D);
        let held = ReplayConfig {
            score_from: Some(cut),
            ..cfg.clone()
        };
        let r = replay(&ds, &RankPredictor::default(), &held);
        assert_eq!(r.nights, 14);
        assert_eq!(r.transcoding.plays, 14);
        assert_eq!(
            r.transcoding.hits, 14,
            "warm: the first held-out night hits"
        );
        // The tuning side and the held-out side partition the plays.
        let mut train = ds.clone();
        train.truncate_before(cut);
        let t = replay(&train, &RankPredictor::default(), &cfg);
        assert_eq!(t.transcoding.plays + r.transcoding.plays, 39);
    }

    #[test]
    fn a_logged_profile_decides_the_play_and_teaches_the_predictor() {
        // The member is assumed to be on the web baseline, but every play was
        // logged from an Apple client, where this HEVC file is a remux.
        let mut ds = nightly_viewer(20);
        for p in &mut ds.plays {
            p.profile = Some(PROFILE_APPLE_NATIVE.to_string());
            p.source = PlaySource::TranscodeLog;
        }
        let r = replay(&ds, &RankPredictor::default(), &roomy());
        assert_eq!(r.by_need["remux"].plays, 19);
        assert!(r.transcoding.hits >= 18, "{r:?}");
        // Forcing a profile does not overrule what was logged.
        let forced = ReplayConfig {
            forced_profile: Some(PROFILE_WEB_H264.to_string()),
            ..roomy()
        };
        let f = replay(&ds, &RankPredictor::default(), &forced);
        assert_eq!(f.by_need["remux"].plays, 19);
    }

    #[test]
    fn the_assumed_profile_changes_what_counts_as_a_transcoding_play() {
        // H.264 in Matroska with AC-3: a remux on the web, and on Apple.
        // HEVC in MP4 with AAC: direct on Apple, a re-encode on the web.
        let mut ds = nightly_viewer(20);
        for f in &mut ds.files {
            f.container = Some("mov".into());
            f.video_codec_tag = Some("hvc1".into());
            f.audio[0].codec = Some("aac".into());
        }
        let web = replay(&ds, &RankPredictor::default(), &roomy());
        assert_eq!(web.transcoding.plays, 19);
        let apple = ReplayConfig {
            forced_profile: Some(PROFILE_APPLE_NATIVE.to_string()),
            ..roomy()
        };
        let r = replay(&ds, &RankPredictor::default(), &apple);
        assert_eq!((r.transcoding.plays, r.direct_plays, r.jobs), (0, 19, 0));
    }

    #[test]
    fn replay_is_deterministic() {
        let ds = generate(&SynthConfig {
            weeks: 6,
            ..SynthConfig::default()
        });
        let a = replay(&ds, &RankPredictor::default(), &ReplayConfig::default());
        let b = replay(&ds, &RankPredictor::default(), &ReplayConfig::default());
        assert_eq!(a, b);
    }

    #[test]
    fn ablation_reports_every_signal_with_and_without() {
        let ds = generate(&SynthConfig {
            weeks: 6,
            ..SynthConfig::default()
        });
        let rows = ablation(&ds, &PredictConfig::default(), &ReplayConfig::default());
        let labels: Vec<&str> = rows.iter().map(|r| r.0.as_str()).collect();
        assert_eq!(labels[0], "all signals");
        assert!(labels.contains(&"without next_episode") && labels.contains(&"only next_episode"));
        assert!(labels.contains(&"without habit") && !labels.contains(&"only habit"));
        assert_eq!(rows.len(), 1 + 6 + 5);
        let rate = |l: &str| {
            rows.iter()
                .find(|r| r.0 == l)
                .unwrap()
                .1
                .hit_rate()
                .unwrap()
        };
        assert!(rate("without next_episode") < rate("all signals"));
        // Every row scores the same plays.
        assert!(
            rows.iter()
                .all(|r| r.1.transcoding.plays == rows[0].1.transcoding.plays)
        );
    }

    #[test]
    fn tuning_never_scores_worse_than_where_it_started() {
        let ds = generate(&SynthConfig {
            weeks: 6,
            ..SynthConfig::default()
        });
        let cfg = ReplayConfig {
            budget_bytes: 20 * GB,
            ..ReplayConfig::default()
        };
        let base = PredictConfig::default();
        let (tuned, steps) = tune(&ds, &base, &cfg);
        let before = run(&ds, &base, &cfg).hit_rate().unwrap();
        let after = run(&ds, &tuned, &cfg).hit_rate().unwrap();
        assert!(after >= before, "{after} < {before}");
        assert_eq!(steps.iter().filter(|s| s.chosen).count(), TUNE_GRID.len());
        assert_eq!(tune(&ds, &base, &cfg).0, tuned, "deterministic");
    }

    #[test]
    fn an_unpredictable_household_scores_low_and_is_reported_as_such() {
        let weeks = 10;
        let cfg = ReplayConfig {
            budget_bytes: 50 * GB,
            ..ReplayConfig::default()
        };
        let score = |household| {
            let ds = generate(&SynthConfig {
                household,
                weeks,
                ..SynthConfig::default()
            });
            replay(&ds, &RankPredictor::default(), &cfg)
        };
        let steady = score(Household::Predictable);
        let chaos = score(Household::Unpredictable);
        assert!(chaos.transcoding.plays > 100);
        let (steady, chaos) = (steady.hit_rate().unwrap(), chaos.hit_rate().unwrap());
        assert!(chaos < 0.10, "random picks cannot be predicted: {chaos}");
        assert!(steady > 0.40, "habits can: {steady}");
    }
}
