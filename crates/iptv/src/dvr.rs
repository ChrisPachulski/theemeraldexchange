//! DVR (dvrRecordings.ts, dvrRecorder.ts, routes/dvr.ts): recordings of a
//! live channel for a programme window, the scheduler that starts, stops and
//! misses them, and the /api/dvr routes. Mounted and scheduled only with
//! DVR_ENABLED.
//!
//! - `capture`: the ffmpeg recorder. One supervisor per recording keeps a
//!   capture running for the whole window, each attempt in its own part file.
//! - `journal`: the part files and the fsync'd journal beside them; coverage
//!   (what was captured, what was not, and why).
//! - `plan`: which recordings get a tuner when there are not enough (pure).
//! - `rules`: series rules and the expander that turns the guide into
//!   recordings.
//! - `playback`: the parts served as one ranged resource.
//! - `watch`: an antenna recording encoded for whoever is watching it.
//!
//! A recording holds a provider connection like a live viewer, so it takes a
//! tracker slot (kind live) under the upstream cap and defers while the cap is
//! full.
//!
//! Hono keeps requireAuth, the live section, the rating cap and membership;
//! this service checks the admin principal on every mutation and the
//! recording token's kind and id on play.

pub mod capture;
pub mod journal;
pub mod plan;
pub mod playback;
pub mod rules;
pub mod tsfix;
pub(crate) mod watch;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path as FsPath, PathBuf};
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use chrono::{DateTime, Utc};
use emerald_contracts::stream_token::StreamKind;
use serde::Serialize;
use serde_json::{Value, json};
use sqlx::SqlitePool;
use tokio::task::JoinHandle;

use crate::api::{
    ApiResult, AppState, Claims, Params, bad, db, error, js_date, js_number, json_ok, param,
    require_admin, sub_of,
};
use crate::egress::FFMPEG_PROXIED_PROTOCOLS;
use crate::streams::{UPSTREAM_USER_AGENT, check_token};
use crate::xtream::{Creds, iso};

pub use capture::FfmpegRecorder;
use plan::Outcome;
use playback::parse_range;

/// How often the scheduler runs when nothing is recording or about to
/// (inside the tracker's 30 s idle sweep, so the heartbeat keeps a slot).
pub const TICK_EVERY: Duration = Duration::from_secs(20);
/// How often it runs while anything is recording: every second a capture is
/// down is air time lost, so an open window is looked at this often.
pub const ACTIVE_TICK: Duration = Duration::from_secs(1);

/// How long before a tuner recording's start its channel is asked for, so
/// that the tuner has tuned and locked and a key picture is in hand when the
/// recording starts. The early hold is one any viewer or other recording can
/// take (see [`Recorder::prepare`]); it is no part of the recording's window.
pub const TUNE_LEAD_MS: i64 = 15_000;
/// The rule expander also runs this often, guide change or not.
const EXPAND_EVERY: Duration = Duration::from_secs(15 * 60);

/// Start this early and end this late on a tuner channel unless the
/// recording or rule says otherwise. A provider channel gets no padding it
/// was not asked for (see `schedule`).
pub const DEFAULT_PAD_START_SECS: i64 = 60;
pub const DEFAULT_PAD_STOP_SECS: i64 = 180;
/// Extra end time for a sports or live programme, and its ceiling.
pub const DEFAULT_EXTEND_SECS: i64 = 3600;
pub const MAX_EXTEND_SECS: i64 = 3 * 3600;
pub const MAX_PAD_SECS: i64 = 3600;
/// Gaps in the programme window up to this long (the connect at the start, a
/// handover between parts) do not make a recording `partial`.
pub const PARTIAL_TOLERANCE_SECS: f64 = 2.0;
/// The error of a recording that ended with nothing on disk.
const NO_MEDIA: &str = "ffmpeg recorded no media (file missing or empty)";

/// Whether `path` (a directory of parts, or a single file) holds any bytes.
fn has_media(path: &str) -> bool {
    let path = FsPath::new(path);
    std::fs::metadata(path).is_ok_and(|m| {
        if m.is_dir() {
            journal::list_parts(path).iter().any(|p| p.bytes > 0)
        } else {
            m.len() > 0
        }
    })
}

/// ffmpeg's own `-t` is this far past the window: the supervisor stops a
/// capture when its window closes (and the window can grow while it runs), so
/// this only bounds an ffmpeg nobody is supervising.
const ORPHAN_BOUND_SECS: u64 = MAX_EXTEND_SECS as u64 + 60;
/// A read from the provider that gets no byte for this long fails (ffmpeg
/// `-rw_timeout`, microseconds). As for a viewer: feeds that pause for
/// several seconds and then go on are normal, and redialling one costs more
/// than the pause.
const RW_TIMEOUT_US: &str = "15000000";
/// How long ffmpeg analyses a tuner's stream before its first write
/// (microseconds).
const ANALYZE_US: &str = "2000000";

#[derive(Clone, Debug, Default, Serialize, sqlx::FromRow)]
pub struct Recording {
    pub id: String,
    pub channel_stream_id: i64,
    pub channel_name: String,
    pub title: String,
    /// The hard programme time. Padding and extension are extra.
    pub start_utc: String,
    pub stop_utc: String,
    /// scheduled | recording | completed | failed | missed | cancelled
    pub status: String,
    /// The recording's directory of parts (a single `.ts` for a recording
    /// made before parts).
    pub file_path: Option<String>,
    pub error: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    pub pad_start_secs: i64,
    pub pad_stop_secs: i64,
    /// Live-event extension, on top of the end padding.
    pub extend_secs: i64,
    pub priority: i64,
    /// Keep-last-N retention never deletes it.
    pub protected: bool,
    pub rule_id: Option<String>,
    pub program_key: Option<String>,
    #[serde(skip)]
    pub epg_channel_id: Option<String>,
    #[serde(skip)]
    pub series_key: Option<String>,
    #[serde(skip)]
    pub program_id: Option<String>,
    pub sub_title: Option<String>,
    pub season: Option<i64>,
    pub episode: Option<i64>,
    pub original_air_date: Option<String>,
    pub is_live: bool,
    /// Wall-clock seconds on disk, padding included.
    pub captured_secs: Option<f64>,
    /// Seconds of the programme window that are not on disk.
    pub gap_secs: Option<f64>,
    pub bytes: Option<i64>,
    /// Completed, but with more than a moment of the programme missing.
    pub partial: bool,
    #[serde(skip)]
    pub coverage_json: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub struct NewRecording {
    /// JS `Number(body.channel_stream_id)`; validated as a positive integer.
    pub channel_stream_id: f64,
    pub channel_name: String,
    pub title: String,
    pub start_utc: String,
    pub stop_utc: String,
    /// None takes the default.
    pub pad_start_secs: Option<i64>,
    pub pad_stop_secs: Option<i64>,
    /// None extends a live or sports programme by the default and nothing else.
    pub extend_secs: Option<i64>,
    pub priority: i64,
    pub rule_id: Option<String>,
    /// The guide row it records, when one is known.
    pub programme: Option<rules::GuideRow>,
}

/// `Date.parse` in ms, NaN when unparseable, so comparisons behave as in JS.
fn ms(s: &str) -> f64 {
    js_date(s).map_or(f64::NAN, |d| d.timestamp_millis() as f64)
}

fn now_ms(now: DateTime<Utc>) -> f64 {
    now.timestamp_millis() as f64
}

pub(crate) fn ms_i(s: &str) -> Option<i64> {
    js_date(s).map(|d| d.timestamp_millis())
}

pub(crate) fn from_ms(ms: i64) -> DateTime<Utc> {
    DateTime::from_timestamp_millis(ms).unwrap_or_default()
}

impl Recording {
    /// The hard programme window in ms; None when a time does not parse.
    pub fn hard(&self) -> Option<(i64, i64)> {
        Some((ms_i(&self.start_utc)?, ms_i(&self.stop_utc)?))
    }

