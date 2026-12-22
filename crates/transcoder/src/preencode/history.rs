//! The watch-history export: its JSONL schema, and the dataset built from it.
//!
//! `scripts/export-watch-history.sh` writes the export on the NAS. It holds
//! pseudonymous member ids (`m1`, `m2`, ...), file ids, and technical facts
//! per file. No member names, titles or paths.
//!
//! One JSON object a line, told apart by `type`:
//!
//! ```text
//! {"type":"meta","schema":1,"exported_at":1766361600,"tz_offset_secs":-18000,"sources":["emerald_state"]}
//! {"type":"member","member":"m1","platforms":["tvos"]}
//! {"type":"file","file_id":7,"kind":"episode","show_id":3,"season":1,"episode":2,"added_at":1760000000,
//!  "container":"matroska","video_codec":"hevc","video_codec_tag":null,"video_profile":"Main 10",
//!  "video_height":2160,"hdr_format":"HDR10","duration_secs":3300,"size_bytes":9000000000,
//!  "audio":[{"codec":"eac3","channels":6,"language":"eng"}]}
//! {"type":"play","member":"m1","file_id":7,"at":1766000000,"position_secs":3290,"duration_secs":3300,
//!  "completed":true,"source":"emerald_state","profile":null}
//! {"type":"transcode","file_id":7,"profile":"web_h264","at":1766000000}
//! ```
//!
//! `transcode` lines are the pre-encode store's own session log, an optional
//! second input: the only record of which client caps a play really used.

use std::borrow::Cow;
use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::predict::{
    FileFacts, FileId, PROFILE_APPLE_NATIVE, PROFILE_WEB_H264, PlayEvent, PlaySource, Ts,
};

pub const SCHEMA: u32 = 1;

/// A play is taken to be no longer than this when deriving its start.
const MAX_PLAY_SECS: i64 = 6 * 3600;
/// A transcode-log line this close to a recorded play is that play.
const SAME_PLAY_SECS: i64 = 12 * 3600;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Record {
    Meta {
        schema: u32,
        exported_at: Ts,
        #[serde(default)]
        tz_offset_secs: i64,
        #[serde(default)]
        sources: Vec<String>,
    },
    Member {
        member: String,
        /// `device_tokens.platform` values of the member's paired devices.
        #[serde(default)]
        platforms: Vec<String>,
    },
    File(FileFacts),
    Play {
        member: String,
        file_id: FileId,
        /// Time of the last progress report (Emerald) or of the viewing
        /// being marked watched (Plex): the END of the play.
        at: Ts,
        #[serde(default)]
        position_secs: i64,
        #[serde(default)]
        duration_secs: Option<i64>,
        completed: bool,
        source: PlaySource,
        #[serde(default)]
        profile: Option<String>,
    },
    Transcode {
        file_id: FileId,
        profile: String,
        at: Ts,
    },
}

#[derive(Debug, thiserror::Error)]
pub enum HistoryError {
    #[error("line {line}: {source}")]
    Parse {
        line: usize,
        source: serde_json::Error,
    },
    #[error("export schema {0} is not the supported schema {SCHEMA}")]
    Schema(u32),
}

/// Parse an export. Blank lines are skipped; anything else must be a record.
pub fn parse_jsonl(text: &str) -> Result<Vec<Record>, HistoryError> {
    let mut records = Vec::new();
    for (i, line) in text.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let record: Record = serde_json::from_str(line).map_err(|source| HistoryError::Parse {
            line: i + 1,
            source,
        })?;
        if let Record::Meta { schema, .. } = &record
            && *schema != SCHEMA
        {
            return Err(HistoryError::Schema(*schema));
        }
        records.push(record);
    }
    Ok(records)
}

pub fn to_jsonl(records: &[Record]) -> String {
    let mut out = String::new();
    for r in records {
        out.push_str(&serde_json::to_string(r).expect("records serialize"));
        out.push('\n');
    }
    out
}

/// The caps profile assumed for a member from the platforms of their paired
/// devices. A web session leaves no device row, so a member with an Apple
/// device may still play in a browser: this is a proxy, not a record.
pub fn profile_for_platforms(platforms: &[String]) -> &'static str {
    let apple = ["tvos", "ios", "ipados", "macos", "visionos"];
    if platforms
        .iter()
        .any(|p| apple.contains(&p.to_ascii_lowercase().as_str()))
    {
        PROFILE_APPLE_NATIVE
    } else {
        PROFILE_WEB_H264
    }
}

