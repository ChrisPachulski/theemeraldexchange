//! dvrRecordings.test.ts, dvrRecorder.test.ts, routes/dvr.test.ts and
//! routes/dvr.grant.test.ts carried over (the cases whose checks live here;
//! the section, rating and membership gates stay Hono's). ffmpeg is a shell
//! stub that logs its argv and runs a scripted behaviour, so nothing dials.

use super::capture::{Clock, Tuning, record_session_id};
use super::*;
use crate::api::{AppState, router};
use crate::catalog::tests::pool;
use crate::concurrency::{Acquire, Kind};
use crate::config::test_config;
use axum::Router;
use axum::body::Body;
use axum::http::Method;
use emerald_contracts::internal_principal::{self, InternalClaims};
use std::os::unix::fs::PermissionsExt;
use std::sync::{Arc, Mutex};
use tower::ServiceExt;

const NOW: &str = "2026-06-17T12:00:00.000Z";
const AFTER_WINDOW: &str = "2026-06-17T13:30:00.000Z";
const PRINCIPAL_SECRET: &str = "pppppppppppppppppppppppppppppppppppppppp";

fn t(s: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
}

fn input(channel: f64, start: &str, stop: &str) -> NewRecording {
    NewRecording {
        channel_stream_id: channel,
        channel_name: "BBC One".into(),
        title: "The News at Ten".into(),
        start_utc: start.into(),
        stop_utc: stop.into(),
        // Sent, as a client that wants padding sends it: a provider channel
        // gets none by default.
        pad_start_secs: Some(60),
        pad_stop_secs: Some(180),
        ..NewRecording::default()
    }
}

fn valid() -> NewRecording {
    input(42.0, "2026-06-17T13:00:00.000Z", "2026-06-17T13:30:00.000Z")
}

// ---- validate -----------------------------------------------------------------------

#[test]
fn validate_accepts_and_rejects_like_the_ts() {
    let now = t(NOW);
    assert_eq!(validate(&valid(), now, &[]), None);
    for bad_id in [0.0, 1.5, f64::NAN] {
        let i = NewRecording {
            channel_stream_id: bad_id,
            ..valid()
        };
        assert_eq!(validate(&i, now, &[]), Some("invalid_channel"));
    }
    let blank_name = NewRecording {
        channel_name: "  ".into(),
        ..valid()
    };
    assert_eq!(
        validate(&blank_name, now, &[]),
        Some("missing_channel_name")
    );
    let no_title = NewRecording {
        title: String::new(),
        ..valid()
    };
    assert_eq!(validate(&no_title, now, &[]), Some("missing_title"));
    let nope = NewRecording {
        start_utc: "nope".into(),
        ..valid()
    };
    assert_eq!(validate(&nope, now, &[]), Some("invalid_time"));
    let v = valid();
    assert_eq!(
        validate(&input(42.0, &v.stop_utc, &v.start_utc), now, &[]),
        Some("stop_before_start")
    );
    assert_eq!(
        validate(
            &input(42.0, "2026-06-17T10:00:00.000Z", "2026-06-17T11:00:00.000Z"),
            now,
            &[]
        ),
        Some("already_ended")
    );
}

/// The route's SQL scope: same channel, status scheduled or recording.
fn for_channel(rows: &[(i64, &str, &str, &str)], channel: i64) -> Vec<(String, String)> {
    rows.iter()
        .filter(|(c, st, _, _)| *c == channel && matches!(*st, "scheduled" | "recording"))
        .map(|(_, _, a, b)| (a.to_string(), b.to_string()))
        .collect()
}

#[test]
fn validate_refuses_an_overlap_on_the_same_channel_only() {
    let now = t(NOW);
    // valid() is 13:00-13:30 on channel 42.
    let straddling = (
        42,
        "scheduled",
        "2026-06-17T13:15:00.000Z",
        "2026-06-17T14:00:00.000Z",
    );
    let overlaps = [
        straddling,
        (
            42,
            "scheduled",
            "2026-06-17T12:45:00.000Z",
            "2026-06-17T13:05:00.000Z",
        ),
        (
            42,
            "scheduled",
            "2026-06-17T12:00:00.000Z",
            "2026-06-17T15:00:00.000Z",
        ),
        (
            42,
            "scheduled",
            "2026-06-17T13:10:00.000Z",
            "2026-06-17T13:20:00.000Z",
        ),
        (42, "recording", straddling.2, straddling.3),
    ];
    for row in overlaps {
        assert_eq!(
            validate(&valid(), now, &for_channel(&[row], 42)),
            Some("channel_overlap"),
            "{row:?}"
        );
    }
    // Half-open: ends as we start, starts as we end.
    let back_to_back = [
        (
            42,
            "scheduled",
            "2026-06-17T12:30:00.000Z",
            "2026-06-17T13:00:00.000Z",
        ),
        (
            42,
            "scheduled",
            "2026-06-17T13:30:00.000Z",
            "2026-06-17T14:00:00.000Z",
        ),
    ];
    assert_eq!(
        validate(&valid(), now, &for_channel(&back_to_back, 42)),
        None
    );
    let other_channel = [(99, "scheduled", straddling.2, straddling.3)];
    assert_eq!(
        validate(&valid(), now, &for_channel(&other_channel, 42)),
        None
    );
    let terminal: Vec<_> = ["completed", "cancelled", "failed", "missed"]
        .map(|st| (42, st, straddling.2, straddling.3))
        .into();
    assert_eq!(validate(&valid(), now, &for_channel(&terminal, 42)), None);
}

// ---- plan_transitions ---------------------------------------------------------------

fn row(id: &str, status: &str, start: &str, stop: &str) -> Recording {
    Recording {
        id: id.into(),
        channel_stream_id: 42,
        channel_name: "c".into(),
        title: "t".into(),
        start_utc: start.into(),
        stop_utc: stop.into(),
        status: status.into(),
        created_at: NOW.into(),
        updated_at: NOW.into(),
        ..Recording::default()
    }
}

fn ids(v: &[Recording]) -> Vec<&str> {
    v.iter().map(|r| r.id.as_str()).collect()
}

#[test]
fn plan_starts_stops_misses_and_ignores_terminal_rows() {
    let now = t(NOW);
    let (s, e) = ("2026-06-17T11:00:00.000Z", "2026-06-17T13:00:00.000Z");
    let p = plan_transitions(now, vec![row("a", "scheduled", s, e)]);
    assert_eq!(
        (ids(&p.to_start), p.to_stop.len(), p.to_miss.len()),
        (vec!["a"], 0, 0)
    );
    let p = plan_transitions(
        now,
        vec![row(
            "b",
            "scheduled",
            "2026-06-17T14:00:00.000Z",
            "2026-06-17T15:00:00.000Z",
        )],
    );
    assert!(p.to_start.is_empty() && p.to_miss.is_empty());
    let p = plan_transitions(
        now,
        vec![row(
            "c",
            "recording",
            "2026-06-17T10:00:00.000Z",
            "2026-06-17T11:30:00.000Z",
        )],
    );
    assert_eq!(ids(&p.to_stop), vec!["c"]);
    let p = plan_transitions(
        now,
        vec![row(
            "d",
            "scheduled",
            "2026-06-17T09:00:00.000Z",
            "2026-06-17T10:00:00.000Z",
        )],
    );
    assert_eq!(ids(&p.to_miss), vec!["d"]);
    assert!(p.to_start.is_empty());
    let p = plan_transitions(
        now,
        vec![row("e", "completed", s, e), row("f", "cancelled", s, e)],
    );
    assert!(p.to_start.is_empty() && p.to_stop.is_empty() && p.to_miss.is_empty());
    // An open 'recording' row (orphaned by a restart) goes back to start.
    let p = plan_transitions(now, vec![row("g", "recording", s, e)]);
    assert_eq!(ids(&p.to_start), vec!["g"]);
}

// ---- CRUD ----------------------------------------------------------------------------

#[tokio::test]
async fn crud_round_trips_cancels_and_deletes() {
    let (pool, _d) = pool().await;
    let now = t(NOW);
    let rec = schedule(&pool, &valid(), now).await.unwrap();
    assert_eq!(rec.status, "scheduled");
    assert_eq!(rec.channel_stream_id, 42);
    assert_eq!(rec.file_path, None);
    assert_eq!(rec.created_at, NOW);
    assert_eq!(ids(&list(&pool).await.unwrap()), vec![rec.id.as_str()]);
    assert_eq!(
        get_recording(&pool, &rec.id).await.unwrap().unwrap().title,
        "The News at Ten"
    );
    assert!(get_recording(&pool, "missing").await.unwrap().is_none());

    assert_eq!(
        cancel(&pool, &rec.id, now).await.unwrap(),
        Some("cancelled")
    );
    let got = get_recording(&pool, &rec.id).await.unwrap().unwrap();
    assert_eq!(got.status, "cancelled");

    let done = schedule(&pool, &valid(), now).await.unwrap();
    mark_status(&pool, &done.id, "completed", Some("/rec/x.ts"), None, now)
        .await
        .unwrap();
    let got = get_recording(&pool, &done.id).await.unwrap().unwrap();
    assert_eq!(got.file_path.as_deref(), Some("/rec/x.ts"));
    assert_eq!(cancel(&pool, &done.id, now).await.unwrap(), Some("deleted"));
    assert!(get_recording(&pool, &done.id).await.unwrap().is_none());
    assert_eq!(cancel(&pool, "nope", now).await.unwrap(), None);
}

// ---- build_record_args / live_url ---------------------------------------------------

fn proxy() -> Vec<String> {
    vec!["-http_proxy".into(), "http://127.0.0.1:9".into()]
}

fn after<'a>(a: &'a [String], flag: &str) -> &'a str {
    &a[a.iter().position(|x| x == flag).unwrap() + 1]
}

#[test]
fn record_args_copy_to_a_new_mpegts_part_with_a_read_timeout_and_proxied() {
    let a = build_record_args(
        "https://x/live/u/p/42.ts",
        "/rec/r/part-0001.ts",
        1800.7,
        None,
        &proxy(),
    );
    assert_eq!(after(&a, "-i"), "https://x/live/u/p/42.ts");
    assert_eq!(after(&a, "-c"), "copy");
    assert_eq!(after(&a, "-f"), "mpegts");
    // The window plus the unsupervised-ffmpeg margin: the supervisor stops it.
    assert_eq!(after(&a, "-t"), (1800 + ORPHAN_BOUND_SECS).to_string());
    // Never overwrite: every attempt is a new part.
    assert_eq!(&a[a.len() - 2..], ["-n", "/rec/r/part-0001.ts"]);
    assert!(!a.contains(&"-y".to_string()));
    // A feed that pauses for seconds is not redialled.
    assert_eq!(after(&a, "-rw_timeout"), "15000000");
    assert_eq!(after(&a, "-user_agent"), UPSTREAM_USER_AGENT);
    assert_eq!(after(&a, "-flush_packets"), "1");
    assert!(!a.contains(&"-output_ts_offset".to_string()));
    let a = build_record_args("u", "f", 0.0, None, &proxy());
    assert_eq!(after(&a, "-t"), (1 + ORPHAN_BOUND_SECS).to_string());
    let wl = after(&a, "-protocol_whitelist");
    assert!(!wl.contains("file") && !wl.contains("pipe"));
    assert_eq!(after(&a, "-http_proxy"), "http://127.0.0.1:9");
    let pos = |f: &str| a.iter().position(|x| x == f).unwrap();
    // Input options sit before the input.
    for flag in ["-http_proxy", "-rw_timeout", "-user_agent"] {
        assert!(pos(flag) < pos("-i"), "{flag}");
    }
    // A later part goes on from the last timestamp of the one before.
    let a = build_record_args("u", "f", 60.0, Some(90.0), &proxy());
    assert_eq!(after(&a, "-output_ts_offset"), "88.700");
    assert_eq!(after(&a, "-mpegts_flags"), "+initial_discontinuity");
}