    /// Soft time in ms: (start padding, end padding plus extension).
    pub fn soft(&self) -> (i64, i64) {
        (
            self.pad_start_secs.max(0) * 1000,
            (self.pad_stop_secs.max(0) + self.extend_secs.max(0)) * 1000,
        )
    }
}

/// The set of interchangeable tuners a channel is recorded through: the
/// provider account for an Xtream channel, the device for a tuner channel.
pub fn source_group(channel_stream_id: i64) -> String {
    if crate::tuner::is_tuner_id(channel_stream_id) {
        // Every id of one device shares this quotient (see `tuner`).
        format!("tuner:{}", channel_stream_id / crate::tuner::DEVICE_SPAN)
    } else {
        PROVIDER_GROUP.to_string()
    }
}

/// The source group of every Xtream channel: one provider account.
pub const PROVIDER_GROUP: &str = "provider";

/// The source group of the tuner device in registry slot `slot`.
pub fn device_group(slot: i64) -> String {
    source_group(crate::tuner::device_range(slot).0)
}

/// A stable error code, or None when the recording can be scheduled.
/// `existing` is the (start, stop) of the other recordings on the same channel
/// that still hold a tuner (scheduled or recording). Windows are half-open, so
/// back-to-back recordings are not an overlap.
pub fn validate(
    input: &NewRecording,
    now: DateTime<Utc>,
    existing: &[(String, String)],
) -> Option<&'static str> {
    let id = input.channel_stream_id;
    if !(id.is_finite() && id.fract() == 0.0 && id > 0.0) {
        return Some("invalid_channel");
    }
    if input.channel_name.trim().is_empty() {
        return Some("missing_channel_name");
    }
    if input.title.trim().is_empty() {
        return Some("missing_title");
    }
    let (start, stop) = (ms(&input.start_utc), ms(&input.stop_utc));
    if start.is_nan() || stop.is_nan() {
        return Some("invalid_time");
    }
    if stop <= start {
        return Some("stop_before_start");
    }
    if stop <= now_ms(now) {
        return Some("already_ended");
    }
    if [input.pad_start_secs, input.pad_stop_secs]
        .iter()
        .flatten()
        .any(|p| !(0..=MAX_PAD_SECS).contains(p))
        || input
            .extend_secs
            .is_some_and(|e| !(0..=MAX_EXTEND_SECS).contains(&e))
    {
        return Some("invalid_padding");
    }
    // A second recording of one channel would need its own provider
    // connection and write a second copy of the same stream.
    if existing.iter().any(|(s, e)| ms(s) < stop && start < ms(e)) {
        return Some("channel_overlap");
    }
    None
}

// ---- planning ---------------------------------------------------------------------

/// The planner's view of pending and in-progress recordings. `alternates`
/// gives a recording's other showings (the rule expander knows them).
pub fn plan_items(
    rows: &[Recording],
    alternates: &HashMap<String, Vec<plan::Airing>>,
) -> Vec<plan::Item> {
    rows.iter()
        .filter_map(|r| {
            let (start, stop) = r.hard()?;
            let (pad_start, pad_stop) = r.soft();
            let mut airings = vec![plan::Airing {
                channel: r.channel_stream_id,
                group: source_group(r.channel_stream_id),
                start,
                stop,
            }];
            airings.extend(alternates.get(&r.id).into_iter().flatten().cloned());
            Some(plan::Item {
                id: r.id.clone(),
                priority: r.priority,
                active: r.status == "recording",
                pad_start,
                pad_stop,
                airings,
            })
        })
        .collect()
}

/// Where else each not-yet-started recording could be made at the same time:
/// the same channel on another tuner device, as `(airing, stream id, name)`.
pub(crate) type Elsewhere = HashMap<String, Vec<(plan::Airing, i64, String)>>;

pub(crate) async fn elsewhere<R: Recorder>(recorder: &R, rows: &[Recording]) -> Elsewhere {
    let mut out = Elsewhere::new();
    for r in rows.iter().filter(|r| r.status == "scheduled") {
        let Some((start, stop)) = r.hard() else {
            continue;
        };
        let others: Vec<(plan::Airing, i64, String)> = recorder
            .elsewhere(r.channel_stream_id)
            .await
            .into_iter()
            .map(|(id, name)| {
                let airing = plan::Airing {
                    channel: id,
                    group: source_group(id),
                    start,
                    stop,
                };
                (airing, id, name)
            })
            .collect();
        if !others.is_empty() {
            out.insert(r.id.clone(), others);
        }
    }
    out
}

fn airings_of(other: &Elsewhere) -> HashMap<String, Vec<plan::Airing>> {
    other
        .iter()
        .map(|(id, v)| (id.clone(), v.iter().map(|(a, _, _)| a.clone()).collect()))
        .collect()
}

/// Point a scheduled recording at the same channel on another device.
/// A recording that lost because its tuner device is gone (its source group
/// has no tuner at all) says so, instead of the generic "no tuner".
pub(crate) fn name_removed(
    rows: &[Recording],
    decided: &mut BTreeMap<String, Outcome>,
    capacity: impl Fn(&str) -> usize,
) {
    for r in rows {
        if crate::tuner::is_tuner_id(r.channel_stream_id)
            && capacity(&source_group(r.channel_stream_id)) == 0
            && let Some(Outcome::Lose { lost_to, reason }) = decided.get_mut(&r.id)
        {
            *lost_to = None;
            *reason = plan::TUNER_REMOVED;
        }
    }
}

/// What the row of a recording that could not be made for that reason says.
pub const TUNER_REMOVED_ERROR: &str = capture::TUNER_REMOVED;

pub(crate) async fn rechannel(
    pool: &SqlitePool,
    rec: &mut Recording,
    stream_id: i64,
    name: &str,
    now: DateTime<Utc>,
) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE dvr_recordings SET channel_stream_id = ?, channel_name = ?, updated_at = ?
          WHERE id = ? AND status = 'scheduled'",
    )
    .bind(stream_id)
    .bind(name)
    .bind(iso(now))
    .bind(&rec.id)
    .execute(pool)
    .await?;
    rec.channel_stream_id = stream_id;
    rec.channel_name = name.to_string();
    Ok(())
}

#[derive(Debug, Default)]
pub struct Plan {
    /// Open windows that want ffmpeg: due `scheduled` rows, and `recording`
    /// rows (tick skips the ones the recorder is running, so an orphan left
    /// by a restart resumes). Best-ranked first.
    pub to_start: Vec<Recording>,
    /// `recording` rows whose window closed.
    pub to_stop: Vec<Recording>,
    /// `scheduled` rows whose programme passed unstarted.
    pub to_miss: Vec<Recording>,
    /// `scheduled` tuner rows that start within [`TUNE_LEAD_MS`].
    pub to_prepare: Vec<Recording>,
    /// `recording` rows that lost their tuner to a higher priority: capture
    /// stops, the row stays resumable.
    pub to_suspend: Vec<Recording>,
    /// When each started or running window ends (ms): the hard stop plus the
    /// soft time it was granted.
    pub until: HashMap<String, i64>,
    /// When the next pending window opens (ms).
    pub next_due: Option<i64>,
}