/// Everything the predictor and grader read.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Dataset {
    pub files: Vec<FileFacts>,
    /// Ordered by `(start, member, file_id)`.
    pub plays: Vec<PlayEvent>,
    pub member_profiles: BTreeMap<String, String>,
    pub tz_offset_secs: i64,
}

/// The member recorded for a transcode-log line no recorded play explains.
pub const UNKNOWN_MEMBER: &str = "unknown";

/// The databases keep when a play was last reported (`at`), not when it
/// began. A finished title is taken to have run its length, a part-watched one
/// to its position (an upper bound when it was resumed).
fn play_span(at: Ts, position_secs: i64, duration_secs: Option<i64>, completed: bool) -> (Ts, Ts) {
    let played = if completed {
        duration_secs.unwrap_or(position_secs)
    } else {
        position_secs
    };
    (at - played.clamp(0, MAX_PLAY_SECS), at)
}

impl Dataset {
    pub fn from_records(records: &[Record]) -> Dataset {
        let mut ds = Dataset::default();
        let durations: BTreeMap<FileId, Option<i64>> = records
            .iter()
            .filter_map(|r| match r {
                Record::File(f) => Some((f.file_id, f.duration_secs)),
                _ => None,
            })
            .collect();
        let mut logged = Vec::new();
        for r in records {
            match r {
                Record::Meta { tz_offset_secs, .. } => ds.tz_offset_secs = *tz_offset_secs,
                Record::Member { member, platforms } => {
                    ds.member_profiles
                        .insert(member.clone(), profile_for_platforms(platforms).to_string());
                }
                Record::File(f) => ds.files.push(f.clone()),
                Record::Play {
                    member,
                    file_id,
                    at,
                    position_secs,
                    duration_secs,
                    completed,
                    source,
                    profile,
                } => {
                    let length = duration_secs.or(durations.get(file_id).copied().flatten());
                    let (start, end) = play_span(*at, *position_secs, length, *completed);
                    ds.plays.push(PlayEvent {
                        member: member.clone(),
                        file_id: *file_id,
                        start,
                        end,
                        position_secs: (*position_secs).max(0),
                        completed: *completed,
                        profile: profile.clone(),
                        source: *source,
                    });
                }
                Record::Transcode {
                    file_id,
                    profile,
                    at,
                } => logged.push((*file_id, profile.clone(), *at)),
            }
        }
        ds.files.sort_by_key(|f| f.file_id);
        ds.files.dedup_by_key(|f| f.file_id);
        // A transcode-log line stamps its profile on the recorded play of the
        // same file it sits beside; with no such play it is a play of its own
        // by an unknown member, known to have started at `at`.
        for (file_id, profile, at) in logged {
            let near = ds
                .plays
                .iter_mut()
                .filter(|p| p.file_id == file_id && p.profile.is_none())
                .filter(|p| p.start - SAME_PLAY_SECS <= at && at <= p.end + SAME_PLAY_SECS)
                .min_by_key(|p| (p.start - at).abs());
            match near {
                Some(p) => p.profile = Some(profile),
                None => ds.plays.push(PlayEvent {
                    member: UNKNOWN_MEMBER.to_string(),
                    file_id,
                    start: at,
                    end: at,
                    position_secs: 0,
                    completed: false,
                    profile: Some(profile),
                    source: PlaySource::TranscodeLog,
                }),
            }
        }
        ds.sort();
        ds
    }

    fn sort(&mut self) {
        self.plays.sort_by(|a, b| {
            (a.start, a.member.as_str(), a.file_id, a.end).cmp(&(
                b.start,
                b.member.as_str(),
                b.file_id,
                b.end,
            ))
        });
    }

    /// The export this dataset round-trips through (`from_records` of the
    /// result gives the dataset back, profiles excepted for unlisted members).
    pub fn to_records(&self, exported_at: Ts) -> Vec<Record> {
        let mut out = vec![Record::Meta {
            schema: SCHEMA,
            exported_at,
            tz_offset_secs: self.tz_offset_secs,
            sources: vec!["synthetic".to_string()],
        }];
        for (member, profile) in &self.member_profiles {
            out.push(Record::Member {
                member: member.clone(),
                platforms: if profile == PROFILE_APPLE_NATIVE {
                    vec!["tvos".to_string()]
                } else {
                    Vec::new()
                },
            });
        }
        out.extend(self.files.iter().cloned().map(Record::File));
        for p in &self.plays {
            out.push(Record::Play {
                member: p.member.clone(),
                file_id: p.file_id,
                at: p.end,
                position_secs: p.position_secs,
                duration_secs: Some(p.end - p.start),
                completed: p.completed,
                source: p.source,
                profile: p.profile.clone(),
            });
        }
        out
    }

