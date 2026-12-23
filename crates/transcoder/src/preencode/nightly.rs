//! The nightly refresh: watch history, the play log and the store's contents
//! in, `queue.json` out.
//!
//! The queue lists every title the predictor wants in the store, the ones
//! already there included: the store ranks an entry the queue does not list
//! below everything else, so a title stays listed for as long as it is wanted
//! and falls out once it has been watched.
//!
//! A job carries the caps a client really sent (from `plays.jsonl`) and the
//! `media_files` row exactly as media-core sends it in a grant (from the
//! export's `grant_row` lines). The worker fingerprints the encode from both,
//! so a guessed profile or a rebuilt row would produce an entry no play ever
//! finds. With no recorded profile, or no row, there is no job.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::Path;

use super::history::{
    Dataset, HistoryError, UNKNOWN_MEMBER, logged_profiles, parse_jsonl, parse_transcode_log,
};
use super::predict::{
    FileId, PlayEvent, PredictConfig, PredictInput, StoreEntry, TitleClass, Ts, ladder_size_bytes,
    predict,
};
use super::store::Meta;
use super::types::{
    Job, PLAY_LOG_FILE_NAME, QUEUE_FILE_NAME, QUEUE_VERSION, QueueFile, SourceFile,
};

/// Optional predictor settings (the output of `preencode-replay tune`) in the
/// store directory.
pub const SETTINGS_FILE_NAME: &str = "predict.json";

/// The store's `entries/` directory.
const ENTRIES_DIR: &str = "entries";

#[derive(Debug, Clone)]
pub struct Refresh {
    pub queue: QueueFile,
    /// How many of the queued titles are already in the store.
    pub kept: usize,
    /// What a person reading the cron log should know, one line each.
    pub notes: Vec<String>,
}

/// A queue priority from a predictor priority: order-preserving, and at least
/// 1 so a listed title always outranks an unlisted one (which the store puts
/// at the bottom).
pub fn queue_priority(priority: f64) -> i64 {
    if !priority.is_finite() || priority <= 0.0 {
        return 1;
    }
    ((priority * 1_000_000.0).round() as i64).max(1)
}

fn empty_queue(now: Ts) -> QueueFile {
    QueueFile {
        version: QUEUE_VERSION,
        generated_at: now.max(0) as u64,
        jobs: Vec::new(),
    }
}

/// The dataset the refresh plans from: the export, with the play log's
/// profiles stamped on the plays they belong to.
pub fn dataset(history: &str, play_log: &str) -> Result<Dataset, HistoryError> {
    let mut records = parse_jsonl(history)?;
    let (logged, profiles) = parse_transcode_log(play_log)?;
    records.extend(logged);
    Ok(Dataset::from_records(&records).with_profiles(&profiles))
}