/// What to do now, given what the planner decided for each row.
pub fn transitions(
    now: DateTime<Utc>,
    rows: Vec<Recording>,
    decided: &BTreeMap<String, Outcome>,
) -> Plan {
    let now = now.timestamp_millis();
    let mut plan = Plan::default();
    for r in rows {
        let Some((_, hard_stop)) = r.hard() else {
            continue;
        };
        let placed = decided.get(&r.id).and_then(Outcome::placed);
        match (r.status.as_str(), placed) {
            ("scheduled", _) if hard_stop <= now => plan.to_miss.push(r),
            ("scheduled", Some(p)) if p.start <= now => {
                plan.until.insert(r.id.clone(), p.stop);
                plan.to_start.push(r);
            }
            ("scheduled", Some(p)) => {
                // A tuner channel is asked for ahead of time; the tick that
                // starts the recording is still the one at its start.
                let lead = if crate::tuner::is_tuner_id(r.channel_stream_id) {
                    TUNE_LEAD_MS
                } else {
                    0
                };
                let due = if p.start - lead <= now {
                    p.start
                } else {
                    p.start - lead
                };
                plan.next_due = Some(plan.next_due.map_or(due, |d: i64| d.min(due)));
                if lead > 0 && due == p.start {
                    plan.to_prepare.push(r);
                }
            }
            ("recording", Some(p)) if p.stop <= now => plan.to_stop.push(r),
            ("recording", Some(p)) => {
                plan.until.insert(r.id.clone(), p.stop);
                plan.to_start.push(r);
            }
            ("recording", None) if hard_stop <= now => plan.to_stop.push(r),
            ("recording", None) => plan.to_suspend.push(r),
            _ => {}
        }
    }
    plan.to_start.sort_by(|a, b| {
        (std::cmp::Reverse(a.priority), &a.start_utc, &a.id).cmp(&(
            std::cmp::Reverse(b.priority),
            &b.start_utc,
            &b.id,
        ))
    });
    plan
}

/// [`transitions`] with a tuner for everything: each row's own padded window.
pub fn plan_transitions(now: DateTime<Utc>, rows: Vec<Recording>) -> Plan {
    let decided = plan::assign(&plan_items(&rows, &HashMap::new()), &|_: &str| usize::MAX);
    transitions(now, rows, &decided)
}

// ---- db ---------------------------------------------------------------------------

/// Every column of a recording, named, never a star: a pool connection that
/// loaded the schema before a migration added columns would prepare the star
/// with the old column count, and sqlx then indexes past its column list
/// when SQLite re-prepares at the first step (a worker-thread panic, seen on
/// the first query after migrating). A named column that the stale schema
/// lacks makes SQLite reload the schema at prepare instead.
const COLUMNS: &str = "id, channel_stream_id, channel_name, title, start_utc, stop_utc, status, \
     file_path, error, created_at, updated_at, pad_start_secs, pad_stop_secs, extend_secs, \
     priority, protected, rule_id, program_key, epg_channel_id, series_key, program_id, \
     sub_title, season, episode, original_air_date, is_live, captured_secs, gap_secs, bytes, \
     partial, coverage_json";

/// Recordings matching `tail` (a WHERE/ORDER BY clause with `?` binds).
pub(crate) fn select(tail: &str) -> sqlx::AssertSqlSafe<String> {
    sqlx::AssertSqlSafe(format!("SELECT {COLUMNS} FROM dvr_recordings {tail}"))
}

pub async fn schedule(
    pool: &SqlitePool,
    input: &NewRecording,
    now: DateTime<Utc>,
) -> sqlx::Result<Recording> {
    let id = ulid::Ulid::generate().to_string();
    let now = iso(now);
    let p = input.programme.as_ref();
    let ep = p.map(rules::Episode::of);
    // Padding and the live-event extension that nobody asked for are for
    // tuner channels only. On a provider channel every extra minute holds
    // one of the account's few connections, which can keep a viewer out, so
    // there they apply only when the client or the rule sends them.
    let antenna = crate::tuner::is_tuner_id(input.channel_stream_id as i64);
    let (pad_start, pad_stop) = if antenna {
        (DEFAULT_PAD_START_SECS, DEFAULT_PAD_STOP_SECS)
    } else {
        (0, 0)
    };
    // Sports and live events run over: give them room unless told otherwise.
    let extend = input.extend_secs.unwrap_or_else(|| {
        if antenna && p.is_some_and(rules::GuideRow::runs_over) {
            DEFAULT_EXTEND_SECS
        } else {
            0
        }
    });
    sqlx::query(
        "INSERT INTO dvr_recordings
           (id, channel_stream_id, channel_name, title, start_utc, stop_utc, status, created_at,
            updated_at, pad_start_secs, pad_stop_secs, extend_secs, priority, rule_id, program_key,
            epg_channel_id, series_key, program_id, sub_title, season, episode, original_air_date,
            is_live)
         VALUES (?, ?, ?, ?, ?, ?, 'scheduled', ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(input.channel_stream_id as i64)
    .bind(&input.channel_name)
    .bind(&input.title)
    .bind(&input.start_utc)
    .bind(&input.stop_utc)
    .bind(&now)
    .bind(&now)
    .bind(input.pad_start_secs.unwrap_or(pad_start))
    .bind(input.pad_stop_secs.unwrap_or(pad_stop))
    .bind(extend.clamp(0, MAX_EXTEND_SECS))
    .bind(input.priority)
    .bind(&input.rule_id)
    .bind(ep.as_ref().map(rules::Episode::key))
    .bind(p.map(|p| &p.channel_id))
    .bind(p.and_then(|p| p.series_id.as_ref()))
    .bind(p.and_then(|p| p.program_id.as_ref()))
    .bind(p.and_then(|p| p.sub_title.as_ref()))
    .bind(p.and_then(|p| p.season))
    .bind(p.and_then(|p| p.episode))
    .bind(p.and_then(|p| p.original_air_date.as_ref()))
    .bind(p.is_some_and(|p| p.is_live))
    .execute(pool)
    .await?;
    sqlx::query_as(select("WHERE id = ?"))
        .bind(&id)
        .fetch_one(pool)
        .await
}

/// Newest scheduled first.
pub async fn list(pool: &SqlitePool) -> sqlx::Result<Vec<Recording>> {
    sqlx::query_as(select("ORDER BY start_utc DESC"))
        .fetch_all(pool)
        .await
}

/// Rows that hold or will hold a tuner.
pub async fn pending(pool: &SqlitePool) -> sqlx::Result<Vec<Recording>> {
    sqlx::query_as(select(
        "WHERE status IN ('scheduled','recording') ORDER BY start_utc DESC",
    ))
    .fetch_all(pool)
    .await
}

pub async fn get_recording(pool: &SqlitePool, id: &str) -> sqlx::Result<Option<Recording>> {
    sqlx::query_as(select("WHERE id = ?"))
        .bind(id)
        .fetch_optional(pool)
        .await
}

/// Cancel a scheduled/recording row, delete a terminal one; None when the id
/// is unknown. The caller stops ffmpeg and removes the files.
pub async fn cancel(
    pool: &SqlitePool,
    id: &str,
    now: DateTime<Utc>,
) -> sqlx::Result<Option<&'static str>> {
    let Some(row) = get_recording(pool, id).await? else {
        return Ok(None);
    };
    if matches!(row.status.as_str(), "scheduled" | "recording") {
        sqlx::query("UPDATE dvr_recordings SET status='cancelled', updated_at=? WHERE id=?")
            .bind(iso(now))
            .bind(id)
            .execute(pool)
            .await?;
        return Ok(Some("cancelled"));
    }
    sqlx::query("DELETE FROM dvr_recordings WHERE id=?")
        .bind(id)
        .execute(pool)
        .await?;
    Ok(Some("deleted"))
}

/// Set the status; a given file_path replaces the stored one, error is
/// always overwritten (None clears it).
pub async fn mark_status(
    pool: &SqlitePool,
    id: &str,
    status: &str,
    file_path: Option<&str>,
    error: Option<&str>,
    now: DateTime<Utc>,
) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE dvr_recordings
            SET status = ?, file_path = COALESCE(?, file_path), error = ?, updated_at = ?
          WHERE id = ?",
    )
    .bind(status)
    .bind(file_path)
    .bind(error)
    .bind(iso(now))
    .bind(id)
    .execute(pool)
    .await?;
    Ok(())
}

