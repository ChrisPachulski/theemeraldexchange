//! Nightly subtitle preparation: which file is next, and what came of it.
//!
//! The transcoder does the work (`POST /api/transcode/subtitles/prepare`):
//! embedded text, files beside the video, image tracks read into text, each
//! checked against the audio, and a transcription where a title has nothing.
//! This module walks the library inside a nightly window, one file at a time:
//!
//! 1. every file without a current record, without transcription, so tracks
//!    that already exist are ready first and cost minutes, not nights;
//! 2. then files spoken in the household's first language that have no full
//!    track in it are transcribed, for as long as the window lasts. Only that
//!    language is generated; every other one a file already has is offered. The
//!    transcoder keeps partial progress, so a film cut
//!    off at the end of one night continues the next.
//!
//! Off until an admin saves a live window in `media.db` or the inherited
//! `MEDIA_SUBTITLE_WINDOW` (`HH:MM-HH:MM`, local time) default names the hours
//! the server may be busy, checked within 60 s and between files. Never moves
//! or writes a library file.

use std::collections::HashSet;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use chrono::NaiveTime;
use serde::{Deserialize, Serialize};
use tokio::time::Instant;

use crate::config::Config;
use crate::db::Db;
use crate::lang_gate::whisper_code;
use crate::models::{AudioTrack, SubtitleTrack};

pub(crate) mod schedule;

/// Bump to prepare every file once more (a better reader or sync check).
pub const PREP_RULE: i64 = 1;
/// Files asked for per query.
const BATCH: i64 = 25;
/// How often a closed window is looked at again.
pub const WINDOW_POLL: Duration = Duration::from_secs(60);
/// Wait while the library scanner runs.
pub const SCAN_POLL: Duration = Duration::from_secs(5);
/// Between passes inside one window: picks up files that arrive overnight.
pub const IDLE: Duration = Duration::from_secs(15 * 60);
/// Failures in a row before a file is left alone until it changes. One a
/// night, so a problem of the server's has most of a week to be fixed.
pub const MAX_ATTEMPTS: i64 = 5;
/// Folders beside a video that may hold its subtitles, lower-case. Shared with
/// the transcoder, which decides which files in them are the video's.
pub const SUBTITLE_FOLDERS: &[&str] = &["subs", "sub", "subtitles", "subtitle"];
/// Subtitle file extensions, lower-case.
pub const SUBTITLE_EXTENSIONS: &[&str] = &["srt", "ass", "ssa", "vtt", "sub", "idx", "smi", "sami"];
/// A transcription needs at least this much window left to be worth starting.
const MIN_GENERATE: Duration = Duration::from_secs(10 * 60);
/// Consecutive transcoder errors that mean the service, not the files.
const MAX_BROKEN: u32 = 3;
/// For a question the transcoder answers from its cache directory.
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(10);
/// Slack for the transcoder to stop and answer after its budget.
const ANSWER_SLACK: Duration = Duration::from_secs(5 * 60);

/// The household's first subtitle language: the first entry of
/// `MEDIA_SUBTITLE_LANGUAGES` (comma-separated, English when unset). The
/// transcoder lists tracks in the whole order; here only the first matters.
pub fn first_language(setting: &str) -> String {
    setting
        .split(',')
        .map(str::trim)
        .find(|l| whisper_code(l).is_some())
        .unwrap_or("eng")
        .to_ascii_lowercase()
}

/// Whether two tags name the same language, in any of their forms.
fn same(a: &str, b: &str) -> bool {
    matches!((whisper_code(a), whisper_code(b)), (Some(a), Some(b)) if a == b)
}

/// Whether a transcoder URL is configured for background subtitle scheduling.
pub(crate) fn transcoder_configured(config: &Config) -> bool {
    config
        .transcoder_url
        .as_deref()
        .is_some_and(|u| !u.trim().is_empty())
}

fn parse_hhmm_strict(b: &[u8]) -> Option<NaiveTime> {
    if b.len() != 5
        || b[2] != b':'
        || !b[0].is_ascii_digit()
        || !b[1].is_ascii_digit()
        || !b[3].is_ascii_digit()
        || !b[4].is_ascii_digit()
    {
        return None;
    }
    let hour = u32::from(b[0] - b'0') * 10 + u32::from(b[1] - b'0');
    let minute = u32::from(b[3] - b'0') * 10 + u32::from(b[4] - b'0');
    NaiveTime::from_hms_opt(hour, minute, 0)
}

/// The hours preparation may run, in local time. May cross midnight.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Window {
    start: NaiveTime,
    end: NaiveTime,
}

impl std::fmt::Display for Window {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        use chrono::Timelike;
        write!(
            f,
            "{:02}:{:02}-{:02}:{:02}",
            self.start.hour(),
            self.start.minute(),
            self.end.hour(),
            self.end.minute()
        )
    }
}

impl Window {
    /// Strict `HH:MM-HH:MM` (24-hour, two-digit hour and minute, no whitespace,
    /// distinct endpoints) for API JSON and persisted rows.
    pub(crate) fn parse_strict(s: &str) -> Option<Self> {
        let b = s.as_bytes();
        if b.len() != 11 || b[5] != b'-' {
            return None;
        }
        let start = parse_hhmm_strict(&b[..5])?;
        let end = parse_hhmm_strict(&b[6..])?;
        (start != end).then_some(Window { start, end })
    }

    /// `HH:MM-HH:MM`; `None` for anything else, or for an empty window.
    pub fn parse(s: &str) -> Option<Self> {
        let (a, b) = s.trim().split_once('-')?;
        let start = NaiveTime::parse_from_str(a.trim(), "%H:%M").ok()?;
        let end = NaiveTime::parse_from_str(b.trim(), "%H:%M").ok()?;
        (start != end).then_some(Window { start, end })
    }

    /// Read `MEDIA_SUBTITLE_WINDOW` without logging on malformed values.
    pub(crate) fn from_env_silent() -> Option<Self> {
        let raw = std::env::var("MEDIA_SUBTITLE_WINDOW").unwrap_or_default();
        if raw.trim().is_empty() {
            return None;
        }
        Self::parse(&raw)
    }

    /// The window named by `MEDIA_SUBTITLE_WINDOW`. A value that does not
    /// parse is logged and leaves preparation off.
    pub fn from_env() -> Option<Self> {
        let raw = std::env::var("MEDIA_SUBTITLE_WINDOW").unwrap_or_default();
        if raw.trim().is_empty() {
            return None;
        }
        let window = Self::parse(&raw);
        if window.is_none() {
            tracing::error!(value = %raw, "MEDIA_SUBTITLE_WINDOW is not HH:MM-HH:MM; subtitle preparation stays off");
        }
        window
    }

    /// Time left in the window at `now`, or `None` outside it.
    pub fn remaining(&self, now: NaiveTime) -> Option<Duration> {
        let day = chrono::TimeDelta::days(1);
        let left = if self.start < self.end {
            (now >= self.start && now < self.end).then(|| self.end - now)
        } else if now >= self.start {
            Some(self.end - now + day)
        } else if now < self.end {
            Some(self.end - now)
        } else {
            None
        };
        left.and_then(|d| d.to_std().ok()).filter(|d| !d.is_zero())
    }
}

/// One prepared track as the transcoder reports it. `sync` is kept as sent;
/// only [`coverage`] looks inside.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TrackReport {
    pub key: String,
    pub source: String,
    #[serde(default)]
    pub language: Option<String>,
    #[serde(default)]
    pub forced: bool,
    pub cues: u64,
    #[serde(default)]
    pub offered: bool,
    /// Carries the whole dialogue, by the transcoder's judgement.
    #[serde(default)]
    pub full: bool,
    pub sync: serde_json::Value,
}