/// Tonight's queue. Pure: the same inputs give the same queue.
pub fn build_queue(
    ds: &Dataset,
    store: &[StoreEntry],
    now: Ts,
    budget_bytes: u64,
    cfg: &PredictConfig,
) -> Refresh {
    let mut out = Refresh {
        queue: empty_queue(now),
        kept: 0,
        notes: Vec::new(),
    };
    let ds = ds.view_before(now);
    let real = ds.profiles.real_keys();
    if real.is_empty() {
        out.notes.push(format!(
            "nothing queued: {PLAY_LOG_FILE_NAME} holds no play yet, so no client profile is known, \
             and a title is only encoded for caps a client really sent"
        ));
        return out;
    }
    if ds.grant_rows.is_empty() {
        out.notes.push(
            "nothing queued: the history has no grant_row lines (run the export with --grant-rows)"
                .to_string(),
        );
        return out;
    }

    // Each member plays with the profile their logged plays mostly used;
    // a member with none logged, with the household's most used one.
    let mut uses: BTreeMap<&str, u64> = BTreeMap::new();
    for p in ds.plays.iter().filter_map(|p| p.profile.as_deref()) {
        if ds.profiles.is_real(p) {
            *uses.entry(p).or_default() += 1;
        }
    }
    let default_profile = uses
        .iter()
        .max_by(|a, b| a.1.cmp(b.1).then(b.0.cmp(a.0)))
        .map_or(real[0].as_str(), |(k, _)| *k)
        .to_string();
    let member_profiles: BTreeMap<String, String> = logged_profiles(&ds.plays)
        .into_iter()
        .filter(|(_, profile)| ds.profiles.is_real(profile))
        .collect();

    // A logged play no recorded play explains tells us a profile, not a
    // habit: it has no member and never finishes, so as history it would keep
    // asking for the episode after it for ever.
    let history: Vec<PlayEvent> = ds
        .plays
        .iter()
        .filter(|p| p.member != UNKNOWN_MEMBER)
        .cloned()
        .collect();

    let mut cfg = cfg.clone();
    cfg.tz_offset_secs = ds.tz_offset_secs;
    let plan = predict(
        &PredictInput {
            now,
            files: &ds.files,
            history: &history,
            member_profiles: &member_profiles,
            default_profile: &default_profile,
            profiles: &ds.profiles,
            store,
            external: &[],
            budget_bytes,
            // The worker and the store decide how far a night gets; the queue
            // lists everything wanted that fits the budget.
            capacity_video_secs: f64::INFINITY,
        },
        &cfg,
        &ladder_size_bytes,
    );

    let kinds: BTreeMap<FileId, TitleClass> =
        ds.files.iter().map(|f| (f.file_id, f.kind)).collect();
    let held = cfg.retention_bonus.max(1.0);
    let wanted = plan
        .keep
        .iter()
        .map(|k| (k.file_id, k.profile.as_str(), k.priority * held, true))
        .chain(
            plan.jobs
                .iter()
                .map(|j| (j.file_id, j.profile.as_str(), j.priority, false)),
        );
    let mut no_row = 0;
    for (file_id, profile, priority, kept) in wanted {
        // Only a profile a client sent is ever queued.
        if !ds.profiles.is_real(profile) {
            continue;
        }
        let (Some(profile), Some(row)) = (ds.profiles.get(profile), ds.grant_rows.get(&file_id))
        else {
            no_row += 1;
            continue;
        };
        let Ok(file) = serde_json::from_value::<SourceFile>(row.clone()) else {
            no_row += 1;
            continue;
        };
        out.kept += usize::from(kept);
        out.queue.jobs.push(Job {
            file_id,
            media_kind: kinds
                .get(&file_id)
                .map_or("movie", |k| k.label())
                .to_string(),
            priority: queue_priority(priority),
            file,
            profile,
        });
    }
    out.queue
        .jobs
        .sort_by(|a, b| b.priority.cmp(&a.priority).then(a.file_id.cmp(&b.file_id)));
    if no_row > 0 {
        out.notes.push(format!(
            "{no_row} wanted titles left out: the export has no grant_row for them"
        ));
    }
    out.notes.push(format!(
        "{} titles queued ({} already in the store, {} to encode), {} let go; {} client profiles known",
        out.queue.jobs.len(),
        out.kept,
        out.queue.jobs.len() - out.kept,
        plan.evict.len(),
        real.len(),
    ));
    out
}

/// The store's complete entries, as the predictor sees them. An entry whose
/// `meta.json` names no file or profile is left out: the queue cannot list
/// it, so the store ranks it last, which is where an unknown entry belongs.
pub fn read_store(dir: &Path) -> Vec<StoreEntry> {
    let Ok(entries) = std::fs::read_dir(dir.join(ENTRIES_DIR)) else {
        return Vec::new();
    };
    let mut out: Vec<StoreEntry> = entries
        .filter_map(|e| std::fs::read(e.ok()?.path().join("meta.json")).ok())
        .filter_map(|bytes| serde_json::from_slice::<Meta>(&bytes).ok())
        .filter_map(|m| {
            Some(StoreEntry {
                file_id: m.file_id?,
                profile: m.profile_key?,
                bytes: m.bytes,
                created_at: m.created_at as Ts,
            })
        })
        .collect();
    out.sort_by(|a, b| (a.file_id, &a.profile).cmp(&(b.file_id, &b.profile)));
    out.dedup_by(|a, b| a.file_id == b.file_id && a.profile == b.profile);
    out
}