/// Remove what a recording has on disk: its directory of parts under
/// `dvr_dir` (never any other directory, whatever the row says), or the
/// single file of a recording made before parts. Best-effort: a stranded
/// file is a leak, not a failure.
pub(crate) async fn remove_files(dvr_dir: &FsPath, rec: &Recording) {
    let plain_id = !rec.id.is_empty() && rec.id.bytes().all(|b| b.is_ascii_alphanumeric());
    let dir = dvr_dir.join(&rec.id);
    if plain_id && tokio::fs::metadata(&dir).await.is_ok_and(|m| m.is_dir()) {
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }
    if let Some(path) = &rec.file_path
        && tokio::fs::metadata(path).await.is_ok_and(|m| m.is_file())
    {
        let _ = tokio::fs::remove_file(path).await;
    }
}

// ---- recorder ---------------------------------------------------------------------

/// What `tick` drives; the ffmpeg one is [`FfmpegRecorder`], tests use a fake.
pub trait Recorder: Send + Sync {
    /// Begin (or resume) capturing until `until`: where it is being written,
    /// `Ok(None)` when deferred (no free provider connection; the next tick
    /// retries while the window is open), or the error that fails the row.
    fn start(
        &self,
        rec: &Recording,
        until: DateTime<Utc>,
    ) -> impl Future<Output = Result<Option<String>, String>> + Send;
    /// Interrupt the capture (a cancel, a lost tuner, shutdown). Resolves once
    /// it has really stopped. The row stays resumable unless it was
    /// cancelled. An unknown id resolves at once.
    fn stop(&self, id: &str) -> impl Future<Output = ()> + Send;
    /// The window has closed: stop capturing and write the outcome. Also
    /// settles a recording nothing is capturing (the service was down when
    /// its window closed) from what is on disk.
    fn finish(&self, id: &str) -> impl Future<Output = ()> + Send {
        self.stop(id)
    }
    /// Hand the running capture of `from` to `to`, the next recording of the
    /// same channel, without reconnecting: `from` is finished, `to` carries
    /// on in the same stream, and nothing is lost between them. Returns where
    /// `to` is being written, or None when it cannot be done (the caller
    /// finishes one and starts the other instead).
    fn hand_over(
        &self,
        _from: &str,
        _to: &Recording,
        _until: DateTime<Utc>,
    ) -> impl Future<Output = Option<String>> + Send {
        async { None }
    }
    /// The window of a running capture now ends at `until`.
    fn extend(&self, _id: &str, _until: DateTime<Utc>) {}
    fn running(&self) -> HashSet<String>;
    /// Keep in-flight recordings' upstream slots alive between ticks.
    fn heartbeat(&self) {}
    /// Tuners the source group can record on at once (`plan::Capacity`).
    fn capacity(&self, _group: &str) -> usize {
        usize::MAX
    }
    /// Re-read what `capacity` answers from (the tuner registry). Called
    /// before each planning pass.
    fn refresh(&self) -> impl Future<Output = ()> + Send {
        async {}
    }
    /// `soon` are the tuner recordings about to start, all of them: have
    /// their channels tuned if a tuner is free for it, and let go of any
    /// channel held for a recording that is not in the list. Never at the
    /// cost of a viewer or of another recording.
    fn prepare(&self, _soon: &[Recording]) -> impl Future<Output = ()> + Send {
        async {}
    }
    /// The same channel on other source groups (the same guide number on
    /// another tuner device): `(stream id, channel name)`. The planner may
    /// record there instead.
    fn elsewhere(&self, _stream_id: i64) -> impl Future<Output = Vec<(i64, String)>> + Send {
        async { Vec::new() }
    }
    /// Resolves when the schedule changed under the scheduler (something was
    /// scheduled, edited or cancelled), so it ticks now instead of after its
    /// sleep: a recording that starts in five seconds must not wait twenty.
    fn woken(&self) -> impl Future<Output = ()> + Send {
        std::future::pending()
    }
    /// Where recordings live, for retention deletes.
    fn dvr_dir(&self) -> Option<PathBuf> {
        None
    }
}

/// What a tick left behind, for the scheduler's next sleep.
#[derive(Debug, Default)]
pub struct TickInfo {
    /// Windows open now (capturing, or waiting for a tuner).
    pub active: usize,
    /// When the next pending window opens.
    pub next_due: Option<DateTime<Utc>>,
}