#[test]
fn live_url_is_the_xtream_live_ts_url() {
    let c = Creds {
        host: "https://prov.example".into(),
        username: "u".into(),
        password: "p".into(),
    };
    assert_eq!(live_url(&c, 42), "https://prov.example/live/u/p/42.ts");
}

// ---- tick (fake recorder) -----------------------------------------------------------

#[derive(Clone, Default)]
struct FakeRecorder {
    started: Arc<Mutex<Vec<String>>>,
    stopped: Arc<Mutex<Vec<String>>>,
    run: Arc<Mutex<HashSet<String>>>,
    throw_on_start: bool,
    /// (id, until) of each start and extend.
    untils: Arc<Mutex<Vec<(String, String)>>>,
    /// Tuners; None is unlimited.
    cap: Option<usize>,
    /// Tuners of one source group, where it differs from `cap`.
    caps: HashMap<String, usize>,
    /// The same channel on other devices, by stream id.
    twins: HashMap<i64, Vec<(i64, String)>>,
    /// Cancel the row while its capture is being started, as a request that
    /// lands in the middle of a tick does.
    cancel_in_start: Option<SqlitePool>,
    /// The ids of each `prepare` call.
    prepared: Arc<Mutex<Vec<Vec<String>>>>,
    dir: Option<PathBuf>,
    /// The file `start` reports instead of [`a_file`].
    file: Option<String>,
}

/// A file that exists and holds something.
fn a_file() -> String {
    let exe = std::env::current_exe().unwrap();
    exe.to_string_lossy().into_owned()
}

/// A file with a few bytes in it, and its path.
fn media_file() -> (tempfile::TempDir, String) {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("a.ts");
    std::fs::write(&file, "media").unwrap();
    (dir, file.to_string_lossy().into_owned())
}

impl FakeRecorder {
    fn started(&self) -> Vec<String> {
        self.started.lock().unwrap().clone()
    }
    fn stopped(&self) -> Vec<String> {
        self.stopped.lock().unwrap().clone()
    }
}

impl FakeRecorder {
    fn start_now(&self, rec: &Recording, until: DateTime<Utc>) -> Result<Option<String>, String> {
        if self.throw_on_start {
            return Err("spawn_failed".into());
        }
        self.untils
            .lock()
            .unwrap()
            .push((rec.id.clone(), iso(until)));
        self.started.lock().unwrap().push(rec.id.clone());
        self.run.lock().unwrap().insert(rec.id.clone());
        Ok(Some(self.file.clone().unwrap_or_else(a_file)))
    }
}

impl Recorder for FakeRecorder {
    fn start(
        &self,
        rec: &Recording,
        until: DateTime<Utc>,
    ) -> impl Future<Output = Result<Option<String>, String>> + Send {
        let out = self.start_now(rec, until);
        let (cancel, id) = (self.cancel_in_start.clone(), rec.id.clone());
        async move {
            if let Some(pool) = cancel {
                sqlx::query("UPDATE dvr_recordings SET status = 'cancelled' WHERE id = ?")
                    .bind(&id)
                    .execute(&pool)
                    .await
                    .unwrap();
            }
            out
        }
    }
    fn prepare(&self, soon: &[Recording]) -> impl Future<Output = ()> + Send {
        self.prepared
            .lock()
            .unwrap()
            .push(soon.iter().map(|r| r.id.clone()).collect());
        async {}
    }
    fn elsewhere(&self, stream_id: i64) -> impl Future<Output = Vec<(i64, String)>> + Send {
        let twins = self.twins.get(&stream_id).cloned().unwrap_or_default();
        async move { twins }
    }
    fn stop(&self, id: &str) -> impl Future<Output = ()> + Send {
        self.stopped.lock().unwrap().push(id.into());
        self.run.lock().unwrap().remove(id);
        async {}
    }
    fn running(&self) -> HashSet<String> {
        self.run.lock().unwrap().clone()
    }
    fn extend(&self, id: &str, until: DateTime<Utc>) {
        self.untils.lock().unwrap().push((id.into(), iso(until)));
    }
    fn capacity(&self, group: &str) -> usize {
        self.caps
            .get(group)
            .copied()
            .or(self.cap)
            .unwrap_or(usize::MAX)
    }
    fn dvr_dir(&self) -> Option<PathBuf> {
        self.dir.clone()
    }
}

async fn sched(pool: &SqlitePool, channel: i64, start: &str, stop: &str) -> Recording {
    schedule(pool, &input(channel as f64, start, stop), t(NOW))
        .await
        .unwrap()
}

async fn status(pool: &SqlitePool, id: &str) -> Recording {
    get_recording(pool, id).await.unwrap().unwrap()
}

const S11: &str = "2026-06-17T11:00:00.000Z";
const S13: &str = "2026-06-17T13:00:00.000Z";

#[tokio::test]
async fn tick_starts_due_stops_finished_marks_missed() {
    let (pool, _d) = pool().await;
    let a = sched(&pool, 1, S11, S13).await;
    let b = sched(
        &pool,
        1,
        "2026-06-17T10:00:00.000Z",
        "2026-06-17T11:30:00.000Z",
    )
    .await;
    let (_f, file) = media_file();
    mark_status(&pool, &b.id, "recording", Some(&file), None, t(NOW))
        .await
        .unwrap();
    let c = sched(
        &pool,
        1,
        "2026-06-17T09:00:00.000Z",
        "2026-06-17T10:00:00.000Z",
    )
    .await;
    let rec = FakeRecorder::default();
    tick(&pool, &rec, t(NOW)).await.unwrap();
    assert_eq!(rec.started(), vec![a.id.clone()]);
    let got = status(&pool, &a.id).await;
    assert_eq!(got.status, "recording");
    assert_eq!(got.file_path, Some(a_file()));
    assert_eq!(rec.stopped(), vec![b.id.clone()]);
    assert_eq!(status(&pool, &b.id).await.status, "completed");
    assert_eq!(status(&pool, &c.id).await.status, "missed");
}

#[tokio::test]
async fn tick_does_not_restart_an_in_flight_recording() {
    let (pool, _d) = pool().await;
    let a = sched(&pool, 1, S11, S13).await;
    mark_status(&pool, &a.id, "recording", Some("/rec/a.ts"), None, t(NOW))
        .await
        .unwrap();
    let rec = FakeRecorder::default();
    rec.run.lock().unwrap().insert(a.id.clone());
    tick(&pool, &rec, t(NOW)).await.unwrap();
    assert!(rec.started().is_empty());
}

#[tokio::test]
async fn tick_resumes_an_orphan_then_completes_it_when_the_window_closes() {
    let (pool, _d) = pool().await;
    let a = sched(&pool, 1, S11, S13).await;
    mark_status(&pool, &a.id, "recording", Some("/rec/a.ts"), None, t(NOW))
        .await
        .unwrap();
    // A fresh recorder (running() empty) is what a restart leaves.
    let (_f, file) = media_file();
    let rec = FakeRecorder {
        file: Some(file),
        ..Default::default()
    };
    tick(&pool, &rec, t(NOW)).await.unwrap();
    assert_eq!(rec.started(), vec![a.id.clone()]);
    assert_eq!(status(&pool, &a.id).await.status, "recording");
    tick(&pool, &rec, t(AFTER_WINDOW)).await.unwrap();
    assert_eq!(rec.stopped(), vec![a.id.clone()]);
    assert_eq!(status(&pool, &a.id).await.status, "completed");
}

#[tokio::test]
async fn a_recording_cancelled_while_it_was_being_started_is_stopped() {
    // The row was read, then cancelled, then its capture started: marking it
    // `recording` changes no row, and nothing pending carries its id again.
    let (pool, _d) = pool().await;
    let a = sched(&pool, 1, S11, S13).await;
    let rec = FakeRecorder {
        cancel_in_start: Some(pool.clone()),
        ..Default::default()
    };
    tick(&pool, &rec, t(NOW)).await.unwrap();
    assert_eq!(status(&pool, &a.id).await.status, "cancelled");
    assert_eq!(rec.started(), vec![a.id.clone()]);
    assert_eq!(rec.stopped(), vec![a.id.clone()]);
    assert!(rec.running().is_empty());
}

#[tokio::test]
async fn a_tick_stops_every_capture_that_is_not_of_a_pending_recording() {
    let (pool, _d) = pool().await;
    let live = sched(&pool, 1, S11, S13).await;
    mark_status(
        &pool,
        &live.id,
        "recording",
        Some("/rec/a.ts"),
        None,
        t(NOW),
    )
    .await
    .unwrap();
    let gone = sched(&pool, 2, S11, S13).await;
    cancel(&pool, &gone.id, t(NOW)).await.unwrap();
    let rec = FakeRecorder::default();
    for id in [live.id.as_str(), gone.id.as_str(), "deleted-row"] {
        rec.run.lock().unwrap().insert(id.to_string());
    }
    tick(&pool, &rec, t(NOW)).await.unwrap();
    let mut stopped = rec.stopped();
    stopped.sort();
    let mut want = vec![gone.id.clone(), "deleted-row".to_string()];
    want.sort();
    assert_eq!(stopped, want);
    assert_eq!(rec.running(), HashSet::from([live.id.clone()]));
}

#[tokio::test]
async fn a_recording_in_progress_whose_resume_errors_is_retried_not_failed() {
    let (pool, _d) = pool().await;
    let a = sched(&pool, 1, S11, S13).await;
    mark_status(&pool, &a.id, "recording", Some(&a_file()), None, t(NOW))
        .await
        .unwrap();
    let rec = FakeRecorder {
        throw_on_start: true,
        ..Default::default()
    };
    tick(&pool, &rec, t(NOW)).await.unwrap();
    let got = status(&pool, &a.id).await;
    assert_eq!((got.status.as_str(), got.error), ("recording", None));
    // The window closes: settled (by the recorder, from disk), not failed by
    // the start that did not work.
    tick(&pool, &rec, t(AFTER_WINDOW)).await.unwrap();
    assert_eq!(status(&pool, &a.id).await.status, "completed");
}

#[tokio::test]
async fn padding_nobody_sent_is_for_tuner_channels_only() {
    let (pool, _d) = pool().await;
    let plain = |channel: i64, start: &str, stop: &str| NewRecording {
        channel_stream_id: channel as f64,
        channel_name: "c".into(),
        title: "t".into(),
        start_utc: start.into(),
        stop_utc: stop.into(),
        ..NewRecording::default()
    };
    let sports = rules::GuideRow {
        category: Some("Sports".into()),
        ..rules::GuideRow::default()
    };
    let pads = |r: Recording| (r.pad_start_secs, r.pad_stop_secs, r.extend_secs);
    // A provider channel: each minute holds one of the account's connections.
    let provider = schedule(&pool, &plain(7, S11, S13), t(NOW)).await.unwrap();
    assert_eq!(pads(provider), (0, 0, 0));
    let game = NewRecording {
        programme: Some(sports.clone()),
        ..plain(8, S11, S13)
    };
    assert_eq!(
        pads(schedule(&pool, &game, t(NOW)).await.unwrap()),
        (0, 0, 0)
    );
    // Sent, it is kept.
    let sent = NewRecording {
        pad_start_secs: Some(30),
        pad_stop_secs: Some(40),
        extend_secs: Some(50),
        ..plain(9, S11, S13)
    };
    assert_eq!(
        pads(schedule(&pool, &sent, t(NOW)).await.unwrap()),
        (30, 40, 50)
    );
    // A tuner channel keeps the defaults.
    let antenna = crate::tuner::TUNER_ID_BASE + 5_001;
    assert_eq!(
        pads(
            schedule(&pool, &plain(antenna, S11, S13), t(NOW))
                .await
                .unwrap()
        ),
        (60, 180, 0)
    );
    let game = NewRecording {
        programme: Some(sports),
        ..plain(antenna + 1, S11, S13)
    };
    assert_eq!(
        pads(schedule(&pool, &game, t(NOW)).await.unwrap()),
        (60, 180, 3600)
    );
}