/// What became of the transcription a request allowed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Generation {
    /// Transcribed, and the track is offered.
    Done,
    /// The budget ran out; progress is kept for the next request.
    Partial,
    /// Nothing to transcribe, or nothing usable came of it.
    Failed,
    /// Broken off by an error that may pass; progress is kept.
    Interrupted,
    /// No speech model is configured.
    Unavailable,
}

/// The transcoder's answer for one file.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PrepareReport {
    #[serde(default)]
    pub tracks: Vec<TrackReport>,
    #[serde(default)]
    pub seconds: f64,
    /// Absent when transcription was not allowed or not needed.
    #[serde(default)]
    pub generation: Option<Generation>,
    /// Why some track is missing that another try may bring.
    #[serde(default)]
    pub retry: Option<String>,
}

impl PrepareReport {
    /// A track with the whole dialogue in `language`. An untagged one counts:
    /// it is far more often the household's language than not.
    fn has_full_track(&self, language: &str) -> bool {
        self.tracks.iter().any(|t| {
            t.offered
                && t.full
                && t.language
                    .as_deref()
                    .is_none_or(|l| whisper_code(l).is_none() || same(l, language))
        })
    }
}

/// How this module reaches the transcoder.
#[derive(Clone)]
pub struct Transcoder {
    url: String,
    secret: Option<String>,
    server_id: String,
    http: emerald_fetch::InternalFetcher,
    /// The one language that is ever generated.
    language: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrepareFailure {
    /// About this file; recorded and not retried until the file changes.
    File(String),
    /// The transcoder took the file and did not finish: an error of its own, or
    /// it died. Counted against the file; [`MAX_BROKEN`] in a row end the pass.
    Broken(String),
    /// The file was replaced meanwhile: the scanner's to index first.
    Changed,
    /// About the service; the pass stops and nothing is recorded.
    Unavailable(String),
}

#[derive(Serialize)]
struct PrepareBody<'a> {
    path: &'a str,
    subtitle_tracks: &'a [SubtitleTrack],
    generate: bool,
    rule: i64,
    /// The language to generate, when `generate`.
    language: &'a str,
    budget_secs: u64,
}

impl Transcoder {
    /// `None` when no `MEDIA_TRANSCODER_URL` is configured.
    pub fn from_config(config: &Config) -> Option<Self> {
        let url = config
            .transcoder_url
            .as_deref()?
            .trim()
            .trim_end_matches('/');
        if url.is_empty() {
            return None;
        }
        Some(Transcoder {
            url: format!("{url}/api/transcode/subtitles/prepare"),
            secret: config.internal_principal_secret.clone(),
            server_id: config.server_id.clone(),
            http: emerald_fetch::InternalFetcher::builder()
                .origin(url)
                // Never take the principal to wherever a redirect points.
                .no_redirects()
                .build()
                .expect("HTTP client (TLS init)"),
            language: first_language(
                &std::env::var("MEDIA_SUBTITLE_LANGUAGES").unwrap_or_default(),
            ),
        })
    }

    /// A service principal: no user is behind this request.
    fn bearer(&self) -> Option<String> {
        use emerald_contracts::internal_principal::{
            DEFAULT_TTL_SECS, InternalClaims, encrypt_with_secret,
        };
        let secret = self.secret.as_ref()?;
        let now = chrono::Utc::now().timestamp();
        let claims = InternalClaims {
            iss: "eex".into(),
            sub: "service:media-core-subtitle-prep".into(),
            role: "service".into(),
            auth_mode: "service".into(),
            server_id: self.server_id.clone(),
            device_id: None,
            req_id: format!("mc-subs-{now}"),
            iat: now,
            exp: now + DEFAULT_TTL_SECS,
        };
        Some(encrypt_with_secret(secret.as_bytes(), &claims))
    }

    /// Prepare one file within `budget`, transcribing it if `generate`.
    async fn prepare(
        &self,
        file: &Candidate,
        generate: bool,
        budget: Duration,
    ) -> Result<PrepareReport, PrepareFailure> {
        let subtitles: Vec<SubtitleTrack> =
            serde_json::from_str(&file.subtitle_tracks_json).unwrap_or_default();
        let mut request = self
            .http
            .post(&self.url)
            .timeout(budget + ANSWER_SLACK)
            .json(&PrepareBody {
                path: &file.path,
                subtitle_tracks: &subtitles,
                generate,
                rule: PREP_RULE,
                language: &self.language,
                budget_secs: budget.as_secs(),
            });
        if let Some(bearer) = self.bearer() {
            request = request.bearer_auth(bearer);
        }
        let response = request.send().await.map_err(|e| {
            // Refused: nobody is there. Anything later happened over this
            // file, and if it was the file that killed the transcoder, asking
            // for it first again next time would never get past it.
            if e.is_connect() {
                PrepareFailure::Unavailable(format!("request failed: {e}"))
            } else {
                PrepareFailure::Broken(format!("no answer: {e}"))
            }
        })?;
        let status = response.status();
        if status.as_u16() == 500 {
            return Err(PrepareFailure::Broken("status 500".into()));
        }
        if status.as_u16() == 409 {
            return Err(PrepareFailure::Changed);
        }
        if matches!(status.as_u16(), 403 | 404 | 422) {
            return Err(PrepareFailure::File(format!(
                "transcoder_{}",
                status.as_u16()
            )));
        }
        if !status.is_success() {
            return Err(PrepareFailure::Unavailable(format!(
                "status {}",
                status.as_u16()
            )));
        }
        response
            .json()
            .await
            .map_err(|e| PrepareFailure::Broken(format!("unreadable report: {e}")))
    }

    /// Whether the transcoder still holds the finished tracks of `path`. `None`
    /// when it cannot say.
    async fn holds(&self, path: &str) -> Option<bool> {
        let url = self.url.strip_suffix("/prepare")?;
        let mut request = self
            .http
            .post(format!("{url}/tracks"))
            .timeout(LOOKUP_TIMEOUT)
            .json(&serde_json::json!({ "path": path }));
        if let Some(bearer) = self.bearer() {
            request = request.bearer_auth(bearer);
        }
        let response = request.send().await.ok()?;
        if !response.status().is_success() {
            return None;
        }
        let answer: serde_json::Value = response.json().await.ok()?;
        answer.get("complete")?.as_bool()
    }
}

/// Subtitle files a video could own, as `name:size:mtime` lines: those that
/// start with the video's stem in its folder, and everything in a
/// [`SUBTITLE_FOLDERS`] folder beside it (one level of subfolders deep). Which of them
/// belong to the video is the transcoder's decision; this only has to change
/// when they do. Empty when there are none.
pub fn sidecar_fingerprint(video: &Path) -> String {
    let (Some(dir), Some(stem)) = (video.parent(), video.file_stem().and_then(|s| s.to_str()))
    else {
        return String::new();
    };
    let stem = stem.to_lowercase();
    let mut found = Vec::new();
    let mut visit = |folder: &Path, prefix: &str| -> Vec<std::path::PathBuf> {
        let mut folders = Vec::new();
        for entry in std::fs::read_dir(folder).into_iter().flatten().flatten() {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().to_lowercase();
            let Ok(meta) = entry.metadata() else { continue };
            if meta.is_dir() {
                folders.push(path);
            } else if name.starts_with(prefix)
                && name
                    .rsplit_once('.')
                    .is_some_and(|(_, ext)| SUBTITLE_EXTENSIONS.contains(&ext))
            {
                let mtime = meta
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map_or(0, |d| d.as_secs());
                let shown = path.strip_prefix(dir).unwrap_or(&path).to_string_lossy();
                found.push(format!("{shown}:{}:{mtime}", meta.len()));
            }
        }
        folders
    };
    let folders = visit(dir, &stem);
    for folder in folders {
        let name = folder
            .file_name()
            .map(|n| n.to_string_lossy().to_lowercase());
        if name.is_some_and(|n| SUBTITLE_FOLDERS.contains(&n.as_str())) {
            for inner in visit(&folder, "") {
                visit(&inner, "");
            }
        }
    }
    found.sort();
    found.join("\n")
}