/// One scheduler pass. Closed windows are finished first (a tuner freed here
/// is one a start below can take), and finishing awaits the recorder, so
/// `completed` is never written while ffmpeg still holds the file; the
/// recorder writes the real outcome and the write here only backstops a row
/// still `recording`. A resumed recording captures the rest of its window
/// into a new part beside the ones it has.
pub async fn tick<R: Recorder>(
    pool: &SqlitePool,
    recorder: &R,
    now: DateTime<Utc>,
) -> sqlx::Result<TickInfo> {
    recorder.refresh().await;
    let mut rows = pending(pool).await?;
    let other = elsewhere(recorder, &rows).await;
    let mut decided = plan::assign(&plan_items(&rows, &airings_of(&other)), &|g: &str| {
        recorder.capacity(g)
    });
    name_removed(&rows, &mut decided, |g| recorder.capacity(g));
    // A recording with no tuner on its own device and one on another that
    // carries the channel is made there.
    for r in rows.iter_mut() {
        if let Some(p) = decided.get(&r.id).and_then(Outcome::placed)
            && p.airing > 0
            && let Some((_, id, name)) = other.get(&r.id).and_then(|o| o.get(p.airing - 1))
        {
            rechannel(pool, r, *id, name, now).await?;
        }
    }
    let pending_ids: HashSet<String> = rows.iter().map(|r| r.id.clone()).collect();
    let plan = transitions(now, rows, &decided);
    recorder.prepare(&plan.to_prepare).await;
    let running = recorder.running();
    // A capture whose row is no longer one to record (cancelled or deleted
    // by a request that did not reach the recorder, or while it was being
    // started): nobody else would ever stop it.
    for id in running.iter().filter(|id| !pending_ids.contains(*id)) {
        tracing::warn!(
            recording_id = id,
            "stopping a capture with no pending recording"
        );
        recorder.stop(id).await;
    }

    // Back to back on one channel with no second tuner: the capture that is
    // running carries straight on into the next recording.
    let mut handed: HashSet<String> = HashSet::new();
    for a in plan.to_stop.iter().filter(|a| running.contains(&a.id)) {
        let next = plan.to_start.iter().find(|b| {
            b.status == "scheduled"
                && b.channel_stream_id == a.channel_stream_id
                && !running.contains(&b.id)
                && !handed.contains(&b.id)
        });
        let Some(b) = next else {
            continue;
        };
        let until = from_ms(plan.until[&b.id]);
        if let Some(path) = recorder.hand_over(&a.id, b, until).await {
            let marked = sqlx::query(
                "UPDATE dvr_recordings SET status='recording', file_path=?, error=NULL, updated_at=?
                  WHERE id=? AND status IN ('scheduled','recording')",
            )
            .bind(path)
            .bind(iso(now))
            .bind(&b.id)
            .execute(pool)
            .await?
            .rows_affected();
            if marked == 0 {
                // Cancelled or deleted while the capture was being handed on.
                recorder.stop(&b.id).await;
            }
            handed.insert(a.id.clone());
            handed.insert(b.id.clone());
        }
    }
    for r in &plan.to_stop {
        if handed.contains(&r.id) {
            continue;
        }
        recorder.finish(&r.id).await;
        let Some(row) = get_recording(pool, &r.id).await? else {
            continue;
        };
        if row.status == "recording" {
            if row.file_path.as_deref().is_some_and(has_media) {
                mark_status(pool, &r.id, "completed", None, None, now).await?;
            } else {
                mark_status(pool, &r.id, "failed", None, Some(NO_MEDIA), now).await?;
            }
        }
    }
    for r in &plan.to_suspend {
        if running.contains(&r.id) {
            tracing::warn!(
                recording_id = r.id,
                "recording lost its tuner to a higher priority"
            );
            recorder.stop(&r.id).await;
        }
    }
    for r in &plan.to_miss {
        let why = match decided.get(&r.id) {
            Some(Outcome::Lose { reason, .. }) if *reason == plan::TUNER_REMOVED => {
                Some(TUNER_REMOVED_ERROR.to_string())
            }
            Some(Outcome::Lose { lost_to, reason }) => Some(format!(
                "conflict: {reason}{}",
                lost_to
                    .as_ref()
                    .map(|id| format!(", lost to {id}"))
                    .unwrap_or_default()
            )),
            _ => None,
        };
        mark_status(pool, &r.id, "missed", None, why.as_deref(), now).await?;
    }
    for r in &plan.to_start {
        let until = from_ms(plan.until[&r.id]);
        if handed.contains(&r.id) {
            continue;
        }
        if running.contains(&r.id) {
            recorder.extend(&r.id, until);
            continue;
        }
        // A cancel since the rows were read (finishing others above can take
        // seconds) must not open a connection.
        let status = get_recording(pool, &r.id).await?.map(|r| r.status);
        if !matches!(status.as_deref(), Some("scheduled" | "recording")) {
            continue;
        }
        match recorder.start(r, until).await {
            // Deferred: recording yields to live viewers rather than opening
            // an over-cap connection that corrupts them.
            Ok(None) => {}
            // Only while still active: a child that already exited (or a
            // cancel) has written the real outcome.
            Ok(Some(path)) => {
                let marked = sqlx::query(
                    "UPDATE dvr_recordings SET status='recording', file_path=?, error=NULL, updated_at=?
                      WHERE id=? AND status IN ('scheduled','recording')",
                )
                .bind(path)
                .bind(iso(now))
                .bind(&r.id)
                .execute(pool)
                .await?
                .rows_affected();
                // `r` was read before the awaits above. Cancelled or deleted
                // since then: the row no longer says "record this", and with
                // nothing pending under its id no later tick would stop the
                // capture that was just started.
                if marked == 0 {
                    tracing::warn!(
                        recording_id = r.id,
                        "recording was cancelled while it was being started; stopping it"
                    );
                    recorder.stop(&r.id).await;
                }
            }
            // A recording that already has parts on disk is not failed by a
            // start that did not work this time (ffmpeg could not be spawned,
            // a lookup failed): it is tried again on the next tick, and when
            // its window closes it is settled from what it captured.
            Err(e) if r.status == "recording" => {
                tracing::warn!(
                    recording_id = r.id,
                    error = e,
                    "recording could not be resumed; retrying"
                );
            }
            Err(e) => mark_status(pool, &r.id, "failed", None, Some(&e), now).await?,
        }
    }
    recorder.heartbeat();
    Ok(TickInfo {
        active: plan.to_start.len() + plan.to_suspend.len(),
        next_due: plan.next_due.map(from_ms),
    })
}

/// How long the scheduler sleeps after a tick: `every`, sooner while a window
/// is open, and never past the next window's start.
fn next_delay(every: Duration, info: &TickInfo, now: DateTime<Utc>) -> Duration {
    let mut delay = every;
    if info.active > 0 {
        delay = delay.min(ACTIVE_TICK);
    }
    if let Some(due) = info.next_due {
        delay = delay.min((due - now).to_std().unwrap_or(Duration::ZERO));
    }
    delay.max(Duration::from_millis(10))
}

/// The scheduler: a tick now (so a recording in flight when the service died
/// resumes at once), then one per second while a window is open, exactly at
/// the next window's start, and every `every` otherwise. The rule expander
/// runs after the first tick, whenever the guide changes, and every 15
/// minutes. Ticks never overlap.
pub fn spawn_scheduler<R: Recorder + 'static>(
    pool: SqlitePool,
    recorder: R,
    every: Duration,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut expanded: Option<(u64, tokio::time::Instant)> = None;
        loop {
            let info = match tick(&pool, &recorder, Utc::now()).await {
                Ok(info) => info,
                Err(e) => {
                    tracing::error!(error = %e, "dvr scheduler tick failed");
                    TickInfo::default()
                }
            };
            let guide = crate::epg::generation();
            if expanded.is_none_or(|(g, at)| g != guide || at.elapsed() >= EXPAND_EVERY) {
                expanded = Some((guide, tokio::time::Instant::now()));
                match rules::expand(&pool, &recorder, Utc::now()).await {
                    // New or moved recordings may be due already.
                    Ok(r) if r.changed() => continue,
                    Ok(_) => {}
                    Err(e) => tracing::error!(error = %e, "dvr rule expansion failed"),
                }
            }
            tokio::select! {
                _ = tokio::time::sleep(next_delay(every, &info, Utc::now())) => {}
                _ = recorder.woken() => {}
            }
        }
    })
}

/// ffmpeg argv copying a provider's live .ts stream to a new part file. Every
/// network hop, redirects included, goes through the egress proxy.
///
/// - `resume_at`: the timestamp the part before ends on. The new part goes on
///   from there, so the parts played end to end have one clock whatever the
///   provider's does across a reconnect.
/// - `-flush_packets 1`: every packet reaches the file as it is muxed, so a
///   killed ffmpeg loses nothing it had read.
/// - `-n`: never overwrite. The supervisor always names a new part; this is
///   the second guard.
/// - `-t`: the window plus a margin, see `ORPHAN_BOUND_SECS`.
pub fn build_record_args(
    upstream: &str,
    file: &str,
    duration_secs: f64,
    resume_at: Option<f64>,
    proxy: &[String],
) -> Vec<String> {
    let s = String::from;
    let mut a: Vec<String> = [
        "-hide_banner",
        "-nostdin",
        "-nostats",
        "-protocol_whitelist",
    ]
    .map(s)
    .into();
    a.push(FFMPEG_PROXIED_PROTOCOLS.into());
    a.extend_from_slice(proxy);
    a.extend(
        [
            "-rw_timeout",
            RW_TIMEOUT_US,
            "-user_agent",
            UPSTREAM_USER_AGENT,
        ]
        .map(s),
    );
    a.extend(["-i", upstream, "-t"].map(s));
    a.push(record_secs(duration_secs).to_string());
    a.extend(["-c", "copy"].map(s));
    if let Some(pts) = resume_at {
        a.extend(
            [
                "-mpegts_flags",
                "+initial_discontinuity",
                "-output_ts_offset",
            ]
            .map(s),
        );
        a.push(format!("{:.3}", (pts - MUX_LEAD_SECS).max(0.0)));
    }
    a.extend(["-flush_packets", "1", "-f", "mpegts", "-n", file].map(s));
    a
}

/// ffmpeg's mpegts muxer stamps its first packet 1.4 s after the output
/// offset; starting that much earlier leaves a tenth of a second at the join.
const MUX_LEAD_SECS: f64 = 1.3;

fn record_secs(duration_secs: f64) -> u64 {
    duration_secs.max(1.0).floor() as u64 + ORPHAN_BOUND_SECS
}