#[tokio::test]
async fn a_tuner_channel_is_asked_for_ahead_of_its_recording_and_started_at_its_time() {
    let (pool, _d) = pool().await;
    let unpadded = |channel: i64, start: &str| NewRecording {
        pad_start_secs: Some(0),
        pad_stop_secs: Some(0),
        ..input(channel as f64, start, S13)
    };
    let antenna = crate::tuner::TUNER_ID_BASE + 5_001;
    let (in_10s, in_60s) = ("2026-06-17T12:00:10.000Z", "2026-06-17T12:01:00.000Z");
    let soon = schedule(&pool, &unpadded(antenna, in_10s), t(NOW))
        .await
        .unwrap();
    let later = schedule(&pool, &unpadded(antenna + 1, in_60s), t(NOW))
        .await
        .unwrap();
    // A provider channel is dialled at its start, not before.
    schedule(&pool, &unpadded(7, in_10s), t(NOW)).await.unwrap();
    let rec = FakeRecorder::default();
    let info = tick(&pool, &rec, t(NOW)).await.unwrap();
    assert_eq!(*rec.prepared.lock().unwrap(), [vec![soon.id.clone()]]);
    assert!(rec.started().is_empty());
    // Back at the first one's start, exactly.
    assert_eq!(info.next_due, Some(t(in_10s)));
    // Then for the other one's lead, not only for its start.
    let info = tick(&pool, &rec, t(in_10s)).await.unwrap();
    assert_eq!(rec.started().len(), 2);
    assert_eq!(rec.prepared.lock().unwrap()[1], Vec::<String>::new());
    assert_eq!(
        info.next_due,
        Some(t(in_60s) - chrono::TimeDelta::milliseconds(TUNE_LEAD_MS))
    );
    let info = tick(&pool, &rec, t("2026-06-17T12:00:45.000Z"))
        .await
        .unwrap();
    assert_eq!(
        rec.prepared.lock().unwrap()[2],
        std::slice::from_ref(&later.id)
    );
    assert_eq!(info.next_due, Some(t(in_60s)));
}

#[tokio::test]
async fn tick_fails_an_orphan_whose_window_closed_over_no_file() {
    // Missing, empty, and never given a path at all.
    let dir = tempfile::tempdir().unwrap();
    let empty = dir.path().join("empty.ts");
    std::fs::write(&empty, "").unwrap();
    let gone = dir.path().join("gone.ts");
    for path in [gone.to_str(), empty.to_str(), None] {
        let (pool, _d) = pool().await;
        let a = sched(&pool, 1, S11, S13).await;
        mark_status(&pool, &a.id, "recording", path, None, t(NOW))
            .await
            .unwrap();
        tick(&pool, &FakeRecorder::default(), t(AFTER_WINDOW))
            .await
            .unwrap();
        let got = status(&pool, &a.id).await;
        assert_eq!(got.status, "failed", "{path:?}");
        assert_eq!(got.error.as_deref(), Some(NO_MEDIA), "{path:?}");
    }
}

#[tokio::test]
async fn tick_fails_a_recording_whose_start_errors() {
    let (pool, _d) = pool().await;
    let a = sched(&pool, 1, S11, S13).await;
    let rec = FakeRecorder {
        throw_on_start: true,
        ..Default::default()
    };
    tick(&pool, &rec, t(NOW)).await.unwrap();
    let got = status(&pool, &a.id).await;
    assert_eq!(got.status, "failed");
    assert!(got.error.unwrap().contains("spawn_failed"));
}

#[tokio::test]
async fn scheduler_ticks_now_and_on_the_interval_until_aborted() {
    let (pool, _d) = pool().await;
    let open = sched(
        &pool,
        1,
        "2000-01-01T00:00:00.000Z",
        "2099-01-01T00:00:00.000Z",
    )
    .await;
    let rec = FakeRecorder::default();
    let job = spawn_scheduler(pool.clone(), rec.clone(), Duration::from_millis(30));
    // The first tick starts it; later ticks see it running and leave it.
    wait_for(|| !rec.started().is_empty()).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(rec.started(), vec![open.id.clone()]);
    job.abort();
    assert!(job.await.unwrap_err().is_cancelled());
}