impl Candidate {
    /// Whether the default audio may be spoken in `language`: tagged so, or
    /// not tagged (the transcoder listens before it transcribes).
    fn may_speak(&self, language: &str) -> bool {
        let audio: Vec<AudioTrack> =
            serde_json::from_str(&self.audio_tracks_json).unwrap_or_default();
        audio.first().is_none_or(|a| {
            a.language
                .as_deref()
                .is_none_or(|l| whisper_code(l).is_none() || same(l, language))
        })
    }
}

#[derive(Debug, Clone, sqlx::FromRow)]
struct Candidate {
    id: i64,
    path: String,
    size_bytes: i64,
    mtime: String,
    audio_tracks_json: String,
    subtitle_tracks_json: String,
    attempts: i64,
}

/// Files of an episode or movie, most-watched titles first, then newest, and
/// any that failed before after all others. The `{filter}` picks the phase.
fn candidate_sql(filter: &str) -> String {
    format!(
        "WITH activity AS ( \
           SELECT e.file_id AS file_id, s.n AS n FROM episodes e JOIN ( \
             SELECT e2.show_id AS show_id, COUNT(*) AS n FROM media_watch_state w \
             JOIN episodes e2 ON w.media_kind = 'episode' AND e2.id = w.media_id \
             GROUP BY e2.show_id) s ON s.show_id = e.show_id \
           UNION ALL \
           SELECT m.file_id, COUNT(*) FROM media_watch_state w \
           JOIN movies m ON w.media_kind = 'movie' AND m.id = w.media_id \
           GROUP BY m.file_id), \
         watched AS (SELECT file_id, MAX(n) AS n FROM activity GROUP BY file_id) \
         SELECT mf.id, mf.path, mf.size_bytes, mf.mtime, mf.audio_tracks_json, \
                mf.subtitle_tracks_json, \
                CASE WHEN {SAME} THEN sp.attempts ELSE 0 END AS attempts \
         FROM media_files mf LEFT JOIN media_subtitle_prep sp ON sp.file_id = mf.id \
         LEFT JOIN watched wa ON wa.file_id = mf.id \
         WHERE {TITLED} AND {filter} \
         ORDER BY attempts, COALESCE(wa.n, 0) DESC, mf.id DESC LIMIT ?2"
    )
}

const TITLED: &str = "(EXISTS (SELECT 1 FROM episodes e WHERE e.file_id = mf.id) \
     OR EXISTS (SELECT 1 FROM movies m WHERE m.file_id = mf.id))";
/// A record made under the current rule for the file as it is now...
const SAME: &str = "(sp.file_id IS NOT NULL AND sp.rule = ?1 \
     AND sp.size_bytes = mf.size_bytes AND sp.mtime = mf.mtime)";
/// ... that needs no second try.
const CURRENT: &str = "(sp.file_id IS NOT NULL AND sp.rule = ?1 \
     AND sp.size_bytes = mf.size_bytes AND sp.mtime = mf.mtime AND sp.generation <> 'retry')";

async fn candidates(db: &Db, filter: &str, limit: i64) -> Result<Vec<Candidate>, sqlx::Error> {
    sqlx::query_as(sqlx::AssertSqlSafe(candidate_sql(filter)))
        .bind(PREP_RULE)
        .bind(limit)
        .fetch_all(&db.pool)
        .await
}