/// The same capture fed through stdin by the tuner hub: ffmpeg opens no
/// socket, and the hub notices a dead connection.
pub fn build_hub_record_args(file: &str, duration_secs: f64) -> Vec<String> {
    let mut a: Vec<String> = [
        "-hide_banner",
        "-nostats",
        "-protocol_whitelist",
        "file,pipe",
        "-analyzeduration",
        ANALYZE_US,
        "-f",
        "mpegts",
    ]
    .map(String::from)
    .into();
    a.extend(copy_args("pipe:0", file, duration_secs));
    // A part that continues the one before it starts between key pictures;
    // those first frames are the recording's, not junk to drop.
    let at = a.iter().position(|x| x == "-muxdelay").expect("copy args");
    a.insert(at, "-copyinkf".into());
    a
}

/// Input to file, every track copied with the broadcast's own timestamps: the
/// hub already keeps one forward-running clock for the whole recording, which
/// jumps exactly where air time is missing. `-t` is an input option here, so it
/// counts stream time whatever the timestamps are.
fn copy_args(input: &str, file: &str, duration_secs: f64) -> Vec<String> {
    let s = String::from;
    let mut a: Vec<String> = ["-copyts", "-t"].map(s).into();
    a.push(record_secs(duration_secs).to_string());
    a.extend(["-i", input].map(s));
    a.extend(
        [
            // Every video and audio track (captions ride in the video).
            "-map",
            "0:v?",
            "-map",
            "0:a?",
            "-c",
            "copy",
            "-muxdelay",
            "0",
            "-muxpreload",
            "0",
            "-flush_packets",
            "1",
            "-f",
            "mpegts",
            "-n",
            file,
        ]
        .map(s),
    );
    a
}

/// The Xtream live .ts URL (the raw live proxy's shape).
pub fn live_url(c: &Creds, stream_id: i64) -> String {
    crate::upstream::xtream_live_url(c, &stream_id.to_string())
}

// ---- routes -----------------------------------------------------------------------

/// JS `String(v ?? '')` for the forms clients send.
pub(crate) fn js_string(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => other.to_string(),
    }
}

/// An optional integer body field: absent or null is None, anything that is
/// not a whole number is an error.
pub(crate) fn opt_int(body: &Value, key: &str) -> Result<Option<i64>, ()> {
    match body.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => {
            let n = js_number(v);
            if n.is_finite() && n.fract() == 0.0 && n.abs() < 1e15 {
                Ok(Some(n as i64))
            } else {
                Err(())
            }
        }
    }
}

/// The recorder; the routes exist only when there is one.
pub(crate) fn recorder(s: &AppState) -> Result<&FfmpegRecorder, crate::api::ApiError> {
    s.dvr
        .as_ref()
        .ok_or_else(|| error(StatusCode::NOT_FOUND, "not_found"))
}

fn utc(ms: i64) -> String {
    iso(from_ms(ms))
}

/// A recording as the API shows it: the row, what it captured (`parts`,
/// `gaps`), the window it will really record once padding is settled, and the
/// conflict when it has no tuner. Additive to the row's own fields.
pub(crate) fn dto(
    rec: &Recording,
    outcome: Option<&Outcome>,
    titles: &HashMap<String, String>,
) -> Value {
    let mut v = serde_json::to_value(rec).expect("recording serializes");
    let o = v.as_object_mut().expect("recording is an object");
    let cov: journal::Coverage = rec
        .coverage_json
        .as_deref()
        .and_then(|j| serde_json::from_str(j).ok())
        .unwrap_or_default();
    o.insert(
        "parts".into(),
        cov.parts
            .iter()
            .map(|p| {
                json!({ "part": p.part, "start_utc": utc(p.start), "stop_utc": utc(p.stop),
                        "bytes": p.bytes })
            })
            .collect(),
    );
    o.insert(
        "gaps".into(),
        cov.gaps
            .iter()
            .map(|g| {
                json!({ "start_utc": utc(g.start), "stop_utc": utc(g.stop),
                        "secs": (g.stop - g.start) as f64 / 1000.0, "reason": g.reason })
            })
            .collect(),
    );
    let named = |id: &Option<String>| id.as_ref().and_then(|i| titles.get(i)).cloned();
    match outcome {
        Some(Outcome::Lose { lost_to, reason }) => {
            o.insert(
                "conflict".into(),
                json!({ "lost_to": lost_to, "lost_to_title": named(lost_to), "reason": reason }),
            );
        }
        Some(Outcome::Record(p)) => {
            o.insert("conflict".into(), Value::Null);
            o.insert("record_start_utc".into(), utc(p.start).into());
            o.insert("record_stop_utc".into(), utc(p.stop).into());
            o.insert(
                "padding_trimmed_secs".into(),
                ((p.trimmed_start + p.trimmed_stop) / 1000).into(),
            );
            o.insert("padding_trimmed_by".into(), json!(p.trimmed_by));
        }
        None => {
            o.insert("conflict".into(), Value::Null);
        }
    }
    v
}

/// The planner's decision for everything pending, and the titles to name a
/// winner by.
pub(crate) async fn decisions(
    s: &AppState,
) -> sqlx::Result<(BTreeMap<String, Outcome>, HashMap<String, String>)> {
    let rows = pending(&s.pool).await?;
    let other = match &s.dvr {
        Some(d) => {
            d.refresh().await;
            elsewhere(d, &rows).await
        }
        None => Elsewhere::new(),
    };
    let cap = |g: &str| s.dvr.as_ref().map_or(usize::MAX, |d| d.capacity(g));
    let mut decided = plan::assign(&plan_items(&rows, &airings_of(&other)), &cap);
    name_removed(&rows, &mut decided, cap);
    let titles = rows.into_iter().map(|r| (r.id, r.title)).collect();
    Ok((decided, titles))
}

async fn dto_of(s: &AppState, rec: &Recording) -> sqlx::Result<Value> {
    let (decided, titles) = decisions(s).await?;
    Ok(dto(rec, decided.get(&rec.id), &titles))
}

/// After any change to what is scheduled: re-run the rule expander, so
/// conflicts move to repeats (and back) straight away, and wake the scheduler.
pub(crate) async fn reschedule(s: &AppState) {
    if let Some(d) = &s.dvr {
        if let Err(e) = rules::expand(&s.pool, d, Utc::now()).await {
            tracing::error!(error = %e, "dvr rule expansion failed");
        }
        d.wake();
    }
}

/// Schedule a recording (admin; claims a provider connection and disk).
pub(crate) async fn schedule_route(
    State(s): State<AppState>,
    claims: Claims,
    body: Bytes,
) -> ApiResult {
    require_admin(&s, &claims)?;
    if let Err(r) = s.dvr_limit.check(&crate::api::limit_key(&claims)) {
        return Ok(r);
    }
    let body: Value = serde_json::from_slice(&body).map_err(|_| bad("invalid_json"))?;
    let int = |key: &str| opt_int(&body, key).map_err(|()| bad("invalid_padding"));
    let mut input = NewRecording {
        channel_stream_id: body.get("channel_stream_id").map_or(f64::NAN, js_number),
        channel_name: js_string(body.get("channel_name")),
        title: js_string(body.get("title")),
        start_utc: js_string(body.get("start_utc")),
        stop_utc: js_string(body.get("stop_utc")),
        pad_start_secs: int("pad_start_secs")?,
        pad_stop_secs: int("pad_stop_secs")?,
        extend_secs: int("extend_secs")?,
        priority: opt_int(&body, "priority")
            .map_err(|()| bad("invalid_priority"))?
            .unwrap_or(0),
        rule_id: None,
        programme: None,
    };
    if !(-rules::MAX_PRIORITY..=rules::MAX_PRIORITY).contains(&input.priority) {
        return Err(bad("invalid_priority"));
    }
    // Terminal rows are free to record over.
    let existing: Vec<(String, String)> = if input.channel_stream_id.fract() == 0.0 {
        sqlx::query_as(
            "SELECT start_utc, stop_utc FROM dvr_recordings
              WHERE channel_stream_id = ? AND status IN ('scheduled','recording')",
        )
        .bind(input.channel_stream_id as i64)
        .fetch_all(&s.pool)
        .await
        .map_err(db)?
    } else {
        Vec::new()
    };
    let now = Utc::now();
    if let Some(code) = validate(&input, now, &existing) {
        return Err(bad(code));
    }
    // The guide row it was picked from, when there is one: a live or sports
    // programme gets its extension and the recording follows the guide.
    input.programme =
        rules::programme_at(&s.pool, input.channel_stream_id as i64, &input.start_utc)
            .await
            .map_err(db)?;
    let recording = schedule(&s.pool, &input, now).await.map_err(db)?;
    reschedule(&s).await;
    let recording = get_recording(&s.pool, &recording.id)
        .await
        .map_err(db)?
        .unwrap_or(recording);
    let recording = dto_of(&s, &recording).await.map_err(db)?;
    Ok((
        StatusCode::CREATED,
        axum::Json(json!({ "recording": recording })),
    )
        .into_response())
}

