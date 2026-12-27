//! The results that may leave the house.
//!
//! Viewing history stays on the NAS. [`summarize`] tunes the predictor on all
//! but the most recent weeks, grades the held-out weeks once, and returns
//! [`Results`]: totals and rates only. The struct is the allow-list. It has no
//! field that could hold a member label, a file or show id, a path, a title or
//! a time of day, and a rate or split resting on fewer than [`MIN_PLAYS`]
//! plays is left out.

use serde::Serialize;

use super::history::Dataset;
use super::predict::{PROFILES, PredictConfig};
use super::replay::{
    GB, RankPredictor, ReplayConfig, Report, SWEEP_GB, Tally, ablation, holdout_cutoff, replay,
    tune,
};

/// No rate, and no split, is reported on fewer plays than this.
pub const MIN_PLAYS: u64 = 10;
/// The history must cover the held-out weeks and at least this many more.
pub const MIN_TUNING_WEEKS: u64 = 2;
pub const RESULTS_SCHEMA: u32 = 1;

const WEEK: i64 = 7 * 86_400;

#[derive(Debug, Clone, PartialEq)]
pub struct SummaryOptions {
    pub holdout_weeks: u32,
    /// The budget tuned at, and used for the profile bounds and signal table.
    pub budget_gb: u64,
    pub sweep_gb: Vec<u64>,
    pub replay: ReplayConfig,
    /// The dataset is a synthetic household: say so in the results.
    pub synthetic: bool,
    /// Skip the per-signal table (a dozen more replays).
    pub skip_signals: bool,
}