async fn store(
    db: &Db,
    file: &Candidate,
    sidecars: &str,
    generation: &str,
    attempts: i64,
    outcome: &Result<PrepareReport, String>,
) -> Result<(), sqlx::Error> {
    let (tracks, seconds, error) = match outcome {
        Ok(r) => (r.tracks.as_slice(), r.seconds, r.retry.as_deref()),
        Err(e) => (&[][..], 0.0, Some(e.as_str())),
    };
    sqlx::query(
        "INSERT OR REPLACE INTO media_subtitle_prep \
         (file_id, rule, size_bytes, mtime, sidecars, generation, attempts, offered, \
          tracks_json, seconds, error, prepared_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(file.id)
    .bind(PREP_RULE)
    .bind(file.size_bytes)
    .bind(&file.mtime)
    .bind(sidecars)
    .bind(generation)
    .bind(attempts)
    .bind(tracks.iter().filter(|t| t.offered).count() as i64)
    .bind(serde_json::to_string(tracks).unwrap_or_else(|_| "[]".into()))
    .bind(seconds)
    .bind(error)
    .bind(chrono::Utc::now().to_rfc3339())
    .execute(&db.pool)
    .await
    .map(|_| ())
}

/// Count a failure against `file`, keeping what is known about its tracks when
/// this was its transcription.
async fn store_failure(
    db: &Db,
    file: &Candidate,
    sidecars: &str,
    transcribing: bool,
    error: &str,
) -> Result<(), sqlx::Error> {
    let attempts = file.attempts + 1;
    let last = attempts >= MAX_ATTEMPTS;
    if !transcribing {
        let generation = if last { "failed" } else { "retry" };
        let outcome = Err(error.to_string());
        return store(db, file, sidecars, generation, attempts, &outcome).await;
    }
    sqlx::query(
        "UPDATE media_subtitle_prep SET attempts = ?, error = ?, \
         generation = CASE WHEN ? THEN 'failed' ELSE generation END WHERE file_id = ?",
    )
    .bind(attempts)
    .bind(error)
    .bind(last)
    .bind(file.id)
    .execute(&db.pool)
    .await
    .map(|_| ())
}

/// Forget the record of every file whose finished tracks the transcoder no
/// longer holds: its cache is on scratch and can be lost or pruned, and nothing
/// else would bring the tracks back.
async fn forget_lost_tracks<F, Fut>(
    db: &Db,
    transcoder: &Transcoder,
    deadline: Instant,
    should_stop: &F,
    report: &mut PassReport,
) -> Result<u64, sqlx::Error>
where
    F: Fn() -> Fut,
    Fut: std::future::Future<Output = Option<String>>,
{
    let rows: Vec<(i64, String)> = sqlx::query_as(
        "SELECT mf.id, mf.path FROM media_subtitle_prep sp \
         JOIN media_files mf ON mf.id = sp.file_id \
         WHERE sp.rule = ? AND sp.offered > 0 AND sp.size_bytes = mf.size_bytes \
         AND sp.mtime = mf.mtime",
    )
    .bind(PREP_RULE)
    .fetch_all(&db.pool)
    .await?;
    let mut lost = 0;
    for (id, path) in rows {
        if let Some(reason) = should_stop().await {
            report.stopped = Some(reason);
            break;
        }
        // An absent video says nothing about the cache.
        if Instant::now() >= deadline {
            break;
        }
        if !tokio::fs::try_exists(&path).await.unwrap_or(false) {
            continue;
        }
        match transcoder.holds(&path).await {
            Some(true) => {}
            Some(false) => {
                sqlx::query("DELETE FROM media_subtitle_prep WHERE file_id = ?")
                    .bind(id)
                    .execute(&db.pool)
                    .await?;
                lost += 1;
            }
            None => break,
        }
    }
    Ok(lost)
}

/// Forget the record of every file whose neighbouring subtitle files changed,
/// so this pass prepares it again. Returns how many.
async fn forget_changed_sidecars<F, Fut>(
    db: &Db,
    deadline: Instant,
    should_stop: &F,
    report: &mut PassReport,
) -> Result<u64, sqlx::Error>
where
    F: Fn() -> Fut,
    Fut: std::future::Future<Output = Option<String>>,
{
    let rows: Vec<(i64, String, String)> = sqlx::query_as(
        "SELECT mf.id, mf.path, sp.sidecars FROM media_subtitle_prep sp \
         JOIN media_files mf ON mf.id = sp.file_id WHERE sp.rule = ?",
    )
    .bind(PREP_RULE)
    .fetch_all(&db.pool)
    .await?;
    let mut total = 0;
    let mut iter = rows.into_iter();
    loop {
        let batch: Vec<_> = iter.by_ref().take(BATCH as usize).collect();
        if batch.is_empty() {
            break;
        }
        if let Some(reason) = should_stop().await {
            report.stopped = Some(reason);
            break;
        }
        if Instant::now() >= deadline {
            report.stopped = Some("window closed".into());
            break;
        }
        let changed = tokio::task::spawn_blocking(move || {
            batch
                .into_iter()
                // An absent video (an unmounted share) says nothing about them.
                .filter(|(_, path, was)| {
                    let path = Path::new(path);
                    path.is_file() && sidecar_fingerprint(path) != *was
                })
                .map(|(id, _, _)| id)
                .collect::<Vec<_>>()
        })
        .await
        .unwrap_or_default();
        for id in changed {
            sqlx::query("DELETE FROM media_subtitle_prep WHERE file_id = ?")
                .bind(id)
                .execute(&db.pool)
                .await?;
            total += 1;
        }
    }
    Ok(total)
}

/// What one pass did.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize)]
pub struct PassReport {
    /// Files whose own tracks were prepared.
    pub prepared: u64,
    /// Transcriptions finished.
    pub generated: u64,
    /// Missing or resized files, left for the scanner.
    pub skipped: u64,
    pub errors: u64,
    /// Why the pass ended before the work did.
    pub stopped: Option<String>,
}

/// One pass, ended at `deadline`. Never errors and never touches a library
/// file; an unreachable transcoder ends it with nothing recorded.
pub async fn run_pass(
    db: &Db,
    transcoder: &Transcoder,
    scanning: &AtomicBool,
    deadline: Instant,
    scan_poll: Duration,
) -> PassReport {
    run_pass_checked(db, transcoder, scanning, deadline, scan_poll, || async {
        None
    })
    .await
}

pub(crate) async fn run_pass_checked<F, Fut>(
    db: &Db,
    transcoder: &Transcoder,
    scanning: &AtomicBool,
    deadline: Instant,
    scan_poll: Duration,
    should_stop: F,
) -> PassReport
where
    F: Fn() -> Fut,
    Fut: std::future::Future<Output = Option<String>>,
{
    let mut report = PassReport::default();
    let outcome = async {
        if let Some(reason) = should_stop().await {
            report.stopped = Some(reason);
            return Ok(());
        }
        let changed = forget_changed_sidecars(db, deadline, &should_stop, &mut report).await?;
        if changed > 0 {
            tracing::info!(changed, "subtitle files beside these videos changed");
        }
        if report.stopped.is_some() {
            return Ok(());
        }
        let lost = forget_lost_tracks(db, transcoder, deadline, &should_stop, &mut report).await?;
        if lost > 0 {
            tracing::warn!(
                lost,
                "prepared subtitles are gone from the transcoder; preparing them again"
            );
        }
        if report.stopped.is_some() {
            return Ok(());
        }
        let unprepared = format!("NOT {CURRENT}");
        let pending = format!("{CURRENT} AND sp.generation = 'pending'");
        for (filter, generate) in [(unprepared.as_str(), false), (pending.as_str(), true)] {
            run_phase(
                db,
                transcoder,
                scanning,
                deadline,
                scan_poll,
                filter,
                generate,
                &should_stop,
                &mut report,
            )
            .await?;
            if report.stopped.is_some() {
                break;
            }
        }
        Ok::<_, sqlx::Error>(())
    }
    .await;
    if let Err(e) = outcome {
        tracing::warn!(error = %e, "subtitle preparation: database error");
        report.stopped = Some("database error".into());
    }
    if report != PassReport::default() {
        tracing::info!(?report, "subtitle preparation pass ended");
    }
    report
}

#[allow(clippy::too_many_arguments)]
async fn run_phase<F, Fut>(
    db: &Db,
    transcoder: &Transcoder,
    scanning: &AtomicBool,
    deadline: Instant,
    scan_poll: Duration,
    filter: &str,
    generate: bool,
    should_stop: &F,
    report: &mut PassReport,
) -> Result<(), sqlx::Error>
where
    F: Fn() -> Fut,
    Fut: std::future::Future<Output = Option<String>>,
{
    // Asked for once per pass, whatever the answer: a file that stays a
    // candidate (skipped, or cut off part-way) must not be asked for again.
    let mut seen: HashSet<i64> = HashSet::new();
    let mut broken = 0;
    loop {
        if let Some(reason) = should_stop().await {
            report.stopped = Some(reason);
            return Ok(());
        }
        let batch: Vec<Candidate> = candidates(db, filter, BATCH + seen.len() as i64)
            .await?
            .into_iter()
            .filter(|c| !seen.contains(&c.id))
            .collect();
        if batch.is_empty() {
            return Ok(());
        }
        for file in batch {
            seen.insert(file.id);
            while scanning.load(Ordering::SeqCst) {
                if let Some(reason) = should_stop().await {
                    report.stopped = Some(reason);
                    return Ok(());
                }
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() || (generate && left < MIN_GENERATE) {
                    report.stopped = Some("window closed".into());
                    return Ok(());
                }
                tokio::time::sleep(scan_poll).await;
            }
            if let Some(reason) = should_stop().await {
                report.stopped = Some(reason);
                return Ok(());
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() || (generate && left < MIN_GENERATE) {
                report.stopped = Some("window closed".into());
                return Ok(());
            }
            match tokio::fs::metadata(&file.path).await {
                Ok(meta) if meta.len() as i64 == file.size_bytes => {}
                _ => {
                    report.skipped += 1;
                    continue;
                }
            }
            let path = file.path.clone();
            let sidecars =
                tokio::task::spawn_blocking(move || sidecar_fingerprint(Path::new(&path)))
                    .await
                    .unwrap_or_default();
            let answer = match transcoder.prepare(&file, generate, left).await {
                Ok(answer) => {
                    broken = 0;
                    Ok(answer)
                }
                Err(PrepareFailure::File(e)) => Err(e),
                Err(PrepareFailure::Broken(e)) => {
                    broken += 1;
                    report.errors += 1;
                    tracing::warn!(file_id = file.id, path = %file.path, error = %e, attempt = file.attempts + 1, "subtitle preparation failed");
                    store_failure(db, &file, &sidecars, generate, &e).await?;
                    if broken == MAX_BROKEN {
                        report.stopped = Some(format!("{MAX_BROKEN} failures in a row"));
                        return Ok(());
                    }
                    continue;
                }
                Err(PrepareFailure::Changed) => {
                    report.skipped += 1;
                    continue;
                }
                Err(PrepareFailure::Unavailable(reason)) => {
                    tracing::info!(file_id = file.id, %reason, "subtitle preparation: transcoder did not answer; pass stopped");
                    report.stopped = Some(reason);
                    return Ok(());
                }
            };
            let again = answer
                .as_ref()
                .is_ok_and(|r| r.retry.is_some() || r.generation == Some(Generation::Interrupted))
                && file.attempts + 1 < MAX_ATTEMPTS;
            let attempts = if again { file.attempts + 1 } else { 0 };
            let generation = match &answer {
                Err(_) => "failed",
                Ok(r) if again && r.generation != Some(Generation::Interrupted) => "retry",
                Ok(r) => match r.generation {
                    Some(Generation::Done) => "done",
                    Some(Generation::Failed) => "failed",
                    Some(Generation::Interrupted) if !again => "failed",
                    _ if r.has_full_track(&transcoder.language)
                        || !file.may_speak(&transcoder.language) =>
                    {
                        "none"
                    }
                    _ => "pending",
                },
            };
            store(db, &file, &sidecars, generation, attempts, &answer).await?;
            match &answer {
                Err(e) => {
                    report.errors += 1;
                    tracing::warn!(file_id = file.id, path = %file.path, error = %e, "subtitle preparation failed");
                }
                Ok(r) if generate => {
                    if r.generation == Some(Generation::Done) {
                        report.generated += 1;
                    }
                    if r.generation == Some(Generation::Unavailable) {
                        report.stopped = Some("no speech model configured".into());
                        return Ok(());
                    }
                }
                Ok(_) => report.prepared += 1,
            }
        }
    }
}

/// How much of the library can show subtitles. The first block is what the
/// container probe alone knows (the starting point); the second is what
/// preparation has established so far.
#[derive(Debug, Default, Clone, PartialEq, Serialize)]
pub struct Coverage {
    /// Files behind an episode or movie.
    pub files: u64,
    /// ... with at least one embedded text track.
    pub text_track: u64,
    /// ... whose only subtitle tracks are images.
    pub image_only: u64,
    /// ... with no embedded subtitle track at all.
    pub no_track: u64,

    /// Files prepared as they are now.
    pub prepared: u64,
    /// ... offering at least one track with the whole dialogue.
    pub with_full_track: u64,
    /// ... whose own tracks give nothing and wait for a transcription.
    pub awaiting_generation: u64,
    pub failed: u64,
    /// Tracks by source, offered ones only.
    pub offered_by_source: std::collections::BTreeMap<String, u64>,
    /// Languages of offered tracks (`und` = untagged), by number of files.
    pub files_by_language: std::collections::BTreeMap<String, u64>,
    /// Tracks by sync verdict: verified, shifted, rejected, unchecked.
    pub tracks_by_sync: std::collections::BTreeMap<String, u64>,
    /// Absolute offset the check found on verified and shifted tracks, before
    /// any correction, in milliseconds.
    pub offset_ms_median: Option<u64>,
    pub offset_ms_worst: Option<u64>,
}

/// Compute [`Coverage`] from the stored probes and preparation records.
pub async fn coverage(db: &Db) -> Result<Coverage, sqlx::Error> {
    #[derive(sqlx::FromRow)]
    struct Row {
        subtitle_tracks_json: String,
        current: bool,
        generation: Option<String>,
        tracks_json: Option<String>,
        error: Option<String>,
    }
    let rows: Vec<Row> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT mf.subtitle_tracks_json, {CURRENT} AS current, sp.generation, sp.tracks_json, \
         sp.error FROM media_files mf \
         LEFT JOIN media_subtitle_prep sp ON sp.file_id = mf.id WHERE {TITLED}"
    )))
    .bind(PREP_RULE)
    .fetch_all(&db.pool)
    .await?;

    let mut c = Coverage::default();
    let mut offsets: Vec<u64> = Vec::new();
    for row in rows {
        c.files += 1;
        let probed: Vec<SubtitleTrack> =
            serde_json::from_str(&row.subtitle_tracks_json).unwrap_or_default();
        if probed.is_empty() {
            c.no_track += 1;
        } else if probed.iter().any(|t| !is_image(t)) {
            c.text_track += 1;
        } else {
            c.image_only += 1;
        }
        if !row.current {
            continue;
        }
        c.prepared += 1;
        c.failed += u64::from(row.error.is_some());
        c.awaiting_generation += u64::from(row.generation.as_deref() == Some("pending"));
        let tracks: Vec<TrackReport> =
            serde_json::from_str(row.tracks_json.as_deref().unwrap_or("[]")).unwrap_or_default();
        c.with_full_track += u64::from(tracks.iter().any(|t| t.offered && t.full));
        let mut languages = HashSet::new();
        for t in &tracks {
            let status = t.sync["status"].as_str().unwrap_or("unchecked");
            *c.tracks_by_sync.entry(status.to_string()).or_default() += 1;
            if matches!(status, "verified" | "shifted")
                && let Some(ms) = t.sync["offset_ms"].as_i64()
            {
                offsets.push(ms.unsigned_abs());
            }
            if t.offered {
                *c.offered_by_source.entry(t.source.clone()).or_default() += 1;
                languages.insert(t.language.clone().unwrap_or_else(|| "und".into()));
            }
        }
        for language in languages {
            *c.files_by_language.entry(language).or_default() += 1;
        }
    }
    offsets.sort_unstable();
    c.offset_ms_median = offsets.get(offsets.len() / 2).copied();
    c.offset_ms_worst = offsets.last().copied();
    Ok(c)
}