pub(crate) async fn list_route(State(s): State<AppState>) -> ApiResult {
    let rows = list(&s.pool).await.map_err(db)?;
    let (decided, titles) = decisions(&s).await.map_err(db)?;
    let recordings: Vec<Value> = rows
        .iter()
        .map(|r| dto(r, decided.get(&r.id), &titles))
        .collect();
    Ok(json_ok(&json!({ "recordings": recordings })))
}

pub(crate) async fn get_route(State(s): State<AppState>, Path(id): Path<String>) -> ApiResult {
    let recording = get_recording(&s.pool, &id)
        .await
        .map_err(db)?
        .ok_or_else(|| error(StatusCode::NOT_FOUND, "not_found"))?;
    let recording = dto_of(&s, &recording).await.map_err(db)?;
    Ok(json_ok(&json!({ "recording": recording })))
}

/// Recordings that will not record as scheduled: the ones with no tuner (and
/// who has it), and the ones whose padding was trimmed. Computed over the
/// whole future schedule, so a clash days ahead shows now.
pub(crate) async fn conflicts_route(State(s): State<AppState>, claims: Claims) -> ApiResult {
    // It scans the guide for the conflicts' other airings (once, however
    // many there are), so it is limited per caller like a rule preview, on
    // a count of its own.
    let key = format!("conflicts:{}", crate::api::limit_key(&claims));
    if let Err(r) = recorder(&s)?.preview_limit().check(&key) {
        return Ok(r);
    }
    let rows = pending(&s.pool).await.map_err(db)?;
    let (decided, titles) = decisions(&s).await.map_err(db)?;
    let losers: Vec<&Recording> = rows
        .iter()
        .filter(|r| matches!(decided.get(&r.id), Some(Outcome::Lose { .. })))
        .collect();
    let mut airings = if losers.is_empty() {
        HashMap::new()
    } else {
        rules::other_airings(&s.pool, &losers, Utc::now())
            .await
            .map_err(db)?
    };
    let by_id: HashMap<&str, &Recording> = rows.iter().map(|r| (r.id.as_str(), r)).collect();
    let mut conflicts = Vec::new();
    let mut trimmed = Vec::new();
    // Soonest first.
    let mut ordered: Vec<&Recording> = rows.iter().collect();
    ordered.sort_by(|a, b| (&a.start_utc, &a.id).cmp(&(&b.start_utc, &b.id)));
    for r in ordered {
        let winner = |id: &Option<String>| {
            id.as_ref()
                .and_then(|i| by_id.get(i.as_str()))
                .map(|w| dto(w, decided.get(&w.id), &titles))
        };
        match decided.get(&r.id) {
            Some(o @ Outcome::Lose { lost_to, reason }) => {
                // How many tuners its source has in all (null: no limit),
                // and where else the episode is showing.
                let group = source_group(r.channel_stream_id);
                let tuners = s.dvr.as_ref().map_or(usize::MAX, |d| d.capacity(&group));
                let airings = airings.remove(&r.id).unwrap_or_default();
                conflicts.push(json!({
                    "recording": dto(r, Some(o), &titles),
                    "lost_to": winner(lost_to),
                    "reason": reason,
                    "source_group": group,
                    "tuner_count": (tuners != usize::MAX).then_some(tuners),
                    "airings": airings,
                }));
            }
            Some(o @ Outcome::Record(p)) if p.trimmed_start + p.trimmed_stop > 0 => {
                trimmed.push(json!({
                    "recording": dto(r, Some(o), &titles),
                    "trimmed_by": winner(&p.trimmed_by),
                    "trimmed_start_secs": p.trimmed_start / 1000,
                    "trimmed_stop_secs": p.trimmed_stop / 1000,
                }));
            }
            _ => {}
        }
    }
    Ok(json_ok(
        &json!({ "conflicts": conflicts, "trimmed": trimmed }),
    ))
}

/// Edit a recording's padding, extension, priority or protection (admin).
/// Padding and priority only while it has not finished.
pub(crate) async fn patch_route(
    State(s): State<AppState>,
    claims: Claims,
    Path(id): Path<String>,
    body: Bytes,
) -> ApiResult {
    require_admin(&s, &claims)?;
    if let Err(r) = s.dvr_limit.check(&crate::api::limit_key(&claims)) {
        return Ok(r);
    }
    let body: Value = serde_json::from_slice(&body).map_err(|_| bad("invalid_json"))?;
    let rec = get_recording(&s.pool, &id)
        .await
        .map_err(db)?
        .ok_or_else(|| error(StatusCode::NOT_FOUND, "not_found"))?;
    let int = |key: &str, max: i64| match opt_int(&body, key) {
        Ok(None) => Ok(None),
        Ok(Some(n)) if (0..=max).contains(&n) => Ok(Some(n)),
        _ => Err(bad("invalid_padding")),
    };
    let pad_start = int("pad_start_secs", MAX_PAD_SECS)?;
    let pad_stop = int("pad_stop_secs", MAX_PAD_SECS)?;
    let extend = int("extend_secs", MAX_EXTEND_SECS)?;
    let priority = match opt_int(&body, "priority") {
        Ok(None) => None,
        Ok(Some(p)) if (-rules::MAX_PRIORITY..=rules::MAX_PRIORITY).contains(&p) => Some(p),
        _ => return Err(bad("invalid_priority")),
    };
    let protected = match body.get("protected") {
        None | Some(Value::Null) => None,
        Some(Value::Bool(b)) => Some(*b),
        Some(_) => return Err(bad("invalid_protected")),
    };
    let timing =
        pad_start.is_some() || pad_stop.is_some() || extend.is_some() || priority.is_some();
    if timing && !matches!(rec.status.as_str(), "scheduled" | "recording") {
        return Err(error(StatusCode::CONFLICT, "already_finished"));
    }
    sqlx::query(
        "UPDATE dvr_recordings SET pad_start_secs = COALESCE(?, pad_start_secs),
            pad_stop_secs = COALESCE(?, pad_stop_secs), extend_secs = COALESCE(?, extend_secs),
            priority = COALESCE(?, priority), protected = COALESCE(?, protected), updated_at = ?
          WHERE id = ?",
    )
    .bind(pad_start)
    .bind(pad_stop)
    .bind(extend)
    .bind(priority)
    .bind(protected)
    .bind(iso(Utc::now()))
    .bind(&id)
    .execute(&s.pool)
    .await
    .map_err(db)?;
    if timing {
        reschedule(&s).await;
    }
    let rec = get_recording(&s.pool, &id)
        .await
        .map_err(db)?
        .ok_or_else(|| error(StatusCode::NOT_FOUND, "not_found"))?;
    let recording = dto_of(&s, &rec).await.map_err(db)?;
    Ok(json_ok(&json!({ "recording": recording })))
}

