//! The results `preencode-replay summary` prints are the only thing that
//! leaves the NAS. This runs the real binary on a history full of
//! recognizable ids, labels, paths and times and greps its output for every
//! one of them.

use std::collections::BTreeSet;
use std::process::Command;

use media_core::capability::ClientCaps;
use serde_json::{Value, json};
use transcoder::preencode::history::{Record, to_jsonl};
use transcoder::preencode::synth::{Household, SynthConfig, generate};
use transcoder::preencode::types::{CapsProfile, PlayRecord};

const FILE_BASE: i64 = 700_000_000;
const SHOW_BASE: i64 = 300_000_000;

/// A synthetic household whose ids are large and unmistakable, as an export
/// (grant rows with paths included) and a play log.
fn fixture() -> (String, String, BTreeSet<String>) {
    let mut ds = generate(&SynthConfig {
        weeks: 10,
        household: Household::Predictable,
        ..SynthConfig::default()
    });
    let file = |id: i64| FILE_BASE + id * 104_729;
    for f in &mut ds.files {
        f.file_id = file(f.file_id);
        f.show_id = f.show_id.map(|s| SHOW_BASE + s * 15_485_863);
    }
    for p in &mut ds.plays {
        p.file_id = file(p.file_id);
    }
    let exported_at = ds.last_event().unwrap() + 4321;

    let mut secrets = BTreeSet::new();
    let mut records = ds.to_records(exported_at);
    let mut log = String::new();
    let profile = CapsProfile::from_request(
        &ClientCaps {
            containers: vec!["mp4".into()],
            video_codecs: vec!["h264".into()],
            max_height: Some(1080),
            ..ClientCaps::default()
        },
        false,
    );
    secrets.insert(profile.key());
    secrets.insert(exported_at.to_string());
    for f in &ds.files {
        secrets.insert(f.file_id.to_string());
        secrets.insert(f.added_at.to_string());
        if let Some(show) = f.show_id {
            secrets.insert(show.to_string());
        }
        records.push(Record::GrantRow {
            file: json!({
                "id": f.file_id,
                "path": format!("/media/Secret Show {}/Secret Title {}.mkv", f.file_id % 97, f.file_id),
                "container": f.container, "size_bytes": f.size_bytes,
                "duration_secs": f.duration_secs, "video_codec": f.video_codec,
                "video_height": f.video_height, "video_profile": f.video_profile,
                "video_codec_tag": f.video_codec_tag, "hdr_format": f.hdr_format,
                "audio_tracks_json": "[{\"index\":1,\"codec\":\"eac3\",\"title\":\"Secret Commentary\"}]",
                "subtitle_tracks_json": "[]",
            }),
        });
    }
    for (i, p) in ds.plays.iter().enumerate() {
        secrets.insert(p.start.to_string());
        secrets.insert(p.end.to_string());
        if p.member == "m1" && i % 3 == 0 {
            let record = PlayRecord {
                ts: p.start as u64,
                file_id: Some(p.file_id),
                media_kind: "episode".into(),
                media_id: p.file_id + 5,
                file: serde_json::from_value(json!({
                    "id": p.file_id,
                    "path": format!("/media/Secret Show/Secret Title {}.mkv", p.file_id),
                }))
                .unwrap(),
                profile: profile.clone(),
                profile_key: profile.key(),
                start_secs: 0,
                preencoded: false,
            };
            log.push_str(&serde_json::to_string(&record).unwrap());
            log.push('\n');
        }
    }
    assert!(secrets.len() > 1500, "a fixture worth grepping for");
    (to_jsonl(&records), log, secrets)
}

/// Fails if `text` holds any id, time, label, path or title of the fixture.
fn assert_clean(text: &str, secrets: &BTreeSet<String>, what: &str) {
    for s in secrets {
        assert!(!text.contains(s.as_str()), "{what} holds {s}");
    }
    for word in [
        "Secret",
        "/media",
        ".mkv",
        "eac3",
        "grant_row",
        "file_id",
        "show_id",
        "member\"",
    ] {
        assert!(!text.contains(word), "{what} holds {word:?}");
    }
    // Member labels (m1, m2, ...) as words of their own.
    for token in text.split(|c: char| !c.is_ascii_alphanumeric()) {
        let label = token
            .strip_prefix('m')
            .is_some_and(|rest| !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()));
        assert!(!label, "{what} holds the member label {token}");
    }
    // No number long enough to be an id or a Unix time.
    let mut digits = 0;
    for c in text.chars() {
        digits = if c.is_ascii_digit() { digits + 1 } else { 0 };
        assert!(digits < 9, "{what} holds a number of nine or more digits");
    }
}