    /// The latest moment anything in the dataset happened.
    pub fn last_event(&self) -> Option<Ts> {
        self.plays.iter().map(|p| p.end).max()
    }

    pub fn first_event(&self) -> Option<Ts> {
        self.plays.first().map(|p| p.start)
    }

    /// The plays knowable at `t`: those that had begun, one still running cut
    /// off just before `t` and not yet finished. Borrowed unless a play
    /// straddles `t`, so a night-by-night replay does not copy the history.
    pub fn plays_before(&self, t: Ts) -> Cow<'_, [PlayEvent]> {
        let n = self.plays.partition_point(|p| p.start < t);
        let begun = &self.plays[..n];
        if begun.iter().all(|p| p.end < t) {
            return Cow::Borrowed(begun);
        }
        let cut = |p: &PlayEvent| {
            if p.end < t {
                return p.clone();
            }
            PlayEvent {
                end: t - 1,
                position_secs: p.position_secs.min(t - 1 - p.start),
                completed: false,
                ..p.clone()
            }
        };
        Cow::Owned(begun.iter().map(cut).collect())
    }

    /// What was knowable at `t`: [`Self::plays_before`] and the files that
    /// had been added. Nothing in the result is at or after `t`.
    pub fn view_before(&self, t: Ts) -> Dataset {
        Dataset {
            files: self
                .files
                .iter()
                .filter(|f| f.added_at < t)
                .cloned()
                .collect(),
            plays: self.plays_before(t).into_owned(),
            member_profiles: self.member_profiles.clone(),
            tz_offset_secs: self.tz_offset_secs,
        }
    }

    /// Drop everything at or after `cutoff`, for good: the tuning side of a
    /// held-out split never holds the held-out weeks in memory.
    pub fn truncate_before(&mut self, cutoff: Ts) {
        *self = self.view_before(cutoff);
    }
}

#[cfg(test)]
mod tests {
    use super::super::predict::testkit::{D, T0, episode, movie};
    use super::*;

    fn play(member: &str, file_id: FileId, at: Ts, completed: bool) -> Record {
        Record::Play {
            member: member.into(),
            file_id,
            at,
            position_secs: 600,
            duration_secs: None,
            completed,
            source: PlaySource::EmeraldState,
            profile: None,
        }
    }

    fn sample() -> Vec<Record> {
        vec![
            Record::Meta {
                schema: SCHEMA,
                exported_at: T0,
                tz_offset_secs: -18_000,
                sources: vec!["emerald_state".into(), "plex_view".into()],
            },
            Record::Member {
                member: "m1".into(),
                platforms: vec!["tvos".into()],
            },
            Record::Member {
                member: "m2".into(),
                platforms: vec![],
            },
            Record::File(episode(7, 3, 1, 2, T0 - 9 * D)),
            Record::File(movie(8, T0 - 5 * D)),
            play("m1", 7, T0 - D, true),
            play("m2", 8, T0 - 2 * D, false),
            Record::Transcode {
                file_id: 8,
                profile: "web_hevc".into(),
                at: T0 - 2 * D - 500,
            },
        ]
    }

    #[test]
    fn export_schema_round_trips() {
        let records = sample();
        let text = to_jsonl(&records);
        assert_eq!(text.lines().count(), records.len());
        assert_eq!(parse_jsonl(&text).unwrap(), records);
        // And through the dataset: export, parse, rebuild, same dataset.
        let ds = Dataset::from_records(&records);
        let again = Dataset::from_records(&parse_jsonl(&to_jsonl(&ds.to_records(T0))).unwrap());
        assert_eq!(again.files, ds.files);
        assert_eq!(again.plays, ds.plays);
        assert_eq!(again.tz_offset_secs, ds.tz_offset_secs);
    }