/// Cancel a scheduled/in-flight recording or delete a terminal one, and
/// reclaim what the row alone does not: an in-flight cancel stops ffmpeg (its
/// exit removes the parts), a terminal delete removes the finished files.
/// A cancelled episode of a series rule stays cancelled (the rule does not
/// schedule it again) until that row is deleted too.
pub(crate) async fn delete_route(
    State(s): State<AppState>,
    claims: Claims,
    Path(id): Path<String>,
) -> ApiResult {
    require_admin(&s, &claims)?;
    if let Err(r) = s.dvr_limit.check(&crate::api::limit_key(&claims)) {
        return Ok(r);
    }
    let not_found = || error(StatusCode::NOT_FOUND, "not_found");
    let rec = get_recording(&s.pool, &id)
        .await
        .map_err(db)?
        .ok_or_else(not_found)?;
    let outcome = cancel(&s.pool, &id, Utc::now())
        .await
        .map_err(db)?
        .ok_or_else(not_found)?;
    let d = recorder(&s)?.clone();
    if rec.status == "recording" && d.running().contains(&id) {
        tokio::spawn(async move { d.stop(&id).await });
    } else {
        // Nothing is writing: a terminal delete, or a cancel of a recording
        // that was between captures (its parts would otherwise be stranded).
        remove_files(d.dvr_dir(), &rec).await;
    }
    reschedule(&s).await;
    Ok(json_ok(&json!({ "status": outcome })))
}

/// A playback grant for a completed recording: a `recording` token bound to
/// this id and the caller, with the on-demand TTL (re-presented on every
/// range GET, so it must outlive the playback).
pub(crate) async fn grant_route(
    State(s): State<AppState>,
    claims: Claims,
    Path(id): Path<String>,
) -> ApiResult {
    let sub = sub_of(&claims)?;
    let rec = get_recording(&s.pool, &id)
        .await
        .map_err(db)?
        .ok_or_else(|| error(StatusCode::NOT_FOUND, "not_found"))?;
    if rec.status != "completed" || rec.file_path.is_none() {
        return Err(error(StatusCode::NOT_FOUND, "not_ready"));
    }
    let antenna = crate::tuner::is_tuner_id(rec.channel_stream_id);
    if antenna && !recorder(&s)?.players().free() {
        return Ok(watch::busy());
    }
    let t = crate::playlist::sign(
        &s.config.stream_token_secret,
        StreamKind::Recording,
        &id,
        &sub,
        s.config.iptv_ondemand_token_ttl_secs as i64,
        None,
    );
    if antenna {
        // The broadcast as recorded plays in no browser: see `watch`. `v` tells
        // two viewers of one recording apart.
        let v = ulid::Ulid::generate();
        return Ok(json_ok(&json!({
            "url": format!("/api/dvr/recordings/{id}/hls/index.m3u8?t={t}&v={v}"),
            "delivery": "hls",
            "mime": "application/vnd.apple.mpegurl",
        })));
    }
    Ok(json_ok(&json!({
        "url": format!("/api/dvr/recordings/{id}/play?t={t}"),
        "delivery": "progressive",
        "mime": "video/mp2t",
    })))
}

/// Range-serve a completed recording as one resource, however many parts it
/// was captured in. A `?t=` token must be a recording token for this id
/// (membership is Hono's check); tokenless needs a principal.
pub(crate) async fn play_route(
    State(s): State<AppState>,
    claims: Claims,
    Path(id): Path<String>,
    Query(q): Params,
    headers: HeaderMap,
) -> Response {
    let (_, path) = match playable(&s, &claims, &id, &q).await {
        Ok(r) => r,
        Err(r) => return r,
    };
    let range = headers.get(header::RANGE).and_then(|h| h.to_str().ok());
    playback::serve(&path, range).await
}

/// The completed recording `id` and where it is, for a caller with its token or
/// a principal.
async fn playable(
    s: &AppState,
    claims: &Claims,
    id: &str,
    q: &[(String, String)],
) -> Result<(Recording, String), Response> {
    match param(q, "t").filter(|t| !t.is_empty()) {
        Some(t) => {
            check_token(s, claims, t, StreamKind::Recording, Some(id))?;
        }
        None => {
            sub_of(claims).map_err(IntoResponse::into_response)?;
        }
    }
    let rec = get_recording(&s.pool, id)
        .await
        .map_err(|e| db(e).into_response())?
        .filter(|r| r.status == "completed");
    match rec.and_then(|r| r.file_path.clone().map(|p| (r, p))) {
        Some(found) => Ok(found),
        None => Err(error(StatusCode::NOT_FOUND, "not_ready").into_response()),
    }
}

/// An antenna recording's playlist and segments (`watch`), under the same rules
/// as [`play_route`]. A provider's recording plays as it is.
pub(crate) async fn hls_route(
    State(s): State<AppState>,
    claims: Claims,
    Path((id, file)): Path<(String, String)>,
    Query(q): Params,
) -> Response {
    let (rec, path) = match playable(&s, &claims, &id, &q).await {
        Ok(r) => r,
        Err(r) => return r,
    };
    if !crate::tuner::is_tuner_id(rec.channel_stream_id) {
        return error(StatusCode::NOT_FOUND, "not_found").into_response();
    }
    let recorder = match recorder(&s) {
        Ok(r) => r,
        Err(e) => return e.into_response(),
    };
    let viewer = param(&q, "v").unwrap_or("web");
    // Both are letters and digits (and a token's dots, dashes and underscores).
    let query = match param(&q, "t").filter(|t| !t.is_empty()) {
        Some(t) => format!("t={t}&v={viewer}"),
        None => format!("v={viewer}"),
    };
    let players = recorder.players();
    players.serve(&id, viewer, &path, &file, &query).await
}

/// Fuzz entry points for this module's private parsers (see `crate::fuzz_api`).
#[doc(hidden)]
pub mod fuzz {
    use super::*;

    /// A `Range` header against a file size taken from the first eight bytes.
    pub fn range(data: &[u8]) {
        let (head, rest) = data.split_at(data.len().min(8));
        let mut size = [0u8; 8];
        size[..head.len()].copy_from_slice(head);
        let size = u64::from_le_bytes(size);
        let header = String::from_utf8_lossy(rest);
        for size in [size, size & 0xffff, 0, 1, u64::MAX] {
            if let Some(Ok((start, end))) = parse_range(Some(&header), size) {
                assert!(start <= end && end < size, "range outside the file");
            }
        }
        assert!(parse_range(None, size).is_none());
    }

    /// The schedule route's JSON body, as the route coerces it, then `validate`
    /// and the scheduler's transitions over the same strings.
    pub fn body(data: &[u8]) {
        let Ok(body) = serde_json::from_slice::<Value>(data) else {
            return;
        };
        let int = |key: &str| opt_int(&body, key).unwrap_or(None);
        let input = NewRecording {
            channel_stream_id: body
                .get("channel_stream_id")
                .map_or(f64::NAN, crate::api::js_number),
            channel_name: js_string(body.get("channel_name")),
            title: js_string(body.get("title")),
            start_utc: js_string(body.get("start_utc")),
            stop_utc: js_string(body.get("stop_utc")),
            pad_start_secs: int("pad_start_secs"),
            pad_stop_secs: int("pad_stop_secs"),
            extend_secs: int("extend_secs"),
            ..NewRecording::default()
        };
        let existing = vec![(input.stop_utc.clone(), input.start_utc.clone())];
        let now = Utc::now();
        let _ = validate(&input, now, &existing);
        let _ = validate(&input, now, &[]);
        let _ = capture::record_session_id(&input.title);
        let _ = capture::signal_name(input.channel_stream_id as i32);
    }
}

#[cfg(test)]
mod tests;