fn run(args: &[&str]) -> (bool, String, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_preencode-replay"))
        .args(args)
        .output()
        .expect("run preencode-replay");
    (
        out.status.success(),
        String::from_utf8(out.stdout).unwrap(),
        String::from_utf8(out.stderr).unwrap(),
    )
}

#[test]
fn the_results_hold_nothing_from_the_history_but_totals() {
    let dir = tempfile::tempdir().unwrap();
    let (history, log, secrets) = fixture();
    let history_path = dir.path().join("history.jsonl");
    let log_path = dir.path().join("plays.jsonl");
    std::fs::write(&history_path, &history).unwrap();
    std::fs::write(&log_path, &log).unwrap();
    // The grep below can fail: the inputs are full of what it looks for.
    let sample = secrets.iter().next().unwrap();
    assert!(history.contains(sample.as_str()) && history.contains("\"m1\""));

    let (ok, stdout, stderr) = run(&[
        "summary",
        "--history",
        history_path.to_str().unwrap(),
        "--transcode-log",
        log_path.to_str().unwrap(),
    ]);
    assert!(ok, "{stderr}");
    assert_clean(&stdout, &secrets, "the results");
    assert_clean(&stderr, &secrets, "the progress output");

    let v: Value = serde_json::from_str(&stdout).expect("stdout is one JSON document");
    assert_eq!(v["status"], "ok");
    assert_eq!(v["synthetic"], false);
    assert_eq!(v["history"]["holdout_weeks"], 4);
    assert_eq!(v["history"]["members"], 4);
    assert!(
        v["history"]["plays_with_recorded_profile"]
            .as_u64()
            .unwrap()
            > 10
    );
    let budgets: Vec<u64> = v["held_out"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["budget_gb"].as_u64().unwrap())
        .collect();
    assert_eq!(budgets, [25, 50, 100, 200, 400]);
    for row in v["held_out"].as_array().unwrap() {
        assert!(
            row["hit_rate"]
                .as_f64()
                .is_some_and(|r| (0.0..=1.0).contains(&r))
        );
        assert!(row["wasted_gb"].is_number() && row["cap_pressure_with"].is_number());
    }
    assert_eq!(v["profile_bounds"]["assumed"].as_array().unwrap().len(), 3);
    assert!(v["signals"].as_array().unwrap().len() > 5);
    assert!(stdout.len() < 8000, "small: {} bytes", stdout.len());
}

#[test]
fn a_history_too_short_to_grade_says_so_without_a_rate() {
    let dir = tempfile::tempdir().unwrap();
    let ds = generate(&SynthConfig {
        weeks: 3,
        ..SynthConfig::default()
    });
    let path = dir.path().join("history.jsonl");
    std::fs::write(&path, to_jsonl(&ds.to_records(1))).unwrap();
    let (ok, stdout, _) = run(&["summary", "--history", path.to_str().unwrap()]);
    assert!(ok);
    let v: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(v["status"], "too_small");
    assert!(v["reason"].as_str().unwrap().contains("weeks"));
    assert!(!stdout.contains("hit_rate"));
}

#[test]
fn a_synthetic_household_is_labelled_synthetic() {
    let (ok, stdout, _) = run(&[
        "summary",
        "--synthetic",
        "predictable",
        "--weeks",
        "8",
        "--no-signals",
    ]);
    assert!(ok);
    let v: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(v["synthetic"], true);
    assert_eq!(v["status"], "ok");
}

/// The image has one binary; the scripts reach the tools through links to it.
#[test]
fn the_service_binary_answers_to_the_tools_names() {
    let tmp = tempfile::tempdir().unwrap();
    for tool in ["preencode-plan", "preencode-replay"] {
        let link = tmp.path().join(tool);
        std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_transcoder"), &link).unwrap();
        let out = Command::new(&link).arg("--help").output().unwrap();
        let text = String::from_utf8_lossy(&out.stdout).into_owned()
            + &String::from_utf8_lossy(&out.stderr);
        assert!(text.contains(&format!("usage: {tool}")), "{text}");
    }
}