fn is_image(track: &SubtitleTrack) -> bool {
    matches!(
        track.codec.as_deref().unwrap_or("").trim(),
        "hdmv_pgs_subtitle" | "pgssub" | "dvd_subtitle" | "dvdsub" | "dvb_subtitle" | "xsub"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::extract::State;
    use axum::http::StatusCode;
    use axum::routing::post;
    use axum::{Json, Router};
    use serde_json::{Value, json};
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    #[test]
    fn a_window_may_cross_midnight_and_ends_when_it_says() {
        let at = |h, m| NaiveTime::from_hms_opt(h, m, 0).unwrap();
        let night = Window::parse("23:30-06:00").unwrap();
        assert_eq!(night.remaining(at(23, 29)), None);
        assert_eq!(
            night.remaining(at(23, 30)),
            Some(Duration::from_secs(6 * 3600 + 1800))
        );
        assert_eq!(night.remaining(at(5, 0)), Some(Duration::from_secs(3600)));
        assert_eq!(night.remaining(at(6, 0)), None);
        let early = Window::parse(" 01:00 - 07:00 ").unwrap();
        assert_eq!(early.remaining(at(0, 59)), None);
        assert_eq!(early.remaining(at(6, 59)), Some(Duration::from_secs(60)));
        assert_eq!(
            early.remaining(NaiveTime::from_hms_milli_opt(6, 59, 59, 500).unwrap()),
            Some(Duration::from_millis(500))
        );
        // Env parsing keeps chrono's unpadded compatibility; Display pads to HH:MM.
        assert_eq!(
            Window::parse("1:00-7:00").unwrap().to_string(),
            "01:00-07:00"
        );
        let midnight = Window::parse("23:59-00:00").unwrap();
        assert_eq!(
            midnight.remaining(at(23, 59)),
            Some(Duration::from_secs(60))
        );
        assert_eq!(midnight.remaining(at(0, 0)), None);
        for bad in ["", "on", "1-7", "25:00-07:00", "02:00-02:00"] {
            assert_eq!(Window::parse(bad), None, "{bad}");
        }
    }

    #[test]
    fn the_fingerprint_follows_a_videos_own_subtitle_files() {
        let dir = tempfile::tempdir().unwrap();
        let video = dir.path().join("Movie (2019).mkv");
        std::fs::write(&video, b"v").unwrap();
        assert_eq!(sidecar_fingerprint(&video), "");
        std::fs::write(dir.path().join("Other.srt"), b"x").unwrap();
        std::fs::write(dir.path().join("Movie (2019).nfo"), b"x").unwrap();
        assert_eq!(sidecar_fingerprint(&video), "", "not this video's");
        std::fs::write(dir.path().join("Movie (2019).en.srt"), b"x").unwrap();
        let one = sidecar_fingerprint(&video);
        assert!(one.starts_with("Movie (2019).en.srt:1:"), "{one}");
        std::fs::create_dir_all(dir.path().join("Subs/Movie (2019)")).unwrap();
        std::fs::write(dir.path().join("Subs/Movie (2019)/2_English.srt"), b"xy").unwrap();
        assert_eq!(sidecar_fingerprint(&video).lines().count(), 2);
        // Every folder and extension the transcoder looks at.
        std::fs::create_dir_all(dir.path().join("Subtitle")).unwrap();
        std::fs::write(dir.path().join("Subtitle/es.sami"), b"xy").unwrap();
        assert_eq!(sidecar_fingerprint(&video).lines().count(), 3);
    }

    type Answers = HashMap<String, Vec<(u16, Value)>>;

    type Gate = (
        tokio::sync::oneshot::Sender<String>,
        tokio::sync::oneshot::Receiver<()>,
    );

    /// Answers per path; records `(file name, generate)`. A status of 0 drops
    /// the connection without an answer.
    #[derive(Clone, Default)]
    struct Mock {
        lost: Arc<Mutex<HashSet<String>>>,
        answers: Arc<Mutex<Answers>>,
        asked: Arc<Mutex<Vec<(String, bool)>>>,
        gate: Arc<Mutex<Option<Gate>>>,
    }

    impl Mock {
        fn answer(&self, name: &str, status: u16, body: Value) {
            let mut answers = self.answers.lock().unwrap();
            answers.entry(name.into()).or_default().push((status, body));
        }
        fn take_asked(&self) -> Vec<(String, bool)> {
            std::mem::take(&mut self.asked.lock().unwrap())
        }
        fn arm_gate(
            &self,
        ) -> (
            tokio::sync::oneshot::Receiver<String>,
            tokio::sync::oneshot::Sender<()>,
        ) {
            let (asked_tx, asked_rx) = tokio::sync::oneshot::channel();
            let (resume_tx, resume_rx) = tokio::sync::oneshot::channel();
            *self.gate.lock().unwrap() = Some((asked_tx, resume_rx));
            (asked_rx, resume_tx)
        }
    }

    async fn answer(
        State(mock): State<Mock>,
        Json(body): Json<Value>,
    ) -> (StatusCode, Json<Value>) {
        let name = Path::new(body["path"].as_str().unwrap())
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        mock.asked
            .lock()
            .unwrap()
            .push((name.clone(), body["generate"].as_bool().unwrap()));
        assert!(body["budget_secs"].is_u64(), "every request ends in time");
        let gate = mock.gate.lock().unwrap().take();
        if let Some((asked_tx, resume_rx)) = gate {
            let _ = asked_tx.send(name.clone());
            let _ = resume_rx.await;
        }
        let mut answers = mock.answers.lock().unwrap();
        let queue = answers.get_mut(&name).expect("an unexpected file");
        let (status, body) = if queue.len() > 1 {
            queue.remove(0)
        } else {
            queue[0].clone()
        };
        drop(answers);
        assert_ne!(status, 0, "the transcoder dies here");
        (StatusCode::from_u16(status).unwrap(), Json(body))
    }

    async fn tracks(State(mock): State<Mock>, Json(body): Json<Value>) -> Json<Value> {
        let path = body["path"].as_str().unwrap();
        let name = Path::new(path).file_name().unwrap().to_string_lossy();
        let lost = mock.lost.lock().unwrap().contains(&*name);
        Json(json!({ "tracks": [], "complete": !lost }))
    }

    struct Bench {
        db: Db,
        dir: tempfile::TempDir,
        mock: Mock,
        transcoder: Transcoder,
    }

    async fn bench() -> Bench {
        let dir = tempfile::tempdir().unwrap();
        let mock = Mock::default();
        let app = Router::new()
            .route("/prepare", post(answer))
            .route("/tracks", post(tracks))
            .with_state(mock.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Bench {
            db: Db::connect(&dir.path().join("t.db").to_string_lossy())
                .await
                .unwrap(),
            dir,
            mock,
            transcoder: Transcoder {
                url: format!("http://{addr}/prepare"),
                secret: None,
                server_id: String::new(),
                http: emerald_fetch::InternalFetcher::builder()
                    .origin(&format!("http://{addr}"))
                    .build()
                    .unwrap(),
                language: "eng".into(),
            },
        }
    }

    impl Bench {
        async fn movie(&self, name: &str, subtitles: Value) -> i64 {
            let path = self.dir.path().join(name);
            std::fs::write(&path, b"video").unwrap();
            let id = sqlx::query(
                "INSERT INTO media_files (path, size_bytes, mtime, audio_tracks_json, \
                 subtitle_tracks_json, scanned_at) VALUES (?, 5, 'm1', '[]', ?, 't')",
            )
            .bind(path.to_string_lossy().into_owned())
            .bind(subtitles.to_string())
            .execute(&self.db.pool)
            .await
            .unwrap()
            .last_insert_rowid();
            sqlx::query("INSERT INTO movies (title, added_at, file_id) VALUES (?, 't', ?)")
                .bind(name)
                .bind(id)
                .execute(&self.db.pool)
                .await
                .unwrap();
            id
        }

        async fn pass(&self, left: Duration) -> PassReport {
            run_pass(
                &self.db,
                &self.transcoder,
                &AtomicBool::new(false),
                Instant::now() + left,
                Duration::from_millis(1),
            )
            .await
        }

        async fn generation(&self, id: i64) -> Option<String> {
            sqlx::query_scalar("SELECT generation FROM media_subtitle_prep WHERE file_id = ?")
                .bind(id)
                .fetch_optional(&self.db.pool)
                .await
                .unwrap()
        }
    }

    const NIGHT: Duration = Duration::from_secs(6 * 3600);

    fn track(source: &str, forced: bool, offered: bool, sync: Value) -> Value {
        json!({ "key": format!("{source}-1"), "source": source, "language": "eng",
                "forced": forced, "cues": 400, "offered": offered, "full": !forced, "sync": sync })
    }

    fn verified(ms: i64) -> Value {
        json!({ "status": "verified", "offset_ms": ms, "confidence": 9.0 })
    }

    #[tokio::test]
    async fn existing_tracks_come_first_and_only_a_title_without_one_is_transcribed() {
        let b = bench().await;
        let has = b.movie("has.mkv", json!([])).await;
        let forced_only = b.movie("forced.mkv", json!([])).await;
        b.mock.answer(
            "has.mkv",
            200,
            json!({ "tracks": [track("embedded", false, true, verified(40))], "seconds": 1.0 }),
        );
        let forced = track("embedded", true, true, verified(0));
        b.mock
            .answer("forced.mkv", 200, json!({ "tracks": [forced] }));
        b.mock.answer(
            "forced.mkv",
            200,
            json!({ "tracks": [forced], "generation": "partial" }),
        );
        b.mock.answer(
            "forced.mkv",
            200,
            json!({ "tracks": [forced, track("generated", false, true, verified(-90))],
                    "generation": "done" }),
        );

        let first = b.pass(NIGHT).await;
        assert_eq!(
            b.mock.take_asked(),
            vec![
                ("forced.mkv".into(), false),
                ("has.mkv".into(), false),
                ("forced.mkv".into(), true),
            ]
        );
        assert_eq!((first.prepared, first.generated), (2, 0));
        assert_eq!(b.generation(has).await.as_deref(), Some("none"));
        assert_eq!(b.generation(forced_only).await.as_deref(), Some("pending"));

        let second = b.pass(NIGHT).await;
        assert_eq!(
            b.mock.take_asked(),
            vec![("forced.mkv".into(), true)],
            "a cut-off transcription continues; finished files are left alone"
        );
        assert_eq!(second.generated, 1);
        assert_eq!(b.pass(NIGHT).await, PassReport::default());

        let c = coverage(&b.db).await.unwrap();
        assert_eq!((c.files, c.no_track, c.prepared), (2, 2, 2));
        assert_eq!((c.with_full_track, c.awaiting_generation), (2, 0));
        assert_eq!(c.offered_by_source["generated"], 1);
        assert_eq!(c.files_by_language["eng"], 2);
        assert_eq!(
            (c.offset_ms_median, c.offset_ms_worst),
            (Some(40), Some(90))
        );
    }

    #[test]
    fn the_first_known_language_of_the_setting_wins() {
        assert_eq!(first_language(""), "eng");
        assert_eq!(first_language(" SPA , eng"), "spa");
        assert_eq!(first_language("xx1,en"), "en");
    }

    #[tokio::test]
    async fn only_a_title_spoken_in_the_first_language_is_transcribed() {
        let b = bench().await;
        let spanish = json!({ "key": "emb-1", "source": "embedded", "language": "spa",
                              "cues": 400, "offered": true, "full": true, "sync": verified(0) });
        for (name, audio, want) in [
            (
                "english.mkv",
                json!([{ "index": 1, "language": "eng" }]),
                "pending",
            ),
            (
                "untagged.mkv",
                json!([{ "index": 1, "language": "und" }]),
                "pending",
            ),
            (
                "japanese.mkv",
                json!([{ "index": 1, "language": "jpn" }]),
                "none",
            ),
        ] {
            let id = b.movie(name, json!([])).await;
            sqlx::query("UPDATE media_files SET audio_tracks_json = ? WHERE id = ?")
                .bind(audio.to_string())
                .bind(id)
                .execute(&b.db.pool)
                .await
                .unwrap();
            b.mock.answer(name, 200, json!({ "tracks": [spanish] }));
            b.pass(Duration::from_secs(60)).await;
            assert_eq!(b.generation(id).await.as_deref(), Some(want), "{name}");
        }
    }

    #[tokio::test]
    async fn no_transcription_starts_near_the_end_of_the_window() {
        let b = bench().await;
        let id = b.movie("bare.mkv", json!([])).await;
        b.mock.answer("bare.mkv", 200, json!({ "tracks": [] }));
        let report = b.pass(Duration::from_secs(120)).await;
        assert_eq!(b.mock.take_asked().len(), 1);
        assert_eq!(report.stopped.as_deref(), Some("window closed"));
        assert_eq!(b.generation(id).await.as_deref(), Some("pending"));
    }

    #[tokio::test]
    async fn a_new_subtitle_file_or_a_changed_video_is_prepared_again() {
        let b = bench().await;
        let id = b.movie("film.mkv", json!([])).await;
        b.mock.answer(
            "film.mkv",
            200,
            json!({ "tracks": [track("embedded", false, true, verified(0))] }),
        );
        assert_eq!(b.pass(NIGHT).await.prepared, 1);
        assert_eq!(b.pass(NIGHT).await.prepared, 0);
        std::fs::write(b.dir.path().join("film.en.srt"), b"1").unwrap();
        assert_eq!(b.pass(NIGHT).await.prepared, 1);
        sqlx::query("UPDATE media_files SET mtime = 'm2' WHERE id = ?")
            .bind(id)
            .execute(&b.db.pool)
            .await
            .unwrap();
        assert_eq!(b.pass(NIGHT).await.prepared, 1);
    }

    #[tokio::test]
    async fn a_bad_file_is_recorded_and_a_busy_transcoder_is_not() {
        let b = bench().await;
        let bad = b.movie("bad.mkv", json!([])).await;
        b.mock.answer("bad.mkv", 422, json!({}));
        let report = b.pass(NIGHT).await;
        assert_eq!((report.errors, report.stopped), (1, None));
        assert_eq!(b.generation(bad).await.as_deref(), Some("failed"));

        let busy = b.movie("busy.mkv", json!([])).await;
        b.mock
            .answer("busy.mkv", 503, json!({ "error": "subprep_busy" }));
        let report = b.pass(NIGHT).await;
        assert_eq!(report.stopped.as_deref(), Some("status 503"));
        assert_eq!(b.generation(busy).await, None, "asked again next pass");
    }

    #[tokio::test]
    async fn a_transcoder_that_keeps_failing_does_not_write_off_the_library() {
        let b = bench().await;
        let mut ids = Vec::new();
        for n in 0..5 {
            let name = format!("m{n}.mkv");
            ids.push(b.movie(&name, json!([])).await);
            b.mock.answer(&name, 500, json!({}));
        }
        let report = b.pass(NIGHT).await;
        assert_eq!(b.mock.take_asked().len(), 3);
        assert_eq!(report.stopped.as_deref(), Some("3 failures in a row"));
        let mut left = Vec::new();
        for id in ids {
            left.push(b.generation(id).await);
        }
        let retry = Some("retry".to_string());
        assert_eq!(left, [None, None, retry.clone(), retry.clone(), retry]);
        // The next night starts with the files that have not failed.
        b.pass(NIGHT).await;
        assert_eq!(
            b.mock.take_asked()[..2],
            [("m1.mkv".into(), false), ("m0.mkv".into(), false)]
        );
    }

    #[tokio::test]
    async fn a_file_that_kills_the_transcoder_goes_last_and_is_given_up_in_the_end() {
        let b = bench().await;
        let good = b.movie("good.mkv", json!([])).await;
        let deadly = b.movie("deadly.mkv", json!([])).await;
        b.mock.answer("deadly.mkv", 0, json!({}));
        b.mock.answer(
            "good.mkv",
            200,
            json!({ "tracks": [track("embedded", false, true, verified(0))] }),
        );
        let first = b.pass(NIGHT).await;
        assert_eq!(
            (first.errors, first.prepared),
            (1, 1),
            "the next file still gets its turn"
        );
        assert_eq!(b.generation(good).await.as_deref(), Some("none"));
        for _ in 1..MAX_ATTEMPTS {
            assert_eq!(b.generation(deadly).await.as_deref(), Some("retry"));
            b.pass(NIGHT).await;
        }
        assert_eq!(b.generation(deadly).await.as_deref(), Some("failed"));
        b.mock.take_asked();
        b.pass(NIGHT).await;
        assert!(b.mock.take_asked().is_empty());
    }

    #[tokio::test]
    async fn an_interrupted_transcription_is_continued_and_keeps_the_other_tracks() {
        let b = bench().await;
        let id = b.movie("film.mkv", json!([])).await;
        let forced = track("embedded", true, true, verified(0));
        b.mock
            .answer("film.mkv", 200, json!({ "tracks": [forced] }));
        b.mock.answer(
            "film.mkv",
            200,
            json!({ "tracks": [forced], "generation": "interrupted" }),
        );
        b.mock.answer("film.mkv", 500, json!({}));
        b.mock.answer(
            "film.mkv",
            200,
            json!({ "tracks": [forced, track("generated", false, true, verified(0))],
                    "generation": "done" }),
        );
        for _ in 0..2 {
            b.pass(NIGHT).await;
            assert_eq!(b.generation(id).await.as_deref(), Some("pending"));
            assert_eq!(
                coverage(&b.db).await.unwrap().offered_by_source["embedded"],
                1
            );
        }
        assert_eq!(b.pass(NIGHT).await.generated, 1);
        assert_eq!(b.generation(id).await.as_deref(), Some("done"));
    }

    #[tokio::test]
    async fn a_missing_track_worth_another_try_is_asked_for_again() {
        let b = bench().await;
        let id = b.movie("disc.mkv", json!([])).await;
        let text = track("embedded", false, true, verified(0));
        b.mock.answer(
            "disc.mkv",
            200,
            json!({ "tracks": [text], "retry": "disk full" }),
        );
        b.mock.answer(
            "disc.mkv",
            200,
            json!({ "tracks": [text, track("ocr", false, true, verified(0))] }),
        );
        b.pass(NIGHT).await;
        assert_eq!(b.generation(id).await.as_deref(), Some("retry"));
        b.pass(NIGHT).await;
        assert_eq!(b.generation(id).await.as_deref(), Some("none"));
    }

    #[tokio::test]
    async fn tracks_the_transcoder_lost_are_prepared_again() {
        let b = bench().await;
        b.movie("film.mkv", json!([])).await;
        b.mock.answer(
            "film.mkv",
            200,
            json!({ "tracks": [track("ocr", false, true, verified(0))] }),
        );
        assert_eq!(b.pass(NIGHT).await.prepared, 1);
        assert_eq!(b.pass(NIGHT).await.prepared, 0);
        b.mock.lost.lock().unwrap().insert("film.mkv".into());
        assert_eq!(b.pass(NIGHT).await.prepared, 1);
    }

    #[tokio::test]
    async fn coverage_starts_from_the_probe_alone() {
        let b = bench().await;
        let sub = |codec: &str| json!({ "index": 2, "codec": codec });
        b.movie("text.mkv", json!([sub("subrip"), sub("hdmv_pgs_subtitle")]))
            .await;
        b.movie("image.mkv", json!([sub("hdmv_pgs_subtitle")]))
            .await;
        b.movie("dvd.mkv", json!([sub("dvd_subtitle")])).await;
        b.movie("none.mkv", json!([])).await;
        let c = coverage(&b.db).await.unwrap();
        assert_eq!(
            (c.files, c.text_track, c.image_only, c.no_track),
            (4, 1, 2, 1)
        );
        assert_eq!((c.prepared, c.offset_ms_median), (0, None));
    }

    #[tokio::test]
    async fn scheduled_pass_finishes_current_file_and_stops_between_files_on_off_or_change() {
        let b = bench().await;
        let first_id = b.movie("first.mkv", json!([])).await;
        let second_id = b.movie("second.mkv", json!([])).await;
        let full = json!({ "tracks": [track("embedded", false, true, verified(0))] });
        b.mock.answer("first.mkv", 200, full.clone());
        b.mock.answer("second.mkv", 200, full);

        let initial_window = Window::parse_strict("23:17-06:01").unwrap();
        let changed_window = Window::parse_strict("01:00-05:00").unwrap();
        let inside = NaiveTime::from_hms_opt(23, 30, 0).unwrap();
        let scanning = AtomicBool::new(false);

        // Turn schedule off while the first candidate (second.mkv, newest id) is in flight.
        schedule::save_setting(
            &b.db,
            schedule::ScheduleSetting::Window {
                window: initial_window,
            },
        )
        .await
        .unwrap();
        let (asked_rx, resume_tx) = b.mock.arm_gate();
        let pass_fut = run_pass_checked(
            &b.db,
            &b.transcoder,
            &scanning,
            Instant::now() + NIGHT,
            Duration::from_millis(1),
            || schedule::check_pass_schedule(&b.db, initial_window, None, inside),
        );
        let flip_fut = async {
            assert_eq!(asked_rx.await.unwrap(), "second.mkv");
            schedule::save_setting(&b.db, schedule::ScheduleSetting::Off {})
                .await
                .unwrap();
            let _ = resume_tx.send(());
        };
        let (report, ()) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(pass_fut, flip_fut)
        })
        .await
        .expect("off-mid-pass must settle");
        assert_eq!(report.prepared, 1);
        assert_eq!(report.stopped.as_deref(), Some("schedule disabled"));
        assert_eq!(b.mock.take_asked(), vec![("second.mkv".into(), false)]);
        assert_eq!(b.generation(second_id).await.as_deref(), Some("none"));
        assert_eq!(b.generation(first_id).await, None);

        // Change window while next file is in flight.
        let third_id = b.movie("third.mkv", json!([])).await;
        b.mock.answer(
            "third.mkv",
            200,
            json!({ "tracks": [track("embedded", false, true, verified(0))] }),
        );
        schedule::save_setting(
            &b.db,
            schedule::ScheduleSetting::Window {
                window: initial_window,
            },
        )
        .await
        .unwrap();
        let (asked_rx, resume_tx) = b.mock.arm_gate();
        let pass_fut = run_pass_checked(
            &b.db,
            &b.transcoder,
            &scanning,
            Instant::now() + NIGHT,
            Duration::from_millis(1),
            || schedule::check_pass_schedule(&b.db, initial_window, None, inside),
        );
        let change_fut = async {
            assert_eq!(asked_rx.await.unwrap(), "third.mkv");
            schedule::save_setting(
                &b.db,
                schedule::ScheduleSetting::Window {
                    window: changed_window,
                },
            )
            .await
            .unwrap();
            let _ = resume_tx.send(());
        };
        let (report, ()) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(pass_fut, change_fut)
        })
        .await
        .expect("change-mid-pass must settle");
        assert_eq!(report.prepared, 1);
        assert_eq!(report.stopped.as_deref(), Some("schedule changed"));
        assert_eq!(b.mock.take_asked(), vec![("third.mkv".into(), false)]);
        assert_eq!(b.generation(third_id).await.as_deref(), Some("none"));
        assert_eq!(b.generation(first_id).await, None);
    }

    #[tokio::test]
    async fn scheduled_pass_exits_scanning_pause_when_disabled() {
        let b = bench().await;
        b.movie("paused.mkv", json!([])).await;
        b.mock.answer("paused.mkv", 200, json!({ "tracks": [] }));

        let window = Window::parse_strict("23:17-06:01").unwrap();
        let inside = NaiveTime::from_hms_opt(23, 30, 0).unwrap();
        schedule::save_setting(&b.db, schedule::ScheduleSetting::Window { window })
            .await
            .unwrap();

        let scanning = AtomicBool::new(true);
        let checks = std::sync::atomic::AtomicUsize::new(0);
        let (db, checks_ref) = (&b.db, &checks);
        let report = tokio::time::timeout(
            Duration::from_secs(2),
            run_pass_checked(
                db,
                &b.transcoder,
                &scanning,
                Instant::now() + NIGHT,
                Duration::from_millis(1),
                move || async move {
                    if checks_ref.fetch_add(1, Ordering::SeqCst) == 3 {
                        schedule::save_setting(db, schedule::ScheduleSetting::Off {})
                            .await
                            .unwrap();
                    }
                    schedule::check_pass_schedule(db, window, None, inside).await
                },
            ),
        )
        .await
        .expect("scanning pause must exit once schedule is turned off");
        assert!(checks.load(Ordering::SeqCst) >= 4);
        assert_eq!(report.stopped.as_deref(), Some("schedule disabled"));
        assert!(b.mock.take_asked().is_empty());
    }
}