    #[test]
    fn the_documented_field_names_are_the_wire_format() {
        let line = r#"{"type":"file","file_id":7,"kind":"episode","show_id":3,"season":1,"episode":2,"added_at":1760000000,"container":"matroska","video_codec":"hevc","video_codec_tag":null,"video_profile":"Main 10","video_height":2160,"hdr_format":"HDR10","duration_secs":3300,"size_bytes":9000000000,"audio":[{"codec":"eac3","channels":6,"language":"eng"}]}"#;
        let records = parse_jsonl(line).unwrap();
        let Record::File(f) = &records[0] else {
            panic!("not a file record")
        };
        assert_eq!(
            (f.file_id, f.show_id, f.video_height),
            (7, Some(3), Some(2160))
        );
        assert_eq!(serde_json::to_string(&records[0]).unwrap(), line);
        let play = r#"{"type":"play","member":"m1","file_id":7,"at":1766000000,"position_secs":3290,"duration_secs":3300,"completed":true,"source":"emerald_state","profile":null}"#;
        let parsed = parse_jsonl(play).unwrap();
        assert_eq!(serde_json::to_string(&parsed[0]).unwrap(), play);
        // What sqlite writes: 0/1 are not booleans, so the script must cast.
        assert!(parse_jsonl(&play.replace("true", "1")).is_err());
    }

    #[test]
    fn a_bad_line_names_its_line_number_and_a_new_schema_is_refused() {
        let err = parse_jsonl("\n{\"type\":\"nope\"}\n").unwrap_err();
        assert!(err.to_string().starts_with("line 2:"), "{err}");
        let future = r#"{"type":"meta","schema":2,"exported_at":1}"#;
        assert!(matches!(parse_jsonl(future), Err(HistoryError::Schema(2))));
    }

    #[test]
    fn start_is_derived_from_the_last_report() {
        let ds = Dataset::from_records(&sample());
        let done = ds.plays.iter().find(|p| p.file_id == 7).unwrap();
        // Finished: ran the file's length (2400 s), whatever the position.
        assert_eq!((done.start, done.end), (T0 - D - 2400, T0 - D));
        let part = ds.plays.iter().find(|p| p.file_id == 8).unwrap();
        assert_eq!(part.start, T0 - 2 * D - 600);
        assert!(ds.plays.windows(2).all(|w| w[0].start <= w[1].start));
    }

    #[test]
    fn platforms_pick_the_assumed_profile() {
        let ds = Dataset::from_records(&sample());
        assert_eq!(ds.member_profiles["m1"], PROFILE_APPLE_NATIVE);
        assert_eq!(ds.member_profiles["m2"], PROFILE_WEB_H264);
        assert_eq!(
            profile_for_platforms(&["iOS".to_string()]),
            PROFILE_APPLE_NATIVE
        );
        assert_eq!(
            profile_for_platforms(&["android".to_string()]),
            PROFILE_WEB_H264
        );
    }

    #[test]
    fn a_transcode_log_line_stamps_the_play_it_belongs_to() {
        let mut records = sample();
        records.push(Record::Transcode {
            file_id: 7,
            profile: "web_h264".into(),
            at: T0 - 40 * D,
        });
        let ds = Dataset::from_records(&records);
        let stamped = ds.plays.iter().find(|p| p.file_id == 8).unwrap();
        assert_eq!(stamped.profile.as_deref(), Some("web_hevc"));
        assert_eq!(stamped.member, "m2");
        // Forty days from any recorded play of file 7: a play of its own.
        let orphan = ds
            .plays
            .iter()
            .find(|p| p.source == PlaySource::TranscodeLog)
            .unwrap();
        assert_eq!(
            (orphan.member.as_str(), orphan.file_id),
            (UNKNOWN_MEMBER, 7)
        );
        assert_eq!(ds.plays.len(), 3);
    }

    #[test]
    fn view_before_shows_nothing_at_or_after_the_moment() {
        let ds = Dataset::from_records(&sample());
        let t = T0 - D - 1000; // file 7's play (2400 s, ends T0 - D) is running
        let view = ds.view_before(t);
        assert_eq!(view.plays.len(), 2);
        assert!(view.plays.iter().all(|p| p.start < t && p.end < t));
        let running = view.plays.iter().find(|p| p.file_id == 7).unwrap();
        assert!(!running.completed, "its ending is not known yet");
        assert_eq!(running.position_secs, 600);
        // A file added later is not in the library yet.
        assert_eq!(ds.view_before(T0 - 6 * D).files.len(), 1);
        assert!(ds.view_before(T0 - 30 * D).plays.is_empty());
        // The whole dataset is visible once everything is over.
        assert_eq!(ds.view_before(T0 + 1), ds);
    }

    #[test]
    fn truncating_discards_the_held_out_weeks() {
        let mut ds = Dataset::from_records(&sample());
        ds.truncate_before(T0 - D - D / 2);
        assert_eq!(ds.plays.len(), 1);
        assert_eq!(ds.last_event(), Some(T0 - 2 * D));
    }
}