impl Default for SummaryOptions {
    fn default() -> Self {
        SummaryOptions {
            holdout_weeks: 4,
            budget_gb: 100,
            sweep_gb: SWEEP_GB.to_vec(),
            replay: ReplayConfig::default(),
            synthetic: false,
            skip_signals: false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Ok,
    /// Not enough history for a rate; `reason` says what is missing.
    TooSmall,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct HistoryTotals {
    pub weeks_covered: u64,
    pub holdout_weeks: u32,
    pub plays: u64,
    pub video_files: u64,
    pub members: u64,
    /// Plays whose client caps were recorded (from `plays.jsonl`); the rest
    /// are scored with an assumed profile.
    pub plays_with_recorded_profile: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Assumptions {
    pub window_start_hour: i64,
    pub window_hours: f64,
    pub encode_speed: f64,
    pub wait_secs_reencode: f64,
    pub wait_secs_remux: f64,
    pub max_sessions: u64,
    pub min_plays_for_a_rate: u64,
}

/// The settings the tuning side chose, and how it scored there.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Tuned {
    pub budget_gb: u64,
    pub horizon_days: f64,
    pub next_ep_max_ahead: u64,
    pub next_ep_follow_days: f64,
    pub new_movie_base: f64,
    pub retention_bonus: f64,
    pub max_age_days: f64,
    pub tuning_transcoding_plays: u64,
    pub tuning_hit_rate: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Rate {
    pub plays: u64,
    pub ready: u64,
    pub hit_rate: f64,
}

/// Episodes against movies. Present only when both have [`MIN_PLAYS`] plays;
/// otherwise the two are merged into the row's total.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ClassSplit {
    pub episode: Rate,
    pub movie: Rate,
}

/// Video re-encodes against copy-remuxes, under the same rule.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct NeedSplit {
    pub reencode: Rate,
    pub remux: Rate,
}

/// The held-out weeks at one disk budget.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct BudgetRow {
    pub budget_gb: u64,
    pub nights: u64,
    pub plays: u64,
    pub direct_plays: u64,
    pub transcoding_plays: u64,
    pub ready: u64,
    pub hit_rate: Option<f64>,
    pub by_class: Option<ClassSplit>,
    pub by_need: Option<NeedSplit>,
    pub peak_gb: f64,
    pub mean_gb: f64,
    pub encoded_gb_per_night: f64,
    pub busiest_night_gb: f64,
    pub jobs: u64,
    pub wasted_encodes: u64,
    pub wasted_gb: f64,
    pub unplayed_at_end: u64,
    pub unplayed_at_end_gb: f64,
    pub cap_pressure_without: u64,
    pub cap_pressure_with: u64,
    pub wait_secs_saved: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ProfileRow {
    /// One of the named stand-in profiles; never a member's.
    pub profile: &'static str,
    pub transcoding_plays: u64,
    pub hit_rate: f64,
}

/// The held-out score if every member played with one client profile: which
/// device a play used is not recorded, and these bracket the answer.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ProfileBounds {
    pub budget_gb: u64,
    pub lowest_hit_rate: f64,
    pub highest_hit_rate: f64,
    pub assumed: Vec<ProfileRow>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SignalRow {
    /// A fixed label: "all signals", `"without <signal>"`, `"only <signal>"`.
    pub signals: String,
    pub hit_rate: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Results {
    pub schema: u32,
    pub kind: &'static str,
    /// True for a generated household: the numbers then exercise the code
    /// and are not a result.
    pub synthetic: bool,
    pub status: Status,
    pub reason: Option<String>,
    pub history: HistoryTotals,
    pub assumptions: Assumptions,
    pub tuned: Option<Tuned>,
    /// One row per budget, held-out weeks only.
    pub held_out: Vec<BudgetRow>,
    pub profile_bounds: Option<ProfileBounds>,
    /// Each signal's contribution, measured on the tuning side.
    pub signals: Vec<SignalRow>,
}

fn round(v: f64, places: i32) -> f64 {
    let k = 10f64.powi(places);
    (v * k).round() / k
}

fn gb(bytes: f64) -> f64 {
    round(bytes / GB as f64, 1)
}

fn rate(t: &Tally) -> Option<Rate> {
    (t.plays >= MIN_PLAYS).then(|| Rate {
        plays: t.plays,
        ready: t.hits,
        hit_rate: round(t.hits as f64 / t.plays as f64, 4),
    })
}

fn hit_rate(t: &Tally) -> Option<f64> {
    rate(t).map(|r| r.hit_rate)
}

fn pair(map: &std::collections::BTreeMap<String, Tally>, a: &str, b: &str) -> Option<(Rate, Rate)> {
    let get = |k: &str| rate(&map.get(k).copied().unwrap_or_default());
    Some((get(a)?, get(b)?))
}

fn budget_row(r: &Report) -> BudgetRow {
    BudgetRow {
        budget_gb: r.budget_bytes / GB,
        nights: r.nights,
        plays: r.plays,
        direct_plays: r.direct_plays,
        transcoding_plays: r.transcoding.plays,
        ready: r.transcoding.hits,
        hit_rate: hit_rate(&r.transcoding),
        by_class: pair(&r.by_class, "episode", "movie")
            .map(|(episode, movie)| ClassSplit { episode, movie }),
        by_need: pair(&r.by_need, "reencode", "remux")
            .map(|(reencode, remux)| NeedSplit { reencode, remux }),
        peak_gb: gb(r.peak_bytes as f64),
        mean_gb: gb(r.mean_bytes),
        encoded_gb_per_night: gb(r.encoded_bytes_per_night()),
        busiest_night_gb: gb(r.max_night_encoded_bytes as f64),
        jobs: r.jobs,
        wasted_encodes: r.wasted_entries,
        wasted_gb: gb(r.wasted_bytes as f64),
        unplayed_at_end: r.pending_entries,
        unplayed_at_end_gb: gb(r.pending_bytes as f64),
        cap_pressure_without: r.cap_pressure_without,
        cap_pressure_with: r.cap_pressure_with,
        wait_secs_saved: round(r.wait_secs_saved, 0),
    }
}

/// Tune, grade the held-out weeks, and reduce everything to totals.
/// `progress` is told what is running (for stderr; it is never part of the
/// results).
pub fn summarize(ds: &Dataset, opts: &SummaryOptions, progress: &dyn Fn(&str)) -> Results {
    let members: std::collections::BTreeSet<&str> =
        ds.plays.iter().map(|p| p.member.as_str()).collect();
    let span = match (ds.first_event(), ds.last_event()) {
        (Some(first), Some(last)) => (last - first).max(0),
        _ => 0,
    };
    let rcfg = ReplayConfig {
        budget_bytes: opts.budget_gb * GB,
        score_from: None,
        forced_profile: None,
        ..opts.replay.clone()
    };
    let mut out = Results {
        schema: RESULTS_SCHEMA,
        kind: "preencode-grade",
        synthetic: opts.synthetic,
        status: Status::TooSmall,
        reason: None,
        history: HistoryTotals {
            weeks_covered: (span / WEEK) as u64,
            holdout_weeks: opts.holdout_weeks,
            plays: ds.plays.len() as u64,
            video_files: ds.files.len() as u64,
            members: members.len() as u64,
            plays_with_recorded_profile: ds
                .plays
                .iter()
                .filter(|p| p.profile.as_deref().is_some_and(|k| ds.profiles.is_real(k)))
                .count() as u64,
        },
        assumptions: Assumptions {
            window_start_hour: rcfg.window_start_hour,
            window_hours: rcfg.window_hours,
            encode_speed: rcfg.speed,
            wait_secs_reencode: rcfg.wait_secs_reencode,
            wait_secs_remux: rcfg.wait_secs_remux,
            max_sessions: rcfg.max_sessions as u64,
            min_plays_for_a_rate: MIN_PLAYS,
        },
        tuned: None,
        held_out: Vec::new(),
        profile_bounds: None,
        signals: Vec::new(),
    };
    let need_weeks = u64::from(opts.holdout_weeks) + MIN_TUNING_WEEKS;
    let cut = holdout_cutoff(ds, opts.holdout_weeks, &rcfg);
    let (Some(cut), true) = (cut, out.history.weeks_covered >= need_weeks) else {
        out.reason = Some(format!(
            "the history covers {} weeks; {need_weeks} are needed ({} held out and {MIN_TUNING_WEEKS} to tune on)",
            out.history.weeks_covered, opts.holdout_weeks
        ));
        return out;
    };
    let mut train = ds.clone();
    train.truncate_before(cut);
    let held = ReplayConfig {
        score_from: Some(cut),
        ..rcfg.clone()
    };

    // How many held-out plays would transcode does not depend on the budget
    // or the settings, so it is known before anything is tuned.
    progress("counting the held-out plays");
    let untuned = RankPredictor {
        cfg: PredictConfig {
            tz_offset_secs: ds.tz_offset_secs,
            ..PredictConfig::default()
        },
    };
    let probe = replay(ds, &untuned, &held);
    if probe.transcoding.plays < MIN_PLAYS {
        out.reason = Some(format!(
            "fewer than {MIN_PLAYS} plays in the held-out weeks would have transcoded; no rate is given on so few"
        ));
        return out;
    }

    progress("tuning on the earlier weeks");
    let (pcfg, _) = tune(&train, &untuned.cfg, &rcfg);
    let predictor = RankPredictor { cfg: pcfg.clone() };
    let tuning = replay(&train, &predictor, &rcfg);
    out.tuned = Some(Tuned {
        budget_gb: opts.budget_gb,
        horizon_days: pcfg.horizon_days,
        next_ep_max_ahead: pcfg.next_ep_max_ahead as u64,
        next_ep_follow_days: pcfg.next_ep_follow_days,
        new_movie_base: pcfg.new_movie_base,
        retention_bonus: pcfg.retention_bonus,
        max_age_days: pcfg.max_age_days,
        tuning_transcoding_plays: tuning.transcoding.plays,
        tuning_hit_rate: hit_rate(&tuning.transcoding),
    });

    for budget in &opts.sweep_gb {
        progress(&format!("grading the held-out weeks at {budget} GB"));
        let cfg = ReplayConfig {
            budget_bytes: budget * GB,
            ..held.clone()
        };
        out.held_out.push(budget_row(&replay(ds, &predictor, &cfg)));
    }

    progress("bounding the unrecorded client profiles");
    let assumed: Vec<ProfileRow> = PROFILES
        .iter()
        .filter_map(|profile| {
            let cfg = ReplayConfig {
                forced_profile: Some((*profile).to_string()),
                ..held.clone()
            };
            let r = replay(ds, &predictor, &cfg);
            Some(ProfileRow {
                profile,
                transcoding_plays: r.transcoding.plays,
                hit_rate: hit_rate(&r.transcoding)?,
            })
        })
        .collect();
    if !assumed.is_empty() {
        let rates = || assumed.iter().map(|r| r.hit_rate);
        out.profile_bounds = Some(ProfileBounds {
            budget_gb: opts.budget_gb,
            lowest_hit_rate: rates().fold(f64::INFINITY, f64::min),
            highest_hit_rate: rates().fold(f64::NEG_INFINITY, f64::max),
            assumed,
        });
    }

    if !opts.skip_signals {
        progress("measuring each signal on the earlier weeks");
        out.signals = ablation(&train, &pcfg, &rcfg)
            .into_iter()
            .filter_map(|(signals, r)| {
                Some(SignalRow {
                    signals,
                    hit_rate: hit_rate(&r.transcoding)?,
                })
            })
            .collect();
    }
    out.status = Status::Ok;
    out
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use serde_json::Value;

    use super::super::predict::testkit::{D, T0, direct, episode, movie, play};
    use super::super::synth::{Household, SynthConfig, generate};
    use super::*;

    fn quiet(_: &str) {}

    fn synthetic(weeks: u32, household: Household) -> Dataset {
        generate(&SynthConfig {
            weeks,
            household,
            ..SynthConfig::default()
        })
    }

    fn fast() -> SummaryOptions {
        SummaryOptions {
            sweep_gb: vec![25, 100],
            skip_signals: true,
            synthetic: true,
            ..SummaryOptions::default()
        }
    }

    /// Every object key anywhere in `v`.
    fn keys(v: &Value, out: &mut BTreeSet<String>) {
        match v {
            Value::Object(map) => {
                for (k, v) in map {
                    out.insert(k.clone());
                    keys(v, out);
                }
            }
            Value::Array(items) => items.iter().for_each(|v| keys(v, out)),
            _ => {}
        }
    }

    /// The whole vocabulary of the results file. A new field has to be added
    /// here, by someone who has thought about whether it may leave the house.
    const ALLOWED_KEYS: &[&str] = &[
        "schema",
        "kind",
        "synthetic",
        "status",
        "reason",
        "history",
        "assumptions",
        "tuned",
        "held_out",
        "profile_bounds",
        "signals",
        "weeks_covered",
        "holdout_weeks",
        "plays",
        "video_files",
        "members",
        "plays_with_recorded_profile",
        "window_start_hour",
        "window_hours",
        "encode_speed",
        "wait_secs_reencode",
        "wait_secs_remux",
        "max_sessions",
        "min_plays_for_a_rate",
        "budget_gb",
        "horizon_days",
        "next_ep_max_ahead",
        "next_ep_follow_days",
        "new_movie_base",
        "retention_bonus",
        "max_age_days",
        "tuning_transcoding_plays",
        "tuning_hit_rate",
        "nights",
        "direct_plays",
        "transcoding_plays",
        "ready",
        "hit_rate",
        "by_class",
        "by_need",
        "episode",
        "movie",
        "reencode",
        "remux",
        "peak_gb",
        "mean_gb",
        "encoded_gb_per_night",
        "busiest_night_gb",
        "jobs",
        "wasted_encodes",
        "wasted_gb",
        "unplayed_at_end",
        "unplayed_at_end_gb",
        "cap_pressure_without",
        "cap_pressure_with",
        "wait_secs_saved",
        "lowest_hit_rate",
        "highest_hit_rate",
        "assumed",
        "profile",
    ];

    #[test]
    fn the_results_use_only_the_allowed_fields() {
        let ds = synthetic(10, Household::Predictable);
        let mut opts = fast();
        opts.skip_signals = false;
        let r = summarize(&ds, &opts, &quiet);
        assert_eq!(r.status, Status::Ok);
        let json = serde_json::to_value(&r).unwrap();
        let mut seen = BTreeSet::new();
        keys(&json, &mut seen);
        let allowed: BTreeSet<String> = ALLOWED_KEYS.iter().map(|k| (*k).to_string()).collect();
        let extra: Vec<&String> = seen.difference(&allowed).collect();
        assert!(extra.is_empty(), "fields outside the allow-list: {extra:?}");
        // Every string value is a fixed word, never data.
        let text = serde_json::to_string(&r).unwrap();
        for label in ["m1", "m2", "m3", "m4"] {
            assert!(
                !text.contains(&format!("\"{label}\"")),
                "{label} in the results"
            );
        }
        assert!(!text.contains('/'), "something path-like in the results");
        assert_eq!(json["synthetic"], true);
        assert_eq!(json["kind"], "preencode-grade");
        assert_eq!(json["held_out"].as_array().unwrap().len(), 2);
        assert_eq!(json["history"]["members"], 4);
        assert!(json["signals"].as_array().unwrap().len() > 5);
        assert!(
            json["profile_bounds"]["lowest_hit_rate"].as_f64().unwrap()
                <= json["profile_bounds"]["highest_hit_rate"].as_f64().unwrap()
        );
    }

    #[test]
    fn the_held_out_rows_agree_with_a_plain_grade() {
        let ds = synthetic(10, Household::Predictable);
        let r = summarize(&ds, &fast(), &quiet);
        let row = &r.held_out[1];
        assert_eq!(row.budget_gb, 100);
        assert_eq!(row.nights, 28);
        assert!(row.transcoding_plays >= MIN_PLAYS);
        let rate = row.hit_rate.unwrap();
        assert!((rate - row.ready as f64 / row.transcoding_plays as f64).abs() < 1e-4);
        // The same plays are scored at every budget; a bigger store helps.
        assert_eq!(r.held_out[0].transcoding_plays, row.transcoding_plays);
        assert!(r.held_out[0].ready <= row.ready);
        assert!(row.peak_gb <= 100.0 && row.mean_gb <= row.peak_gb);
        let tuned = r.tuned.unwrap();
        assert_eq!(tuned.budget_gb, 100);
        assert!(tuned.tuning_hit_rate.unwrap() > 0.3);
    }

    #[test]
    fn a_short_history_says_so_and_gives_no_rate() {
        let ds = synthetic(5, Household::Predictable);
        let r = summarize(&ds, &fast(), &quiet);
        assert_eq!(r.status, Status::TooSmall);
        assert!(
            r.reason.as_deref().unwrap().contains("6 are needed"),
            "{:?}",
            r.reason
        );
        assert!(r.held_out.is_empty() && r.tuned.is_none() && r.profile_bounds.is_none());
        assert!(!serde_json::to_string(&r).unwrap().contains("\"hit_rate\""));
        // No plays at all.
        let empty = summarize(&Dataset::default(), &fast(), &quiet);
        assert_eq!(empty.status, Status::TooSmall);
        assert_eq!(empty.history.plays, 0);
    }

    /// Ten weeks of one member watching one episode an evening, plus
    /// `movies` movie plays in the held-out weeks.
    fn mostly_episodes(movies: i64, direct_play: bool) -> Dataset {
        let day0 = (T0 / D) * D;
        let mut files: Vec<_> = (1..=80)
            .map(|e| episode(e, 1, 1, e, day0 - 50 * D))
            .collect();
        files.extend((0..movies).map(|m| movie(900 + m, day0 - 50 * D)));
        if direct_play {
            files = files.into_iter().map(direct).collect();
        }
        let mut plays: Vec<_> = (0..70)
            .map(|d| play("m1", d + 1, day0 + d * D + 20 * 3600, true))
            .collect();
        plays.extend(
            (0..movies).map(|m| play("m1", 900 + m, day0 + (60 + m) * D + 15 * 3600, true)),
        );
        plays.sort_by_key(|p| p.start);
        Dataset {
            files,
            plays,
            ..Dataset::default()
        }
    }

    #[test]
    fn a_split_with_a_small_side_is_merged_into_the_total() {
        // Three movie plays: too few for a movie rate, so no split at all
        // (an episode rate beside the total would give the movies away).
        let few = summarize(&mostly_episodes(3, false), &fast(), &quiet);
        assert_eq!(few.status, Status::Ok);
        let row = &few.held_out[1];
        assert_eq!(row.transcoding_plays, 28 + 3);
        assert!(row.hit_rate.is_some());
        assert!(row.by_class.is_none());
        assert!(
            row.by_need.is_none(),
            "every play is a re-encode: nothing to split"
        );
        // Ten movie plays: both sides stand, and they add up to the total.
        let enough = summarize(&mostly_episodes(10, false), &fast(), &quiet);
        let row = &enough.held_out[1];
        let split = row.by_class.as_ref().unwrap();
        assert_eq!(split.movie.plays, 10);
        assert_eq!(
            split.episode.plays + split.movie.plays,
            row.transcoding_plays
        );
    }

    #[test]
    fn a_library_that_direct_plays_has_too_few_transcoding_plays_for_a_rate() {
        let r = summarize(&mostly_episodes(0, true), &fast(), &quiet);
        assert_eq!(r.status, Status::TooSmall);
        assert!(r.reason.unwrap().contains("would have transcoded"));
        assert!(r.held_out.is_empty());
    }

    #[test]
    fn an_unpredictable_household_reports_its_low_rate() {
        let r = summarize(&synthetic(10, Household::Unpredictable), &fast(), &quiet);
        assert_eq!(r.status, Status::Ok);
        assert!(r.held_out[1].hit_rate.unwrap() < 0.15);
    }
}