/// Replace `queue.json` atomically: the worker sees the old queue or the new
/// one, never half of either.
pub fn write_queue(dir: &Path, queue: &QueueFile) -> std::io::Result<()> {
    let tmp = dir.join(format!(".{QUEUE_FILE_NAME}.{}.tmp", std::process::id()));
    let result = (|| {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(&serde_json::to_vec_pretty(queue).map_err(std::io::Error::other)?)?;
        f.write_all(b"\n")?;
        f.sync_all()?;
        std::fs::rename(&tmp, dir.join(QUEUE_FILE_NAME))
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

/// The predictor settings for a store directory: `predict.json` when it is
/// there and parses, else the defaults (and a note saying which).
pub fn read_settings(dir: &Path, notes: &mut Vec<String>) -> PredictConfig {
    match std::fs::read(dir.join(SETTINGS_FILE_NAME)) {
        Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|e| {
            notes.push(format!("{SETTINGS_FILE_NAME} ignored: {e}"));
            PredictConfig::default()
        }),
        Err(_) => PredictConfig::default(),
    }
}

/// One whole refresh of the store directory `dir` from an export. Reads the
/// play log and the entries there, writes `queue.json` there (unless
/// `dry_run`), touches nothing else.
pub fn refresh(
    dir: &Path,
    history: &str,
    now: Ts,
    budget_bytes: u64,
    dry_run: bool,
) -> Result<Refresh, String> {
    // An export always has its meta line; an empty one is a failed pipe, and
    // must not replace a good queue with an empty one.
    if history.trim().is_empty() {
        return Err("the history is empty; the queue is left as it is".to_string());
    }
    let play_log = std::fs::read_to_string(dir.join(PLAY_LOG_FILE_NAME)).unwrap_or_default();
    let ds = dataset(history, &play_log).map_err(|e| e.to_string())?;
    let mut notes = Vec::new();
    let cfg = read_settings(dir, &mut notes);
    let mut out = build_queue(&ds, &read_store(dir), now, budget_bytes, &cfg);
    notes.append(&mut out.notes);
    out.notes = notes;
    if !dry_run {
        write_queue(dir, &out.queue).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::super::history::Record;
    use super::super::predict::testkit::{D, T0, episode};
    use super::super::predict::{PROFILE_WEB_H264, PlaySource, profile_caps};
    use super::super::types::{CapsProfile, PlayRecord};
    use super::*;

    /// What one real client sent: H.264 only, 1080p, alternate audio.
    fn real_profile() -> CapsProfile {
        CapsProfile {
            max_height: Some(1080),
            ..profile_caps(PROFILE_WEB_H264).unwrap()
        }
    }

    fn row(file_id: FileId) -> serde_json::Value {
        json!({
            "id": file_id, "path": format!("/media/show/e{file_id}.mkv"), "container": "matroska",
            "size_bytes": 1_500_000_000i64, "duration_secs": 2400, "video_codec": "hevc",
            "video_height": 1080, "video_profile": "Main", "video_codec_tag": null,
            "hdr_format": null,
            "audio_tracks_json": "[{\"index\":1,\"codec\":\"eac3\",\"channels\":6,\"language\":\"eng\",\"title\":\"Surround\"}]",
            "subtitle_tracks_json": "[{\"index\":2,\"codec\":\"subrip\"}]",
        })
    }

    fn state_play(member: &str, file_id: FileId, at: Ts) -> Record {
        Record::Play {
            member: member.into(),
            file_id,
            at,
            position_secs: 2400,
            duration_secs: Some(2400),
            completed: true,
            source: PlaySource::EmeraldState,
            profile: None,
        }
    }

    /// A six-episode season, `watched` episodes finished one a day up to
    /// yesterday, every row present.
    fn history(watched: i64) -> String {
        let mut records: Vec<Record> = (1..=6)
            .map(|e| Record::File(episode(100 + e, 1, 1, e, T0 - 90 * D)))
            .collect();
        records.extend((1..=6).map(|e| Record::GrantRow { file: row(100 + e) }));
        records
            .extend((1..=watched).map(|e| state_play("m1", 100 + e, T0 - (watched - e + 1) * D)));
        super::super::history::to_jsonl(&records)
    }

    /// The play-log line the transcoder writes for a play of `file_id`.
    fn log_line(file_id: FileId, ts: Ts, profile: &CapsProfile) -> String {
        let record = PlayRecord {
            ts: ts as u64,
            file_id: Some(file_id),
            media_kind: "episode".into(),
            media_id: file_id + 1000,
            file: serde_json::from_value(row(file_id)).unwrap(),
            profile: profile.clone(),
            profile_key: profile.key(),
            start_secs: 0,
            preencoded: false,
        };
        serde_json::to_string(&record).unwrap() + "\n"
    }

    const BUDGET: u64 = 50_000_000_000;

    fn queue(history: &str, log: &str, store: &[StoreEntry]) -> Refresh {
        let ds = dataset(history, log).unwrap();
        build_queue(&ds, store, T0, BUDGET, &PredictConfig::default())
    }

    #[test]
    fn with_no_recorded_profile_nothing_is_queued_and_the_note_says_why() {
        let out = queue(&history(2), "", &[]);
        assert!(out.queue.jobs.is_empty());
        assert_eq!(out.queue.version, QUEUE_VERSION);
        assert!(
            out.notes[0].contains("no client profile is known"),
            "{:?}",
            out.notes
        );
        // A named stand-in in a hand-written log is not a recorded profile.
        let named = r#"{"type":"transcode","file_id":102,"profile":"web_h264","at":1699990000}"#;
        assert!(queue(&history(2), named, &[]).queue.jobs.is_empty());
    }

    #[test]
    fn without_grant_rows_nothing_is_queued() {
        let shareable: String = history(2)
            .lines()
            .filter(|l| !l.contains("grant_row"))
            .map(|l| format!("{l}\n"))
            .collect();
        let out = queue(
            &shareable,
            &log_line(102, T0 - D - 2400, &real_profile()),
            &[],
        );
        assert!(out.queue.jobs.is_empty());
        assert!(out.notes[0].contains("--grant-rows"));
    }

    #[test]
    fn a_job_carries_the_recorded_caps_and_the_row_untouched() {
        let real = real_profile();
        let out = queue(&history(2), &log_line(102, T0 - D - 2400, &real), &[]);
        let job = &out.queue.jobs[0];
        assert_eq!((job.file_id, job.media_kind.as_str()), (103, "episode"));
        assert_eq!(job.profile, real.canonical());
        assert_ne!(job.profile, profile_caps(PROFILE_WEB_H264).unwrap());
        assert_eq!(serde_json::to_value(&job.file).unwrap(), row(103));
        assert!(job.priority >= 1);
        assert!(
            out.queue
                .jobs
                .windows(2)
                .all(|w| w[0].priority >= w[1].priority)
        );
        assert_eq!(out.kept, 0);
        assert_eq!(out.queue.generated_at, T0 as u64);
    }

    #[test]
    fn each_member_gets_the_profile_their_plays_used_and_others_the_most_used() {
        let web = real_profile();
        let tv = CapsProfile {
            video_codecs: vec!["h264".into(), "hevc".into()],
            hls_fmp4_hevc: true,
            native_hls: true,
            hdr: true,
            ..real_profile()
        };
        // m1 plays show 1 on the web (twice logged); m2 plays show 2 on a TV
        // client (once); m3 plays show 3 and nothing of theirs was logged.
        let mut records = Vec::new();
        for show in 1..=3 {
            for e in 1..=4 {
                let id = show * 100 + e;
                records.push(Record::File(episode(id, show, 1, e, T0 - 90 * D)));
                records.push(Record::GrantRow { file: row(id) });
            }
        }
        records.push(state_play("m1", 101, T0 - 2 * D));
        records.push(state_play("m1", 102, T0 - D));
        records.push(state_play("m2", 201, T0 - D));
        records.push(state_play("m3", 301, T0 - D));
        let log = log_line(101, T0 - 2 * D - 2400, &web)
            + &log_line(102, T0 - D - 2400, &web)
            + &log_line(201, T0 - D - 2400, &tv);
        let out = queue(&super::super::history::to_jsonl(&records), &log, &[]);
        let profile_of = |file_id| {
            let job = out
                .queue
                .jobs
                .iter()
                .find(|j| j.file_id == file_id)
                .unwrap();
            job.profile.key()
        };
        assert_eq!(profile_of(103), web.key());
        assert_eq!(profile_of(202), tv.key());
        assert_eq!(profile_of(302), web.key(), "the household's most used");
        // Nothing was invented: every queued profile is one of the two logged.
        assert!(
            out.queue
                .jobs
                .iter()
                .all(|j| [web.key(), tv.key()].contains(&j.profile.key()))
        );
    }

    #[test]
    fn a_stored_title_stays_listed_until_it_is_watched() {
        let real = real_profile();
        let log = log_line(102, T0 - D - 2400, &real);
        let stored = |file_id| StoreEntry {
            file_id,
            profile: real.key(),
            bytes: 1_400_000_000,
            created_at: T0 - D,
        };
        // Episode 3 is in the store and not yet watched: listed, and above
        // where it would be as a new job (so the store does not swap it out).
        let fresh = queue(&history(2), &log, &[]);
        let held = queue(&history(2), &log, &[stored(103)]);
        let prio = |r: &Refresh, id| {
            r.queue
                .jobs
                .iter()
                .find(|j| j.file_id == id)
                .map(|j| j.priority)
        };
        assert_eq!(held.kept, 1);
        assert!(prio(&held, 103).unwrap() > prio(&fresh, 103).unwrap());
        assert_eq!(held.queue.jobs.len(), fresh.queue.jobs.len(), "listed once");
        // Watched: it falls out of the queue, and the next episode leads. (The
        // log line is now a day from m1's play of 102 and matches no play; it
        // still supplies the profile, and predicts nothing by itself.)
        let watched = queue(&history(3), &log, &[stored(103)]);
        assert_eq!(prio(&watched, 103), None);
        assert_eq!(watched.queue.jobs[0].file_id, 104);
        assert_eq!(watched.kept, 0);
    }

    #[test]
    fn the_queue_fits_the_budget() {
        let log = log_line(102, T0 - D - 2400, &real_profile());
        let ds = dataset(&history(2), &log).unwrap();
        // Room for one 1.4 GB episode.
        let out = build_queue(&ds, &[], T0, 1_500_000_000, &PredictConfig::default());
        assert_eq!(out.queue.jobs.len(), 1);
        assert_eq!(out.queue.jobs[0].file_id, 103);
        assert!(
            build_queue(&ds, &[], T0, 0, &PredictConfig::default())
                .queue
                .jobs
                .is_empty()
        );
    }

    #[test]
    fn queue_priority_keeps_order_and_never_reaches_zero() {
        assert_eq!(queue_priority(0.0), 1);
        assert_eq!(queue_priority(f64::NAN), 1);
        assert_eq!(queue_priority(1e-12), 1);
        assert!(queue_priority(0.5) < queue_priority(0.6));
        assert_eq!(queue_priority(2.5), 2_500_000);
    }

    #[test]
    fn the_play_log_is_read_as_the_transcoder_writes_it() {
        let real = real_profile();
        let log = log_line(102, T0 - D - 2400, &real) + "\n" + &log_line(105, T0 - 30 * D, &real);
        let ds = dataset(&history(2), &log).unwrap();
        assert!(ds.profiles.is_real(&real.key()));
        // Beside m1's play of 102: that play's profile. Far from any play of
        // 105: a play of its own, by nobody in particular.
        let stamped = ds.plays.iter().find(|p| p.file_id == 102).unwrap();
        assert_eq!(
            (stamped.member.as_str(), stamped.profile.clone()),
            ("m1", Some(real.key()))
        );
        let orphan = ds.plays.iter().find(|p| p.file_id == 105).unwrap();
        assert_eq!(orphan.source, PlaySource::TranscodeLog);
        assert!(
            dataset(&history(2), "{\"ts\":1}\n").is_err(),
            "a broken line is an error"
        );
    }

    #[test]
    fn refresh_replaces_the_queue_atomically_and_reads_the_store_directory() {
        let dir = tempfile::tempdir().unwrap();
        let real = real_profile();
        std::fs::write(
            dir.path().join(PLAY_LOG_FILE_NAME),
            log_line(102, T0 - D - 2400, &real),
        )
        .unwrap();
        std::fs::write(dir.path().join(QUEUE_FILE_NAME), "old").unwrap();
        // One stored entry, as the store writes its meta.json.
        let entry = dir.path().join(ENTRIES_DIR).join("abc");
        std::fs::create_dir_all(&entry).unwrap();
        let meta = json!({
            "version": 1, "id": "abc", "fingerprint": "f",
            "source": serde_json::to_value(super::super::store::SourceIdentity {
                path: "/media/show/e103.mkv".into(), size: 1, mtime_secs: 1,
                mtime_nanos: 0,
            }).unwrap(),
            "created_at": T0 - D, "bytes": 1_400_000_000u64, "duration_secs": 2400.0, "segments": 5,
            "file_id": 103, "profile_key": real.key(),
        });
        std::fs::write(entry.join("meta.json"), meta.to_string()).unwrap();
        assert_eq!(read_store(dir.path()).len(), 1);

        let dry = refresh(dir.path(), &history(2), T0, BUDGET, true).unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.path().join(QUEUE_FILE_NAME)).unwrap(),
            "old"
        );
        let out = refresh(dir.path(), &history(2), T0, BUDGET, false).unwrap();
        assert_eq!(out.kept, 1);
        assert_eq!(dry.queue.jobs.len(), out.queue.jobs.len());
        let written: QueueFile =
            serde_json::from_slice(&std::fs::read(dir.path().join(QUEUE_FILE_NAME)).unwrap())
                .unwrap();
        assert_eq!(written.version, QUEUE_VERSION);
        assert_eq!(written.jobs.len(), out.queue.jobs.len());
        assert_eq!(written.jobs[0].file_id, 103);
        // Only the files that were there, plus nothing: no temp file left.
        let mut names: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(names, vec!["entries", "plays.jsonl", "queue.json"]);

        // An empty export (a failed pipe) leaves the queue as it is.
        let before = std::fs::read(dir.path().join(QUEUE_FILE_NAME)).unwrap();
        assert!(refresh(dir.path(), "  \n", T0, BUDGET, false).is_err());
        assert_eq!(
            std::fs::read(dir.path().join(QUEUE_FILE_NAME)).unwrap(),
            before
        );
        // Tuned settings in the directory are honoured; broken ones are reported.
        std::fs::write(
            dir.path().join(SETTINGS_FILE_NAME),
            r#"{"next_ep_max_ahead":1}"#,
        )
        .unwrap();
        let one = refresh(dir.path(), &history(2), T0, BUDGET, true).unwrap();
        assert_eq!(one.queue.jobs.len(), 1);
        std::fs::write(dir.path().join(SETTINGS_FILE_NAME), "{").unwrap();
        let bad = refresh(dir.path(), &history(2), T0, BUDGET, true).unwrap();
        assert!(bad.notes[0].contains("predict.json ignored"));
    }
}