async fn wait_for(mut f: impl FnMut() -> bool) {
    for _ in 0..250 {
        if f() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("condition not met in 5 s");
}

// ---- FfmpegRecorder (shell stub) ---------------------------------------------------

// Long-running snippets touch `$c/ready` once their traps are set, so a test
// never signals a shell that has not installed them yet (Rig::ready).

/// Runs until signalled; dies of SIGTERM.
const UNTIL_TERM: &str = "echo x > \"$out\"\ntouch \"$c/ready\"\nexec sleep 30\n";
/// Like real ffmpeg: traps SIGTERM, exits 255 (no signal).
const TRAP_255: &str = "echo x > \"$out\"\ntrap 'kill $! 2>/dev/null; exit 255' TERM\n\
    touch \"$c/ready\"\nsleep 30 &\nwait\n";
/// ffmpeg flushing the file: on SIGTERM it leaves `$c/term`, then exits 0 only
/// once the test has made `$c/flushed` (Rig::flushing, Rig::flush). A fixed
/// flush time raced the test's own timer: a test thread that woke later than
/// the flush took saw the stop already resolved.
const HELD_TERM: &str = "echo x > \"$out\"\ntrap 'kill $! 2>/dev/null; touch \"$c/term\"; \
    while [ ! -e \"$c/flushed\" ] && [ -d \"$c\" ]; do sleep 0.05; done; exit 0' TERM\n\
    touch \"$c/ready\"\nsleep 30 &\nwait\n";

struct Stub {
    dir: tempfile::TempDir,
}

impl Stub {
    /// `run` is sourced with `$out` set to the output file (the last arg).
    /// The argv file is renamed into place: the shell writes it one argument
    /// at a time, and a test that read it mid-write saw a non-empty list
    /// without the upstream URL or `-t` (CI, 2026-10).
    fn new(run: &str) -> Stub {
        let dir = tempfile::tempdir().unwrap();
        let ctl = dir.path().join("ctl");
        std::fs::create_dir_all(&ctl).unwrap();
        std::fs::write(ctl.join("run"), run).unwrap();
        let bin = dir.path().join("ffmpeg");
        std::fs::write(
            &bin,
            format!(
                "#!/bin/sh\n[ \"$1\" = --probe ] && exit 0\nc='{}'\n\
                 for a in \"$@\"; do printf '%s\\n' \"$a\"; done > \"$c/argv.tmp\"\n\
                 mv \"$c/argv.tmp\" \"$c/argv\"\n\
                 echo $$ > \"$c/pid\"\neval \"out=\\${{$#}}\"\n\
                 . \"$c/run\"\n",
                ctl.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        // Linux: a fork while the stub was open for writing makes exec fail
        // ETXTBSY until that child execs. One clean exec settles it.
        for _ in 0..100 {
            match std::process::Command::new(&bin).arg("--probe").status() {
                Err(e) if e.raw_os_error() == Some(26) => {
                    std::thread::sleep(Duration::from_millis(10))
                }
                r => {
                    assert!(r.unwrap().success());
                    break;
                }
            }
        }
        Stub { dir }
    }

    fn bin(&self) -> String {
        self.dir
            .path()
            .join("ffmpeg")
            .to_string_lossy()
            .into_owned()
    }

    fn rec_dir(&self) -> String {
        self.dir.path().join("rec").to_string_lossy().into_owned()
    }

    fn argv(&self) -> Vec<String> {
        std::fs::read_to_string(self.dir.path().join("ctl/argv"))
            .unwrap_or_default()
            .lines()
            .map(String::from)
            .collect()
    }

    fn pid(&self) -> i32 {
        self.try_pid().unwrap()
    }

    /// None while the stub is between truncating and writing its pid file.
    fn try_pid(&self) -> Option<i32> {
        std::fs::read_to_string(self.dir.path().join("ctl/pid"))
            .ok()?
            .trim()
            .parse()
            .ok()
    }
}

struct Rig {
    pool: SqlitePool,
    state: AppState,
    rec: FfmpegRecorder,
    stub: Stub,
    _db: tempfile::TempDir,
}

/// A recorder on the stub at a fixed clock (`AppState` supplies the tracker,
/// remux and egress proxy, as in prod). No SIGKILL backstop: a stub's trap
/// handler on a busy machine must not race a grace timer in tests that are
/// not about the backstop.
async fn rig(run: &str, now: &'static str, extra: &[(&str, &str)]) -> Rig {
    rig_clock(run, Box::new(move || t(now)), extra).await
}

/// A test clock the test moves by hand.
#[derive(Clone)]
struct Hands(Arc<Mutex<DateTime<Utc>>>);

impl Hands {
    fn at(now: &str) -> Hands {
        Hands(Arc::new(Mutex::new(t(now))))
    }
    fn set(&self, now: &str) {
        *self.0.lock().unwrap() = t(now);
    }
    fn clock(&self) -> Clock {
        let h = self.0.clone();
        Box::new(move || *h.lock().unwrap())
    }
}

/// No SIGKILL backstop unless a test asks for one: a stub's trap handler on a
/// busy machine must not race a grace timer.
const NO_BACKSTOP: Duration = Duration::from_secs(3600);

/// The supervisor's timings shortened for stubs: quick looks, quick retries
/// that never end. Stall detection stays out of the way unless a test shortens
/// it.
fn fast() -> Tuning {
    Tuning {
        kill_grace: NO_BACKSTOP,
        redial: Duration::from_millis(20),
        redial_max: Duration::from_millis(100),
        max_deaths: u32::MAX,
        watch_every: Duration::from_millis(20),
        backoff: Duration::from_millis(20),
        backoff_max: Duration::from_millis(100),
        ..Tuning::default()
    }
}

/// `rig` with its timings changed by `tune`.
async fn rig_with(run: &str, now: &'static str, tune: impl FnOnce(&mut Tuning)) -> Rig {
    let mut tuning = fast();
    tune(&mut tuning);
    rig_tuned(run, Box::new(move || t(now)), &[], tuning).await
}

async fn rig_clock(run: &str, clock: Clock, extra: &[(&str, &str)]) -> Rig {
    rig_tuned(run, clock, extra, fast()).await
}

async fn rig_tuned(run: &str, clock: Clock, extra: &[(&str, &str)], tuning: Tuning) -> Rig {
    let stub = Stub::new(run);
    let (pool, db_dir) = pool().await;
    let (bin, dir) = (stub.bin(), stub.rec_dir());
    let mut pairs = vec![
        ("DVR_ENABLED", "1"),
        ("DVR_DIR", dir.as_str()),
        ("IPTV_FFMPEG_BIN", bin.as_str()),
        ("XTREAM_HOST", "https://prov.example"),
        ("XTREAM_USERNAME", "u"),
        ("XTREAM_PASSWORD", "p"),
    ];
    pairs.extend_from_slice(extra);
    let config = Arc::new(test_config(&pairs));
    let state = AppState::new(pool.clone(), config.clone());
    let rec = FfmpegRecorder::with_clock(
        pool.clone(),
        config.clone(),
        state.streams.clone(),
        clock,
        tuning,
    );
    Rig {
        pool,
        state,
        rec,
        stub,
        _db: db_dir,
    }
}

impl Rig {
    /// A due recording (11:00-13:00 on channel 7), started through tick.
    async fn started(&self) -> Recording {
        let r = sched(&self.pool, 7, S11, S13).await;
        tick(&self.pool, &self.rec, t(NOW)).await.unwrap();
        status(&self.pool, &r.id).await
    }

    async fn ready(&self) {
        let f = self.stub.dir.path().join("ctl/ready");
        wait_for(|| f.exists()).await;
    }

    /// HELD_TERM got its SIGTERM and now holds its exit until [`Rig::flush`].
    async fn flushing(&self) {
        let f = self.stub.dir.path().join("ctl/term");
        wait_for(|| f.exists()).await;
    }

    fn flush(&self) {
        std::fs::write(self.stub.dir.path().join("ctl/flushed"), "").unwrap();
    }

    async fn exited(&self, id: &str) -> Recording {
        wait_for(|| !self.rec.running().contains(id)).await;
        status(&self.pool, id).await
    }

    fn slot_held(&self, id: &str) -> bool {
        self.state.streams.tracker.has(&record_session_id(id))
    }
}

fn kill(pid: i32, sig: i32) {
    // SAFETY: signalling the stub process this test spawned.
    unsafe {
        libc::kill(pid, sig);
    }
}

/// How many times ffmpeg was started for the recording.
fn attempts(dir: &std::path::Path) -> usize {
    journal::read(dir)
        .iter()
        .filter(|e| matches!(e, journal::Event::Start { .. }))
        .count()
}

#[tokio::test]
async fn recorder_spawns_ffmpeg_on_the_live_url_into_the_first_part() {
    let r = rig(UNTIL_TERM, NOW, &[]).await;
    let row = r.started().await;
    assert_eq!(row.status, "recording");
    let dir = r.rec.file_path_for(&row.id);
    assert_eq!(row.file_path.as_deref(), dir.to_str());
    assert!(r.rec.running().contains(&row.id));
    r.ready().await;
    let argv = r.stub.argv();
    assert!(argv.contains(&"https://prov.example/live/u/p/7.ts".to_string()));
    // 13:00 plus the 3 min end padding, from 12:00 on the recorder's clock.
    assert_eq!(after(&argv, "-t"), (3780 + ORPHAN_BOUND_SECS).to_string());
    assert!(after(&argv, "-http_proxy").starts_with("http://127.0.0.1:"));
    assert_eq!(
        argv.last().map(String::as_str),
        dir.join("part-0001.ts").to_str()
    );
    r.rec.stop(&row.id).await;
    // Interrupted inside its window: still a recording, to be resumed.
    assert_eq!(status(&r.pool, &row.id).await.status, "recording");
}

#[tokio::test]
async fn an_early_exit_inside_the_window_is_a_reconnect_not_completed() {
    // ffmpeg writes a little and exits 0: the upstream closed the stream.
    let hands = Hands::at(NOW);
    let r = rig_clock("echo x > \"$out\"\nexit 0\n", hands.clock(), &[]).await;
    let row = r.started().await;
    let dir = r.rec.file_path_for(&row.id);
    wait_for(|| {
        journal::list_parts(&dir)
            .iter()
            .filter(|p| p.bytes > 0)
            .count()
            >= 3
    })
    .await;
    let got = status(&r.pool, &row.id).await;
    assert_eq!(
        got.status, "recording",
        "a clean exit mid-window is not the end"
    );
    assert!(r.rec.running().contains(&row.id));
    // Coverage is kept current while it records.
    wait_for(|| attempts(&dir) >= 5).await;
    assert!(status(&r.pool, &row.id).await.bytes.unwrap_or(0) >= 6);
    // The window closes: now it is complete, every part kept.
    hands.set(AFTER_WINDOW);
    tick(&r.pool, &r.rec, t(AFTER_WINDOW)).await.unwrap();
    let got = status(&r.pool, &row.id).await;
    assert_eq!((got.status.as_str(), got.error), ("completed", None));
    assert!(!r.rec.running().contains(&row.id));
    let parts = journal::list_parts(&dir);
    assert!(parts.len() >= 5);
    // The close can stop the last attempt before its first byte.
    let (last, whole) = parts.split_last().unwrap();
    let read = |p: &journal::PartFile| std::fs::read(&p.path).unwrap();
    assert!(whole.iter().all(|p| read(p) == b"x\n"));
    assert!(matches!(read(last).as_slice(), b"" | b"x\n"));
    assert_eq!(
        got.bytes,
        Some(parts.iter().map(|p| read(p).len() as i64).sum())
    );
    // The clock stood at 12:00 throughout, so almost none of 11:00-13:00 is
    // covered: completed, and marked partial rather than silently short.
    assert!(got.partial && got.gap_secs.unwrap() > 7000.0);
    assert!(dir.join(journal::MANIFEST).exists());
}

#[tokio::test]
async fn a_recording_that_never_captured_anything_fails_when_its_window_closes() {
    let hands = Hands::at(NOW);
    let r = rig_clock("exit 1\n", hands.clock(), &[]).await;
    let row = r.started().await;
    let dir = r.rec.file_path_for(&row.id);
    // Inside the window a failing ffmpeg is retried, not final.
    wait_for(|| attempts(&dir) >= 3).await;
    assert_eq!(status(&r.pool, &row.id).await.status, "recording");
    assert!(r.rec.running().contains(&row.id));
    hands.set(AFTER_WINDOW);
    tick(&r.pool, &r.rec, t(AFTER_WINDOW)).await.unwrap();
    let got = status(&r.pool, &row.id).await;
    assert_eq!(got.status, "failed");
    // code=1, or SIGTERM when the close caught an attempt before its exit.
    let error = got.error.unwrap();
    assert!(
        error.starts_with("no data captured: ffmpeg exited code="),
        "{error}"
    );
    assert!(!r.slot_held(&row.id));
}

#[tokio::test]
async fn a_killed_ffmpeg_inside_the_window_is_redialled_into_a_new_part() {
    let r = rig(UNTIL_TERM, NOW, &[]).await;
    let row = r.started().await;
    r.ready().await;
    let dir = r.rec.file_path_for(&row.id);
    let first = r.stub.pid();
    kill(first, libc::SIGKILL);
    wait_for(|| r.stub.try_pid().is_some_and(|p| p != first)).await;
    wait_for(|| {
        journal::list_parts(&dir)
            .iter()
            .filter(|p| p.bytes > 0)
            .count()
            == 2
    })
    .await;
    assert_eq!(status(&r.pool, &row.id).await.status, "recording");
    assert!(r.rec.running().contains(&row.id));
    assert!(
        r.slot_held(&row.id),
        "the tuner is kept across the reconnect"
    );
    assert_eq!(std::fs::read(dir.join("part-0001.ts")).unwrap(), b"x\n");
    let ends: Vec<String> = journal::read(&dir)
        .into_iter()
        .filter_map(|e| match e {
            journal::Event::End {
                part: 1, reason, ..
            } => Some(reason),
            _ => None,
        })
        .collect();
    assert_eq!(ends, ["ffmpeg exited code=null signal=SIGKILL"]);
    r.rec.stop(&row.id).await;
}

#[tokio::test]
async fn a_shutdown_inside_the_window_leaves_it_recording_and_the_next_tick_resumes() {
    // Real ffmpeg traps our SIGTERM (shutdown) and exits 255.
    let r = rig(TRAP_255, NOW, &[]).await;
    let row = r.started().await;
    r.ready().await;
    r.rec.stop_all(Duration::from_secs(5)).await;
    assert!(!r.rec.running().contains(&row.id));
    assert!(!r.slot_held(&row.id));
    assert_eq!(status(&r.pool, &row.id).await.status, "recording");
    // ...and the next tick resumes it, beside what it had.
    tick(&r.pool, &r.rec, t(NOW)).await.unwrap();
    assert!(r.rec.running().contains(&row.id));
    let dir = r.rec.file_path_for(&row.id);
    wait_for(|| journal::list_parts(&dir).len() == 2).await;
    assert_eq!(std::fs::read(dir.join("part-0001.ts")).unwrap(), b"x\n");
    r.rec.stop(&row.id).await;
}

#[tokio::test]
async fn a_sigterm_after_the_window_completes() {
    for run in [UNTIL_TERM, TRAP_255] {
        let r = rig(run, AFTER_WINDOW, &[]).await;
        let row = sched(&r.pool, 7, S11, S13).await;
        // Started mid-window, stopped by a tick past stop_utc.
        tick(&r.pool, &r.rec, t(NOW)).await.unwrap();
        r.ready().await;
        tick(&r.pool, &r.rec, t(AFTER_WINDOW)).await.unwrap();
        let got = status(&r.pool, &row.id).await;
        assert_eq!(got.status, "completed", "{run}");
        assert!(!r.rec.running().contains(&row.id));
    }
}

/// Simulator seed 24: ffmpeg hung before its first write for the whole
/// window, then died of our SIGTERM at stop_utc.
#[tokio::test]
async fn a_recorder_that_wrote_nothing_fails_instead_of_completing() {
    for run in [
        "touch \"$c/ready\"\nexec sleep 30\n",
        ": > \"$out\"\ntouch \"$c/ready\"\nexec sleep 30\n",
        ": > \"$out\"\ntrap 'kill $! 2>/dev/null; exit 255' TERM\ntouch \"$c/ready\"\nsleep 30 &\nwait\n",
        // A clean exit over nothing is no recording either.
        "touch \"$c/ready\"\nexit 0\n",
    ] {
        let r = rig(run, AFTER_WINDOW, &[]).await;
        let row = r.started().await;
        r.ready().await;
        tick(&r.pool, &r.rec, t(AFTER_WINDOW)).await.unwrap();
        let got = r.exited(&row.id).await;
        assert_eq!(got.status, "failed", "{run}");
        let error = got.error.unwrap();
        assert!(error.starts_with("no data captured: "), "{run}: {error}");
        assert!(!r.slot_held(&row.id));
    }
}

// ---- the provider dropped inside the window ----------------------------------------

#[test]
fn the_provider_is_redialled_slower_each_time() {
    let t = Tuning {
        redial: super::capture::PROVIDER_REDIAL,
        ..Tuning::default()
    };
    let waits: Vec<u64> = (1..=7).map(|n| t.wait(true, n).as_secs()).collect();
    assert_eq!(waits, [10, 20, 40, 80, 160, 300, 300]);
    assert_eq!(t.max_deaths, 8);
    // A tuner in the house may be asked again at once.
    assert!(t.wait(false, 1) < Duration::from_secs(1));
}

#[tokio::test]
async fn the_connection_is_given_back_until_the_redial_and_a_viewer_can_have_it() {
    let r = rig_tuned(
        UNTIL_TERM,
        Box::new(|| t(NOW)),
        &[("IPTV_MAX_UPSTREAM_CONNECTIONS", "1")],
        Tuning {
            redial: Duration::from_millis(400),
            ..fast()
        },
    )
    .await;
    let row = r.started().await;
    r.ready().await;
    let dir = r.rec.file_path_for(&row.id);
    kill(r.stub.pid(), libc::SIGKILL);
    wait_for(|| !r.slot_held(&row.id)).await;
    assert!(r.rec.running().contains(&row.id));
    // Somebody tunes a channel in the meantime: the recording waits for them.
    let tracker = &r.state.streams.tracker;
    tracker
        .try_acquire(Acquire {
            sub: "plex:viewer".into(),
            session_id: "live:1:plex:viewer:1".into(),
            kind: Kind::Remux,
            resource_id: "1".into(),
            ip: None,
            title: None,
            kind_cap: None,
            replace_live: false,
        })
        .unwrap();
    tokio::time::sleep(Duration::from_millis(1000)).await;
    assert_eq!(attempts(&dir), 1, "dialled over the viewer");
    tracker.release("live:1:plex:viewer:1");
    wait_for(|| attempts(&dir) == 2).await;
    assert!(r.slot_held(&row.id));
    r.rec.stop(&row.id).await;
}

#[tokio::test]
async fn a_provider_that_keeps_dropping_it_ends_the_recording_with_what_it_has() {
    let bound = |t: &mut Tuning| t.max_deaths = 3;
    let r = rig_with("echo x > \"$out\"\nexit 1\n", NOW, bound).await;
    let row = r.started().await;
    let got = r.exited(&row.id).await;
    assert_eq!((got.status.as_str(), got.partial), ("completed", true));
    // Given up: later ticks dial no more.
    tick(&r.pool, &r.rec, t(NOW)).await.unwrap();
    assert_eq!(attempts(&r.rec.file_path_for(&row.id)), 3);
    assert!(!r.slot_held(&row.id) && r.rec.running().is_empty());

    let r = rig_with("exit 1\n", NOW, bound).await;
    let row = r.started().await;
    let got = r.exited(&row.id).await;
    assert_eq!(got.status, "failed");
    assert_eq!(
        got.error.as_deref(),
        Some("no data captured: ffmpeg exited code=1 signal= (gave up after 3 tries)")
    );
}

/// One whole TS packet starting a video PES stamped `secs`.
pub(super) fn ts_packet(secs: u64) -> Vec<u8> {
    let pts = secs * 90_000;
    let mut p = vec![0x47, 0x41, 0x00, 0x10, 0, 0, 1, 0xE0, 0, 0, 0x80, 0x80, 5];
    p.extend([
        0x21 | ((pts >> 29) as u8 & 0x0E),
        (pts >> 22) as u8,
        1 | (pts >> 14) as u8,
        (pts >> 7) as u8,
        1 | (pts << 1) as u8,
    ]);
    p.resize(188, 0xFF);
    p
}

#[tokio::test]
async fn a_redialled_part_goes_on_from_the_timestamps_of_the_one_before() {
    // Stamped 90 s, then an earlier picture (B-frames), then half a packet.
    let run = "cat \"$c/media\" > \"$out\"\ntouch \"$c/ready\"\nexec sleep 30\n";
    let r = rig(run, NOW, &[]).await;
    let media = [&ts_packet(90)[..], &ts_packet(89), &ts_packet(95)[..100]].concat();
    std::fs::write(r.stub.dir.path().join("ctl/media"), media).unwrap();
    let row = r.started().await;
    r.ready().await;
    let first = r.stub.pid();
    kill(first, libc::SIGKILL);
    wait_for(|| r.stub.try_pid().is_some_and(|p| p != first)).await;
    assert_eq!(after(&r.stub.argv(), "-output_ts_offset"), "88.700");
    r.rec.stop(&row.id).await;
}

#[tokio::test]
async fn a_handover_asked_for_between_two_dials_is_answered_at_once() {
    let slow = |t: &mut Tuning| t.redial = Duration::from_secs(60);
    let r = rig_with("echo x > \"$out\"\nexit 1\n", NOW, slow).await;
    let row = r.started().await;
    wait_for(|| !r.slot_held(&row.id)).await;
    let next = sched(&r.pool, 7, S13, "2026-06-17T14:00:00.000Z").await;
    let asked = r.rec.hand_over(&row.id, &next, t(S13));
    let answer = tokio::time::timeout(Duration::from_secs(5), asked).await;
    assert_eq!(answer.expect("answered while it waits"), None);
    r.rec.stop(&row.id).await;
}

#[tokio::test]
async fn an_exit_after_a_cancel_keeps_cancelled_and_removes_the_parts() {
    let r = rig("echo x > \"$out\"\nexec sleep 30\n", NOW, &[]).await;
    let row = r.started().await;
    let dir = r.rec.file_path_for(&row.id);
    wait_for(|| dir.join("part-0001.ts").exists()).await;
    mark_status(&r.pool, &row.id, "cancelled", None, None, t(NOW))
        .await
        .unwrap();
    r.rec.stop(&row.id).await;
    assert_eq!(status(&r.pool, &row.id).await.status, "cancelled");
    assert!(!dir.exists());
    // A cancel that never reached the recorder still ends the retries.
    let r = rig("exit 1\n", NOW, &[]).await;
    let row = sched(&r.pool, 7, S11, S13).await;
    mark_status(&r.pool, &row.id, "cancelled", None, None, t(NOW))
        .await
        .unwrap();
    assert!(r.rec.start(&row, t(S13)).await.unwrap().is_some());
    assert_eq!(r.exited(&row.id).await.status, "cancelled");
    assert!(!r.rec.file_path_for(&row.id).exists());
}

#[tokio::test]
async fn stderr_with_creds_is_scrubbed_without_disturbing_the_recording() {
    let r = rig(
        "echo x > \"$out\"\necho 'error opening https://prov.example/live/u/p/7.ts' >&2\nexit 0\n",
        AFTER_WINDOW,
        &[],
    )
    .await;
    let row = r.started().await;
    // Past its window on the recorder's clock: no reconnect.
    assert_eq!(r.exited(&row.id).await.status, "recording");
    tick(&r.pool, &r.rec, t(AFTER_WINDOW)).await.unwrap();
    assert_eq!(status(&r.pool, &row.id).await.status, "completed");
}

#[tokio::test]
async fn a_spawn_error_fails_the_row_and_releases_the_slot() {
    let (pool, _d) = pool().await;
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("no-ffmpeg").to_string_lossy().into_owned();
    let rec_dir = dir.path().join("rec").to_string_lossy().into_owned();
    let state = AppState::new(
        pool.clone(),
        Arc::new(test_config(&[
            ("DVR_ENABLED", "1"),
            ("DVR_DIR", rec_dir.as_str()),
            ("IPTV_FFMPEG_BIN", missing.as_str()),
            ("XTREAM_HOST", "https://prov.example"),
            // Not one letter: the scrubber would redact it inside the message.
            ("XTREAM_USERNAME", "user1"),
            ("XTREAM_PASSWORD", "pass1"),
        ])),
    );
    let rec = state.dvr.clone().unwrap();
    let row = sched(
        &pool,
        9,
        "2000-01-01T00:00:00.000Z",
        "2099-01-01T00:00:00.000Z",
    )
    .await;
    tick(&pool, &rec, Utc::now()).await.unwrap();
    let got = status(&pool, &row.id).await;
    assert_eq!(got.status, "failed");
    assert!(got.error.unwrap().contains("No such file"), "ENOENT");
    assert!(!rec.running().contains(&row.id));
    assert!(!state.streams.tracker.has(&record_session_id(&row.id)));
}

#[tokio::test]
async fn stop_resolves_only_once_ffmpeg_has_exited() {
    let r = rig(HELD_TERM, NOW, &[]).await;
    let row = r.started().await;
    r.ready().await;
    let stopping = tokio::spawn({
        let rec = r.rec.clone();
        let id = row.id.clone();
        async move { rec.stop(&id).await }
    });
    r.flushing().await;
    assert!(!stopping.is_finished(), "ffmpeg is still flushing");
    r.flush();
    stopping.await.unwrap();
    assert!(!r.rec.running().contains(&row.id));
    // Unknown and already-exited ids resolve at once.
    tokio::time::timeout(Duration::from_millis(50), r.rec.stop("unknown"))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_millis(50), r.rec.stop(&row.id))
        .await
        .unwrap();
}

#[tokio::test]
async fn sigkill_backstop_fires_only_while_ffmpeg_still_runs() {
    // Ignores SIGTERM: killed after the (test) 1 s grace.
    let r = rig_with(
        "trap '' TERM\ntouch \"$c/ready\"\nexec sleep 30\n",
        AFTER_WINDOW,
        |t| t.kill_grace = Duration::from_secs(1),
    )
    .await;
    let row = r.started().await;
    r.ready().await;
    tokio::time::timeout(Duration::from_secs(3), r.rec.finish(&row.id))
        .await
        .unwrap();
    let got = status(&r.pool, &row.id).await;
    assert_eq!(got.status, "failed");
    assert_eq!(
        got.error.as_deref(),
        Some("no data captured: ffmpeg exited code=null signal=SIGKILL")
    );
    // Obeys SIGTERM: never escalated.
    let r = rig(UNTIL_TERM, AFTER_WINDOW, &[]).await;
    let row = r.started().await;
    r.ready().await;
    r.rec.finish(&row.id).await;
    let got = status(&r.pool, &row.id).await;
    assert_eq!(got.status, "completed");
    assert_eq!(got.error, None);
}

#[tokio::test]
async fn tick_waits_for_the_real_exit_before_completing() {
    let r = rig(HELD_TERM, AFTER_WINDOW, &[]).await;
    let row = r.started().await;
    r.ready().await;
    let ticking = tokio::spawn({
        let (pool, rec) = (r.pool.clone(), r.rec.clone());
        async move { tick(&pool, &rec, t(AFTER_WINDOW)).await.unwrap() }
    });
    r.flushing().await;
    // Signalled but still writing: not completed yet.
    assert_eq!(status(&r.pool, &row.id).await.status, "recording");
    assert!(!ticking.is_finished());
    r.flush();
    ticking.await.unwrap();
    assert_eq!(status(&r.pool, &row.id).await.status, "completed");
    assert!(!r.rec.running().contains(&row.id));
}

#[tokio::test]
async fn a_stopped_recording_that_exits_non_zero_stays_failed() {
    let r = rig(
        "trap 'kill $! 2>/dev/null; exit 1' TERM\ntouch \"$c/ready\"\nsleep 30 &\nwait\n",
        AFTER_WINDOW,
        &[],
    )
    .await;
    let row = r.started().await;
    r.ready().await;
    tick(&r.pool, &r.rec, t(AFTER_WINDOW)).await.unwrap();
    let got = status(&r.pool, &row.id).await;
    assert_eq!(got.status, "failed");
    assert!(got.error.unwrap().contains("code=1"));
}

// ---- upstream accounting ------------------------------------------------------------

#[tokio::test]
async fn defers_while_a_viewer_holds_the_one_upstream_then_records() {
    let r = rig(UNTIL_TERM, NOW, &[("IPTV_MAX_UPSTREAM_CONNECTIONS", "1")]).await;
    let row = sched(&r.pool, 9, S11, S13).await;
    let tracker = &r.state.streams.tracker;
    tracker
        .try_acquire(Acquire {
            sub: "plex:viewer".into(),
            session_id: "live:1:plex:viewer:1".into(),
            kind: Kind::Remux,
            resource_id: "1".into(),
            ip: None,
            title: None,
            kind_cap: None,
            replace_live: false,
        })
        .unwrap();
    tick(&r.pool, &r.rec, t(NOW)).await.unwrap();
    assert!(r.rec.running().is_empty(), "no ffmpeg over the cap");
    assert_eq!(status(&r.pool, &row.id).await.status, "scheduled");

    tracker.release("live:1:plex:viewer:1");
    tick(&r.pool, &r.rec, t(NOW)).await.unwrap();
    assert!(r.rec.running().contains(&row.id));
    assert_eq!(status(&r.pool, &row.id).await.status, "recording");
    let slot = tracker
        .list()
        .into_iter()
        .find(|s| s.session_id == record_session_id(&row.id))
        .unwrap();
    assert_eq!((slot.kind, slot.resource_id.as_str()), (Kind::Live, "9"));
    assert_eq!(slot.sub, format!("dvr:{}", row.id));
    r.rec.stop(&row.id).await;
}

#[tokio::test]
async fn defers_when_the_tracker_is_full_of_vod_sessions() {
    let r = rig(UNTIL_TERM, NOW, &[("IPTV_MAX_UPSTREAM_CONNECTIONS", "1")]).await;
    let row = sched(&r.pool, 9, S11, S13).await;
    let tracker = &r.state.streams.tracker;
    // VOD opens no provider connection, so only tryAcquire stands in the way.
    for i in 0..r.state.config.iptv_max_concurrent_streams {
        tracker
            .try_acquire(Acquire {
                sub: format!("plex:vod{i}"),
                session_id: format!("vod:{i}"),
                kind: Kind::Vod,
                resource_id: format!("v{i}"),
                ip: None,
                title: None,
                kind_cap: None,
                replace_live: false,
            })
            .unwrap();
    }
    tick(&r.pool, &r.rec, t(NOW)).await.unwrap();
    assert!(r.rec.running().is_empty());
    assert_eq!(status(&r.pool, &row.id).await.status, "scheduled");
    assert!(!r.slot_held(&row.id), "no phantom slot");

    tracker.release("vod:0");
    tick(&r.pool, &r.rec, t(NOW)).await.unwrap();
    assert_eq!(status(&r.pool, &row.id).await.status, "recording");
    r.rec.stop(&row.id).await;
}

#[tokio::test]
async fn the_slot_is_released_when_ffmpeg_exits_and_heartbeats_while_it_runs() {
    let r = rig("exit 0\n", AFTER_WINDOW, &[]).await;
    let row = sched(&r.pool, 9, S11, S13).await;
    assert!(r.rec.start(&row, t(S13)).await.unwrap().is_some());
    r.exited(&row.id).await;
    assert!(!r.slot_held(&row.id));

    let r = rig(UNTIL_TERM, NOW, &[]).await;
    let row = r.started().await;
    assert!(r.slot_held(&row.id));
    r.rec.heartbeat();
    r.rec.stop(&row.id).await;
    assert!(!r.slot_held(&row.id));
}

// ---- routes -------------------------------------------------------------------------

struct App {
    app: Router,
    pool: SqlitePool,
    state: AppState,
    dir: tempfile::TempDir,
    stub: Stub,
}

struct Res {
    status: StatusCode,
    headers: HeaderMap,
    body: Bytes,
}

impl Res {
    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap()
    }
    fn header(&self, k: &str) -> &str {
        self.headers.get(k).unwrap().to_str().unwrap()
    }
}

fn bearer(sub: &str, role: &str) -> String {
    let now = Utc::now().timestamp();
    let claims = InternalClaims {
        iss: "eex".into(),
        sub: sub.into(),
        role: role.into(),
        auth_mode: "plex".into(),
        server_id: "srv".into(),
        device_id: None,
        req_id: "r1".into(),
        iat: now,
        exp: now + 60,
    };
    format!(
        "Bearer {}",
        internal_principal::encrypt_with_secret(PRINCIPAL_SECRET.as_bytes(), &claims)
    )
}

async fn app_with(mode: &str, dvr: &str) -> App {
    app_cfg(mode, dvr, &[]).await
}

async fn app_cfg(mode: &str, dvr: &str, extra: &[(&str, &str)]) -> App {
    let stub = Stub::new(": > \"$out\"\nexec sleep 30\n");
    let (pool, dir) = pool().await;
    let (bin, rec_dir) = (stub.bin(), stub.rec_dir());
    let mut pairs = vec![
        ("MEDIA_INTERNAL_PRINCIPAL_MODE", mode),
        ("INTERNAL_PRINCIPAL_SECRET", PRINCIPAL_SECRET),
        ("DVR_ENABLED", dvr),
        ("DVR_DIR", rec_dir.as_str()),
        ("IPTV_FFMPEG_BIN", bin.as_str()),
        ("XTREAM_HOST", "https://prov.example"),
        ("XTREAM_USERNAME", "u"),
        ("XTREAM_PASSWORD", "p"),
    ];
    pairs.extend_from_slice(extra);
    let config = test_config(&pairs);
    let state = AppState::new(pool.clone(), Arc::new(config));
    App {
        app: router(state.clone()),
        pool,
        state,
        dir,
        stub,
    }
}

async fn app() -> App {
    app_with("enforce", "1").await
}

const FUTURE_START: &str = "2099-01-01T10:00:00.000Z";
const FUTURE_STOP: &str = "2099-01-01T11:00:00.000Z";

fn body(channel: i64, start: &str, stop: &str) -> String {
    json!({
        "channel_stream_id": channel,
        "channel_name": "BBC One",
        "title": "News",
        "start_utc": start,
        "stop_utc": stop,
    })
    .to_string()
}

fn valid_body() -> String {
    body(42, FUTURE_START, FUTURE_STOP)
}

impl App {
    async fn call(
        &self,
        method: Method,
        uri: &str,
        who: Option<(&str, &str)>,
        headers: &[(&str, &str)],
        body: &str,
    ) -> Res {
        let mut req = axum::http::Request::builder().method(method).uri(uri);
        if let Some((sub, role)) = who {
            req = req.header(header::AUTHORIZATION, bearer(sub, role));
        }
        for (k, v) in headers {
            req = req.header(*k, *v);
        }
        let res = self
            .app
            .clone()
            .oneshot(req.body(Body::from(body.to_string())).unwrap())
            .await
            .unwrap();
        Res {
            status: res.status(),
            headers: res.headers().clone(),
            body: axum::body::to_bytes(res.into_body(), usize::MAX)
                .await
                .unwrap(),
        }
    }

    /// As the admin `plex:42`.
    async fn admin(&self, method: Method, uri: &str, body: &str) -> Res {
        self.call(method, uri, Some(("plex:42", "admin")), &[], body)
            .await
    }

    async fn post(&self, body: &str) -> Res {
        self.admin(Method::POST, "/api/dvr/recordings", body).await
    }

    async fn get(&self, uri: &str) -> Res {
        self.call(Method::GET, uri, Some(("plex:42", "user")), &[], "")
            .await
    }

    async fn play(&self, id: &str, range: Option<&str>) -> Res {
        let headers: Vec<(&str, &str)> = range.map(|r| ("range", r)).into_iter().collect();
        self.call(
            Method::GET,
            &format!("/api/dvr/recordings/{id}/play"),
            Some(("plex:42", "user")),
            &headers,
            "",
        )
        .await
    }

    /// A completed recording over a real file of `bytes` bytes.
    async fn completed(&self, bytes: usize) -> (String, PathBuf) {
        let file = self
            .dir
            .path()
            .join(format!("{}.ts", ulid::Ulid::generate()));
        std::fs::write(&file, vec![1u8; bytes]).unwrap();
        let r = schedule(
            &self.pool,
            &input(42.0, FUTURE_START, FUTURE_STOP),
            Utc::now(),
        )
        .await
        .unwrap();
        mark_status(
            &self.pool,
            &r.id,
            "completed",
            Some(file.to_str().unwrap()),
            None,
            Utc::now(),
        )
        .await
        .unwrap();
        (r.id, file)
    }
}

#[tokio::test]
async fn dvr_routes_exist_only_with_dvr_enabled() {
    let a = app_with("enforce", "0").await;
    assert!(a.state.dvr.is_none());
    assert_eq!(
        a.get("/api/dvr/recordings").await.status,
        StatusCode::NOT_FOUND
    );
    let a = app().await;
    assert_eq!(a.get("/api/dvr/recordings").await.status, StatusCode::OK);
    // Behind the principal layer like every /api route.
    let res = a
        .call(Method::GET, "/api/dvr/recordings", None, &[], "")
        .await;
    assert_eq!(res.status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn post_schedules_validates_and_refuses_bad_json() {
    let a = app().await;
    let res = a.post(&valid_body()).await;
    assert_eq!(res.status, StatusCode::CREATED);
    assert_eq!(res.json()["recording"]["status"], "scheduled");
    assert_eq!(res.json()["recording"]["title"], "News");

    let res = a
        .post(&body(
            42,
            "2000-01-01T00:00:00.000Z",
            "2000-01-01T01:00:00.000Z",
        ))
        .await;
    assert_eq!(res.status, StatusCode::BAD_REQUEST);
    assert_eq!(res.json()["error"], "already_ended");

    let res = a.post("{not json").await;
    assert_eq!(res.status, StatusCode::BAD_REQUEST);
    assert_eq!(res.json()["error"], "invalid_json");

    // Not an admin.
    let res = a
        .call(
            Method::POST,
            "/api/dvr/recordings",
            Some(("plex:7", "user")),
            &[],
            &valid_body(),
        )
        .await;
    assert_eq!(res.status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn post_refuses_an_overlap_on_the_same_channel_but_not_back_to_back() {
    let a = app().await;
    assert_eq!(a.post(&valid_body()).await.status, StatusCode::CREATED);
    let clash = a
        .post(&body(
            42,
            "2099-01-01T10:30:00.000Z",
            "2099-01-01T12:00:00.000Z",
        ))
        .await;
    assert_eq!(clash.status, StatusCode::BAD_REQUEST);
    assert_eq!(clash.json()["error"], "channel_overlap");
    let next_up = a
        .post(&body(42, FUTURE_STOP, "2099-01-01T12:00:00.000Z"))
        .await;
    assert_eq!(next_up.status, StatusCode::CREATED);
    let other_channel = a.post(&body(99, FUTURE_START, FUTURE_STOP)).await;
    assert_eq!(other_channel.status, StatusCode::CREATED);
}

#[tokio::test]
async fn post_may_overlap_a_cancelled_or_completed_recording() {
    let a = app().await;
    let first = a.post(&valid_body()).await.json();
    let id = first["recording"]["id"].as_str().unwrap();
    a.admin(Method::DELETE, &format!("/api/dvr/recordings/{id}"), "")
        .await;
    let done = schedule(&a.pool, &input(42.0, FUTURE_START, FUTURE_STOP), Utc::now())
        .await
        .unwrap();
    mark_status(&a.pool, &done.id, "completed", None, None, Utc::now())
        .await
        .unwrap();
    assert_eq!(a.post(&valid_body()).await.status, StatusCode::CREATED);
}

#[tokio::test]
async fn get_lists_and_fetches_one_or_404s() {
    let a = app().await;
    let created = a.post(&valid_body()).await.json();
    let list = a.get("/api/dvr/recordings").await;
    assert_eq!(list.json()["recordings"].as_array().unwrap().len(), 1);
    let id = created["recording"]["id"].as_str().unwrap();
    let one = a.get(&format!("/api/dvr/recordings/{id}")).await;
    assert_eq!(one.status, StatusCode::OK);
    assert_eq!(one.json()["recording"]["id"], id);
    let missing = a.get("/api/dvr/recordings/nope").await;
    assert_eq!(missing.status, StatusCode::NOT_FOUND);
    assert_eq!(missing.json()["error"], "not_found");
}

#[tokio::test]
async fn delete_cancels_scheduled_and_404s_unknown() {
    let a = app().await;
    let created = a.post(&valid_body()).await.json();
    let id = created["recording"]["id"].as_str().unwrap();
    let del = a
        .admin(Method::DELETE, &format!("/api/dvr/recordings/{id}"), "")
        .await;
    assert_eq!(del.json()["status"], "cancelled");
    let gone = a
        .admin(Method::DELETE, "/api/dvr/recordings/nope", "")
        .await;
    assert_eq!(gone.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn delete_of_an_in_flight_recording_stops_ffmpeg_and_removes_the_partial() {
    let a = app().await;
    let rec = a.state.dvr.clone().unwrap();
    let row = schedule(
        &a.pool,
        &input(42.0, "2000-01-01T00:00:00.000Z", "2099-01-01T00:00:00.000Z"),
        Utc::now(),
    )
    .await
    .unwrap();
    tick(&a.pool, &rec, Utc::now()).await.unwrap();
    assert_eq!(status(&a.pool, &row.id).await.status, "recording");
    let file = rec.file_path_for(&row.id);
    // The recording's folder is made before ffmpeg runs.
    wait_for(|| file.exists() && !a.stub.argv().is_empty()).await;

    let del = a
        .admin(
            Method::DELETE,
            &format!("/api/dvr/recordings/{}", row.id),
            "",
        )
        .await;
    assert_eq!(del.json()["status"], "cancelled");
    wait_for(|| !rec.running().contains(&row.id)).await;
    assert!(!file.exists());
    assert!(!a.state.streams.tracker.has(&record_session_id(&row.id)));
}

#[tokio::test]
async fn delete_of_a_completed_recording_removes_the_file() {
    let a = app().await;
    let (id, file) = a.completed(1000).await;
    let del = a
        .admin(Method::DELETE, &format!("/api/dvr/recordings/{id}"), "")
        .await;
    assert_eq!(del.json()["status"], "deleted");
    assert!(!file.exists());
}

#[tokio::test]
async fn delete_and_post_429_past_the_mutate_bucket() {
    let a = app().await;
    let cap = a.state.config.arr_mutate_rate_capacity as usize;
    let mut statuses = Vec::new();
    for _ in 0..=cap {
        statuses.push(
            a.admin(Method::DELETE, "/api/dvr/recordings/nope", "")
                .await
                .status,
        );
    }
    assert!(
        statuses[..cap]
            .iter()
            .all(|s| *s != StatusCode::TOO_MANY_REQUESTS)
    );
    assert_eq!(statuses[cap], StatusCode::TOO_MANY_REQUESTS);

    let a = app().await;
    let mut last = None;
    for i in 0..=cap {
        // Distinct channels so the overlap gate never answers first.
        let res = a
            .post(&body(1000 + i as i64, FUTURE_START, FUTURE_STOP))
            .await;
        if i < cap {
            assert_ne!(res.status, StatusCode::TOO_MANY_REQUESTS);
        }
        last = Some(res);
    }
    let last = last.unwrap();
    assert_eq!(last.status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(last.json()["error"], "rate_limited");
    assert!(last.headers.contains_key(header::RETRY_AFTER));
    // The limiter refused before the handler: nothing extra was scheduled.
    let listed = a.get("/api/dvr/recordings").await.json();
    assert_eq!(listed["recordings"].as_array().unwrap().len(), cap);
}

#[tokio::test]
async fn play_404s_until_completed_and_when_the_file_is_missing() {
    let a = app().await;
    let r = schedule(&a.pool, &input(42.0, FUTURE_START, FUTURE_STOP), Utc::now())
        .await
        .unwrap();
    let res = a.play(&r.id, None).await;
    assert_eq!(res.status, StatusCode::NOT_FOUND);
    assert_eq!(res.json()["error"], "not_ready");
    let gone = a.dir.path().join("gone.ts");
    mark_status(
        &a.pool,
        &r.id,
        "completed",
        Some(gone.to_str().unwrap()),
        None,
        Utc::now(),
    )
    .await
    .unwrap();
    let res = a.play(&r.id, None).await;
    assert_eq!(res.status, StatusCode::NOT_FOUND);
    assert_eq!(res.json()["error"], "file_missing");
}

#[tokio::test]
async fn play_serves_full_ranged_and_unsatisfiable() {
    let a = app().await;
    let (id, _) = a.completed(1000).await;
    let full = a.play(&id, None).await;
    assert_eq!(full.status, StatusCode::OK);
    assert_eq!(full.header("content-length"), "1000");
    assert_eq!(full.header("accept-ranges"), "bytes");
    assert_eq!(full.header("content-type"), "video/mp2t");
    assert_eq!(full.body.len(), 1000);

    let ranged = a.play(&id, Some("bytes=0-99")).await;
    assert_eq!(ranged.status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(ranged.header("content-range"), "bytes 0-99/1000");
    assert_eq!(ranged.header("content-length"), "100");
    assert_eq!(ranged.body.len(), 100);

    let bad = a.play(&id, Some("bytes=5000-6000")).await;
    assert_eq!(bad.status, StatusCode::RANGE_NOT_SATISFIABLE);
}

#[tokio::test]
async fn play_honours_suffix_open_ended_and_past_eof_ranges() {
    let a = app().await;
    let file = a.dir.path().join("ranges.ts");
    // Distinct bytes, so the served slice can be checked, not just its length.
    std::fs::write(
        &file,
        (0..1000u32).map(|i| (i % 251) as u8).collect::<Vec<_>>(),
    )
    .unwrap();
    let r = schedule(&a.pool, &input(42.0, FUTURE_START, FUTURE_STOP), Utc::now())
        .await
        .unwrap();
    mark_status(
        &a.pool,
        &r.id,
        "completed",
        Some(file.to_str().unwrap()),
        None,
        Utc::now(),
    )
    .await
    .unwrap();
    let expect = |res: &Res, status: StatusCode, range: &str| {
        assert_eq!(res.status, status);
        assert_eq!(res.header("content-range"), range);
    };
    let suffix = a.play(&r.id, Some("bytes=-100")).await;
    expect(&suffix, StatusCode::PARTIAL_CONTENT, "bytes 900-999/1000");
    assert_eq!(suffix.header("content-length"), "100");
    let want: Vec<u8> = (900..1000u32).map(|i| (i % 251) as u8).collect();
    assert_eq!(suffix.body.as_ref(), want.as_slice());

    let big = a.play(&r.id, Some("bytes=-5000")).await;
    expect(&big, StatusCode::PARTIAL_CONTENT, "bytes 0-999/1000");
    let zero = a.play(&r.id, Some("bytes=-0")).await;
    expect(&zero, StatusCode::RANGE_NOT_SATISFIABLE, "bytes */1000");
    let past_eof = a.play(&r.id, Some("bytes=900-999999")).await;
    expect(&past_eof, StatusCode::PARTIAL_CONTENT, "bytes 900-999/1000");
    assert_eq!(past_eof.header("content-length"), "100");
    let open = a.play(&r.id, Some("bytes=900-")).await;
    expect(&open, StatusCode::PARTIAL_CONTENT, "bytes 900-999/1000");
    let at_eof = a.play(&r.id, Some("bytes=1000-")).await;
    expect(&at_eof, StatusCode::RANGE_NOT_SATISFIABLE, "bytes */1000");
    for bogus in ["bytes=-", "bytes=abc-def", "chunks=0-9"] {
        let res = a.play(&r.id, Some(bogus)).await;
        assert_eq!(res.status, StatusCode::OK, "{bogus}");
        assert_eq!(res.header("content-length"), "1000");
    }
}

// ---- grant + token play -------------------------------------------------------------

fn mint(kind: StreamKind, rid: &str) -> String {
    crate::playlist::sign(&"s".repeat(40), kind, rid, "plex:42", 60, None)
}

#[tokio::test]
async fn grant_mints_a_recording_token_bound_to_the_id_and_caller() {
    let a = app().await;
    let (id, _) = a.completed(1000).await;
    let res = a
        .call(
            Method::POST,
            &format!("/api/dvr/recordings/{id}/grant"),
            Some(("plex:42", "user")),
            &[],
            "",
        )
        .await;
    assert_eq!(res.status, StatusCode::OK);
    let b = res.json();
    assert_eq!(b["delivery"], "progressive");
    assert_eq!(b["mime"], "video/mp2t");
    let url = b["url"].as_str().unwrap();
    let prefix = format!("/api/dvr/recordings/{id}/play?t=");
    assert!(url.starts_with(&prefix), "{url}");
    let c = crate::playlist::verify(&"s".repeat(40), &url[prefix.len()..]).unwrap();
    assert_eq!(c.k, StreamKind::Recording);
    assert_eq!(c.rid, id);
    assert_eq!(c.sub, "plex:42");
    // The on-demand TTL, not the 300 s live one.
    assert_eq!(
        c.exp - c.iat,
        a.state.config.iptv_ondemand_token_ttl_secs as i64
    );
    assert!(c.exp - c.iat > 300);
}

impl App {
    /// A completed antenna recording over `path`.
    async fn antenna(&self, path: &std::path::Path) -> String {
        let channel = (crate::tuner::TUNER_ID_BASE + 5001) as f64;
        let new = input(channel, FUTURE_START, FUTURE_STOP);
        let r = schedule(&self.pool, &new, Utc::now()).await.unwrap();
        let path = path.to_str();
        mark_status(&self.pool, &r.id, "completed", path, None, Utc::now())
            .await
            .unwrap();
        r.id
    }
}

#[tokio::test]
async fn an_antenna_recording_is_played_through_a_playlist_a_browser_can_play() {
    let a = app().await;
    let file = a.dir.path().join("a.ts");
    let media: Vec<u8> = (10..45).flat_map(ts_packet).collect();
    std::fs::write(&file, media).unwrap();
    let id = a.antenna(&file).await;
    let uri = format!("/api/dvr/recordings/{id}/grant");
    let who = Some(("plex:42", "user"));
    let g = a.call(Method::POST, &uri, who, &[], "").await;
    assert_eq!(g.status, StatusCode::OK);
    assert_eq!(g.json()["delivery"], "hls");
    let url = g.json()["url"].as_str().unwrap().to_string();
    // The grant's URL alone is enough.
    let list = a.call(Method::GET, &url, None, &[], "").await;
    assert_eq!(list.status, StatusCode::OK);
    assert_eq!(list.header("content-type"), "application/vnd.apple.mpegurl");
    let text = String::from_utf8(list.body.to_vec()).unwrap();
    assert_eq!(text.matches("#EXTINF:").count(), 6, "{text}");
    let query = url.split_once('?').unwrap().1;
    assert!(text.contains(&format!("\n0.ts?{query}\n")), "{text}");

    // Each viewer has an encoder of its own, up to two.
    let as_viewer = |v: &str| format!("/api/dvr/recordings/{id}/hls/index.m3u8?v={v}");
    assert_eq!(a.get(&as_viewer("second")).await.status, StatusCode::OK);
    let third = a.get(&as_viewer("third")).await;
    assert_eq!(third.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(third.json()["error"], "recording_players_busy");
    let again = a.call(Method::POST, &uri, who, &[], "").await;
    assert_eq!(again.json()["error"], "recording_players_busy");

    let bare = format!("/api/dvr/recordings/{id}/hls/index.m3u8");
    let other = format!("{bare}?t={}", mint(StreamKind::Recording, "other"));
    let refused = a.call(Method::GET, &other, None, &[], "").await;
    assert_eq!(refused.status, StatusCode::UNAUTHORIZED);
    let nobody = a.call(Method::GET, &bare, None, &[], "").await;
    assert_eq!(nobody.status, StatusCode::UNAUTHORIZED);
    for bad in ["99.ts", "..%2Fa.ts", "a.ts", "made.m3u8"] {
        let uri = format!("/api/dvr/recordings/{id}/hls/{bad}?v=second");
        assert_eq!(a.get(&uri).await.status, StatusCode::NOT_FOUND, "{bad}");
    }
    // A provider's recording plays as it is.
    let (provider, _) = a.completed(1000).await;
    let uri = format!("/api/dvr/recordings/{provider}/hls/index.m3u8");
    assert_eq!(a.get(&uri).await.status, StatusCode::NOT_FOUND);
}

/// An interlaced MPEG-2 broadcast with AC-3 sound, which no browser plays, whose
/// clock wraps, with a hole in its first part. Named for the workflow that runs
/// it on production's ffmpeg.
#[cfg(feature = "requires-ffmpeg")]
#[tokio::test]
async fn real_ffmpeg_makes_an_antenna_recording_playable_and_seekable() {
    let make = |file: std::path::PathBuf, secs: u32, clock: f64| async move {
        let args = format!(
            "-hide_banner -loglevel error -f lavfi -i testsrc2=size=704x480:rate=30000/1001 \
             -f lavfi -i sine=frequency=440 -t {secs} -c:v mpeg2video -flags +ildct+ilme \
             -top 1 -g 15 -b:v 3M -c:a ac3 -muxdelay 0 -muxpreload 0 \
             -output_ts_offset {clock} -f mpegts"
        );
        let mut c = tokio::process::Command::new("ffmpeg");
        c.args(args.split_whitespace()).arg(&file);
        assert!(c.status().await.unwrap().success());
        std::fs::read(&file).unwrap()
    };
    let a = app_cfg("enforce", "1", &[("IPTV_FFMPEG_BIN", "ffmpeg")]).await;
    let dir = a.dir.path().join("rec");
    std::fs::create_dir(&dir).unwrap();
    let tmp = a.dir.path().join("half.ts");
    // 0-13 s, then nothing until 26, then to 39; the clock wraps at about 30.
    let clock = 8_589_934_592.0 / 90_000.0 - 30.0;
    let before = make(tmp.clone(), 13, clock).await;
    std::fs::remove_file(&tmp).unwrap();
    let after = make(tmp.clone(), 13, clock + 26.0).await;
    std::fs::write(dir.join("part-0001.ts"), [before, after].concat()).unwrap();
    make(dir.join("part-0002.ts"), 8, 5.0).await;
    let id = a.antenna(&dir).await;

    let hls = |file: String| format!("/api/dvr/recordings/{id}/hls/{file}?v=me");
    let list = a.get(&hls("index.m3u8".into())).await;
    let text = String::from_utf8(list.body.to_vec()).unwrap();
    assert_eq!(text.matches("#EXTINF:").count(), 9, "{text}");
    // In order, then a seek back, and the second part.
    let mut starts = Vec::new();
    for n in [0, 1, 4, 5, 2, 6, 7] {
        let seg = a.get(&hls(format!("{n}.ts"))).await;
        assert_eq!(seg.status, StatusCode::OK, "segment {n}: {:?}", seg.body);
        let file = a.dir.path().join(format!("got-{n}.ts"));
        std::fs::write(&file, &seg.body).unwrap();
        let out = tokio::process::Command::new("ffprobe")
            .args(["-v", "error", "-show_entries"])
            .args([
                "stream=codec_name,start_time,height,field_order",
                "-of",
                "json",
            ])
            .arg(&file)
            .output()
            .await
            .unwrap();
        let v: Value = serde_json::from_slice(&out.stdout).unwrap();
        let codecs: Vec<_> = (0..2)
            .map(|i| v["streams"][i]["codec_name"].as_str().unwrap())
            .collect();
        assert_eq!(codecs, ["h264", "aac"], "segment {n}: {v}");
        assert_eq!(v["streams"][0]["field_order"], "progressive");
        let at = v["streams"][0]["start_time"].as_str().unwrap();
        starts.push((n, at.parse::<f64>().unwrap()));
    }
    println!("MEASURED segment starts {starts:?}");
    let zero = starts[0].1;
    for (n, at) in starts {
        // The second part begins again at its own zero.
        let want = if n < 7 { n as f64 * 6.0 } else { 0.0 };
        assert!((at - zero - want).abs() < 0.3, "segment {n} starts at {at}");
    }
}

#[tokio::test]
async fn grant_404s_missing_or_not_completed() {
    let a = app().await;
    let grant = |id: String| {
        let a = &a;
        async move {
            a.call(
                Method::POST,
                &format!("/api/dvr/recordings/{id}/grant"),
                Some(("plex:42", "user")),
                &[],
                "",
            )
            .await
        }
    };
    let missing = grant("nope".into()).await;
    assert_eq!(missing.status, StatusCode::NOT_FOUND);
    let r = schedule(&a.pool, &input(42.0, FUTURE_START, FUTURE_STOP), Utc::now())
        .await
        .unwrap();
    let not_ready = grant(r.id).await;
    assert_eq!(not_ready.status, StatusCode::NOT_FOUND);
    assert_eq!(not_ready.json()["error"], "not_ready");
}

#[tokio::test]
async fn play_takes_a_recording_token_without_a_principal_and_401s_without_either() {
    // Off posture: nothing forwards a principal, as for a cookieless client.
    let a = app_with("off", "1").await;
    let (id, _) = a.completed(1000).await;
    let uri = format!("/api/dvr/recordings/{id}/play");
    let none = a.call(Method::GET, &uri, None, &[], "").await;
    assert_eq!(none.status, StatusCode::UNAUTHORIZED);

    let tok = mint(StreamKind::Recording, &id);
    let full = a
        .call(Method::GET, &format!("{uri}?t={tok}"), None, &[], "")
        .await;
    assert_eq!(full.status, StatusCode::OK);
    assert_eq!(full.header("content-length"), "1000");
    assert_eq!(full.header("accept-ranges"), "bytes");
    let ranged = a
        .call(
            Method::GET,
            &format!("{uri}?t={tok}"),
            None,
            &[("range", "bytes=0-99")],
            "",
        )
        .await;
    assert_eq!(ranged.status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(ranged.header("content-range"), "bytes 0-99/1000");
    assert_eq!(ranged.header("content-length"), "100");
}

#[tokio::test]
async fn play_rejects_a_token_for_another_recording_or_kind_and_a_malformed_one() {
    let a = app_with("off", "1").await;
    let (id, _) = a.completed(1000).await;
    let play = |t: String| {
        let a = &a;
        let uri = format!("/api/dvr/recordings/{id}/play?t={t}");
        async move { a.call(Method::GET, &uri, None, &[], "").await }
    };
    let other = play(mint(StreamKind::Recording, "some-other-id")).await;
    assert_eq!(other.status, StatusCode::UNAUTHORIZED);
    assert_eq!(other.json()["error"], "token_mismatch");
    let vod = play(mint(StreamKind::Vod, &id)).await;
    assert_eq!(vod.status, StatusCode::UNAUTHORIZED);
    assert_eq!(vod.json()["error"], "token_mismatch");
    let junk = play("not-a-real-token".into()).await;
    assert_eq!(junk.status, StatusCode::UNAUTHORIZED);
    assert_eq!(junk.json()["error"], "invalid_token");
}

// ---- parse_range properties (fix ad58b86) -------------------------------------------

mod range_props {
    use crate::dvr::parse_range;
    use proptest::prelude::*;

    /// A digit run as the parser reads it: past u64 it saturates.
    fn num(s: &str) -> u64 {
        s.parse::<u64>().unwrap_or(u64::MAX)
    }

    fn file_size() -> impl Strategy<Value = u64> {
        prop_oneof![Just(0u64), 1u64..4096, 4096u64..(1u64 << 40)]
    }

    proptest! {
        /// Fix ad58b86: a suffix range `bytes=-N` served the FIRST N bytes, a
        /// last-byte-pos past EOF was a 416, and `bytes=-` was a 206. Every
        /// served range now lies inside the file, a suffix range is the file's
        /// last bytes, a first-byte-pos inside the file is where the body starts,
        /// and an end past EOF clamps to the last byte.
        #[test]
        fn a_served_byte_range_lies_inside_the_file_and_honours_the_header(
            size in file_size(),
            a in "[0-9]{0,22}",
            b in "[0-9]{0,22}",
            pad in "[ ]{0,2}",
        ) {
            let header = format!("{pad}bytes={a}-{b}{pad}");
            let got = parse_range(Some(&header), size);
            if a.is_empty() && b.is_empty() {
                prop_assert_eq!(got, None, "{} is ignored, not a 206", header);
                return Ok(());
            }
            let got = got.expect("a digits-only range is never ignored");
            if let Ok((start, end)) = got {
                prop_assert!(start <= end && end < size, "{} on {}: {}-{}", header, size, start, end);
            }
            let want = if size == 0 {
                Err(())
            } else if a.is_empty() {
                // Suffix: the last N bytes, all of a file shorter than N; N = 0 asks for nothing.
                match num(&b) {
                    0 => Err(()),
                    n => Ok((size - n.min(size), size - 1)),
                }
            } else {
                let (start, end) = (num(&a), if b.is_empty() { size - 1 } else { num(&b).min(size - 1) });
                if start >= size || start > end { Err(()) } else { Ok((start, end)) }
            };
            prop_assert_eq!(got, want, "{} on {}", header, size);
        }

        /// Whatever the header, nothing outside the file is ever served.
        #[test]
        fn no_header_serves_a_byte_outside_the_file(
            size in file_size(),
            header in prop_oneof![".{0,30}", "bytes=[0-9 -]{0,12}", "bytes=.{0,12}"],
        ) {
            if let Some(Ok((start, end))) = parse_range(Some(&header), size) {
                prop_assert!(start <= end && end < size, "{:?} on {}: {}-{}", header, size, start, end);
            }
        }
    }
}

#[cfg(feature = "requires-ffmpeg")]
mod antenna;
mod crash;
#[cfg(feature = "requires-ffmpeg")]
mod real;
mod series;

// ---- crash safety ------------------------------------------------------------------

/// Opens its output the way ffmpeg does (`-y` truncates; without it an
/// existing file is refused), then appends one nanosecond timestamp line
/// every 100 ms until SIGTERM (exit 255, like ffmpeg).
const TICKER: &str = "ow=0\nfor a in \"$@\"; do [ \"$a\" = -y ] && ow=1; done\n\
    if [ -e \"$out\" ] && [ $ow = 0 ]; then echo \"File '$out' already exists. Exiting.\" >&2; exit 1; fi\n\
    : > \"$out\"\ntrap 'exit 255' TERM\ntouch \"$c/ready\"\n\
    while :; do date +%s%N >> \"$out\"; sleep 0.1; done\n";

/// Every `.ts` byte under the recordings dir for `id`, in path order.
fn captured(rec_dir: &str, id: &str) -> Vec<u8> {
    fn walk(dir: &std::path::Path, out: &mut Vec<PathBuf>) {
        let Ok(rd) = std::fs::read_dir(dir) else {
            return;
        };
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                walk(&p, out);
            } else {
                out.push(p);
            }
        }
    }
    let mut files = Vec::new();
    walk(std::path::Path::new(rec_dir), &mut files);
    files.retain(|p| p.to_string_lossy().contains(id) && p.extension().is_some_and(|e| e == "ts"));
    files.sort();
    files
        .iter()
        .flat_map(|p| std::fs::read(p).unwrap_or_default())
        .collect()
}

/// The ticker's records (ns timestamps) in `bytes`.
fn records(bytes: &[u8]) -> Vec<u128> {
    String::from_utf8_lossy(bytes)
        .lines()
        .filter_map(|l| l.trim().parse().ok())
        .collect()
}

/// The data-loss regression: a recording interrupted mid-window (service
/// shutdown) and resumed on the next boot must keep what it had captured.
/// Before the part-file recorder the resume reopened `<id>.ts` with `-y` and
/// every second recorded before the interruption was gone.
#[tokio::test]
async fn a_resumed_recording_keeps_what_it_captured_before_the_interruption() {
    let hands = Hands::at(NOW);
    let r = rig_clock(
        TICKER,
        hands.clock(),
        &[
            ("MEDIA_INTERNAL_PRINCIPAL_MODE", "enforce"),
            ("INTERNAL_PRINCIPAL_SECRET", PRINCIPAL_SECRET),
        ],
    )
    .await;
    let dir = r.stub.rec_dir();
    let row = r.started().await;
    // ~2 s of programme on disk, then the service is stopped (deploy/crash).
    wait_for(|| records(&captured(&dir, &row.id)).len() >= 20).await;
    r.rec.stop_all(Duration::from_secs(5)).await;
    let before = records(&captured(&dir, &row.id));
    assert_eq!(status(&r.pool, &row.id).await.status, "recording");
    // Next boot: the scheduler resumes it and it records ~1 s more.
    std::fs::remove_file(r.stub.dir.path().join("ctl/ready")).unwrap();
    tick(&r.pool, &r.rec, t(NOW)).await.unwrap();
    r.ready().await;
    let resumed_at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    wait_for(|| {
        records(&captured(&dir, &row.id))
            .iter()
            .filter(|ts| **ts > resumed_at)
            .count()
            >= 10
    })
    .await;
    // The window closes; the recording completes and is played back.
    hands.set(AFTER_WINDOW);
    tick(&r.pool, &r.rec, t(AFTER_WINDOW)).await.unwrap();
    assert_eq!(status(&r.pool, &row.id).await.status, "completed");
    let app = router(r.state.clone());
    let res = app
        .oneshot(
            axum::http::Request::builder()
                .uri(format!("/api/dvr/recordings/{}/play", row.id))
                .header(header::AUTHORIZATION, bearer("plex:42", "user"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let played = records(
        &axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap(),
    );
    let kept = before.iter().filter(|ts| played.contains(ts)).count();
    let lost = before.len() - kept;
    let lost_secs = (before.last().unwrap() - before.first().unwrap()) as f64 / 1e9 * lost as f64
        / before.len() as f64;
    println!(
        "MEASURED pre-interruption records={} lost={} lost_secs={lost_secs:.2}",
        before.len(),
        lost
    );
    assert_eq!(
        lost, 0,
        "{lost_secs:.2} s recorded before the interruption were lost"
    );
    assert!(
        played.iter().any(|ts| *ts > resumed_at),
        "the resumed part plays too"
    );
}
