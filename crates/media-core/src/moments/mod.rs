//! "Find a moment", the dialogue half: a member types a line they remember and
//! playback starts at that second.
//!
//! The lines come from subtitles that already exist as text ([`tracks`]): files
//! beside the video, ones downloaded earlier, and embedded SRT, ASS, mov_text
//! and WebVTT tracks. Nothing listens to audio and nothing reads bitmap
//! subtitles; a file with neither text track nor subtitle file is counted as
//! `no_text`. They are kept in `moments.db` beside `media.db` ([`store`]) and
//! searched by [`search`].
//!
//! Cost: media-core only parses text. An embedded track is copied out by the
//! transcoder, which owns ffmpeg (`POST /api/transcode/subtext`); that decodes
//! nothing, but it reads the whole file, so the disk is what it costs. Hence
//! the manners of [`run_pass`]: one file at a time, resting as long as the
//! last one took, and waiting while a scan runs, a film is being streamed from
//! here, or the transcoder says something is being transcoded or the box is
//! busy (Plex included, by the load it makes).
//!
//! Off unless `MOMENTS_ENABLED=1`.

pub mod search;
pub mod store;
pub mod text;
pub mod tracks;
pub mod words;

use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use self::search::Fidelity;
use self::store::{Indexed, Store};
use self::text::Line;
use self::tracks::{Source, Track};
use crate::AppState;
use crate::models::{AudioTrack, SubtitleTrack};

/// Version of the whole recipe (track choice, cleaning, keys). Bumping it
/// indexes every file again.
pub const RULE: i64 = 1;
/// Wait after boot before the first pass, after the other background passes.
pub const BOOT_DELAY: Duration = Duration::from_secs(360);
/// Pause between two passes over the library.
pub const IDLE: Duration = Duration::from_secs(3600);
/// Files between two looks at what is pending, so that a new import does not
/// wait for the backlog.
const BATCH: usize = 50;
/// Embedded tracks copied out in one read of the file.
const EMBEDDED_TRIES: usize = 3;
/// A track with fewer lines than this per minute is not the whole dialogue
/// (an unlabelled forced track): the next one is tried.
const THIN_LINES_PER_MINUTE: f64 = 0.5;
/// The longest rest after one file.
const MAX_REST: Duration = Duration::from_secs(5 * 60);
/// One read of a very large file on a slow disk.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(20 * 60);
/// Playback starts this much before the line.
pub const LEAD_IN_MS: u32 = 2_000;
/// Moments of one film or episode in an answer.
const PER_FILE: usize = 3;

/// `<db dir>/moments.db`, opened when the feature is on. A file that cannot be
/// opened turns the feature off, never the library.
pub async fn open(config: &crate::config::Config) -> Option<Store> {
    if !config.moments_enabled {
        return None;
    }
    let path = Path::new(&config.db_path).with_file_name("moments.db");
    match Store::open(&path.to_string_lossy()).await {
        Ok(store) => Some(store),
        Err(e) => {
            tracing::error!(error = %e, path = %path.display(), "moments: cannot open the index; feature off");
            None
        }
    }
}

// --- the answer ------------------------------------------------------------------------

/// A line in a title of the library.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Moment {
    /// `movie` or `episode`, with `id` its media-core id.
    pub kind: &'static str,
    pub id: i64,
    /// The film, or the show.
    pub title: String,
    pub year: Option<i64>,
    pub season: Option<i64>,
    pub episode: Option<i64>,
    pub episode_title: Option<String>,
    pub line: String,
    /// Where playback starts: shortly before the line.
    pub start_secs: u32,
    pub fidelity: Fidelity,
}

/// The best moments for a remembered line, best first. Only titles still in
/// the library: the index may lag behind it.
pub async fn find(
    state: &AppState,
    store: &Store,
    query: &str,
    limit: usize,
) -> Result<Vec<Moment>, sqlx::Error> {
    // Room for titles that are gone and for one that has the line many times.
    let hits = store.search(query, limit * 2).await?;
    let mut titles: HashMap<i64, Option<Moment>> = HashMap::new();
    let mut shown: HashMap<i64, usize> = HashMap::new();
    let mut out = Vec::new();
    for hit in hits {
        if out.len() == limit {
            break;
        }
        let title = match titles.entry(hit.file_id) {
            Entry::Occupied(known) => known.into_mut(),
            Entry::Vacant(new) => new.insert(title_of(state, hit.file_id).await?),
        };
        let Some(title) = title else { continue };
        let n = shown.entry(hit.file_id).or_default();
        *n += 1;
        if *n <= PER_FILE {
            out.push(Moment {
                line: hit.text,
                start_secs: hit.start_ms.saturating_sub(LEAD_IN_MS) / 1000,
                fidelity: hit.fidelity,
                ..title.clone()
            });
        }
    }
    Ok(out)
}

/// `(id, title, year, season, episode, episode title)`.
type TitleRow = (
    i64,
    String,
    Option<i64>,
    Option<i64>,
    Option<i64>,
    Option<String>,
);

async fn title_of(state: &AppState, file_id: i64) -> Result<Option<Moment>, sqlx::Error> {
    let episode: Option<TitleRow> = sqlx::query_as(
        "SELECT e.id, s.title, s.year, e.season, e.episode, e.title FROM episodes e \
         JOIN shows s ON s.id = e.show_id WHERE e.file_id = ? \
         ORDER BY e.season, e.episode LIMIT 1",
    )
    .bind(file_id)
    .fetch_optional(&state.db.pool)
    .await?;
    let (kind, row) = match episode {
        Some(row) => ("episode", Some(row)),
        None => (
            "movie",
            sqlx::query_as(
                "SELECT id, title, year, NULL, NULL, NULL FROM movies WHERE file_id = ? LIMIT 1",
            )
            .bind(file_id)
            .fetch_optional(&state.db.pool)
            .await?,
        ),
    };
    Ok(
        row.map(|(id, title, year, season, episode, episode_title)| Moment {
            kind,
            id,
            title,
            year,
            season,
            episode,
            episode_title,
            line: String::new(),
            start_secs: 0,
            fidelity: Fidelity::Guess,
        }),
    )
}

// --- the transcoder's part ---------------------------------------------------------------

/// `POST /api/transcode/subtext`: the text of some subtitle streams.
#[derive(Debug, Serialize, Deserialize)]
pub struct SubtextRequest {
    pub path: String,
    /// Absolute stream indexes.
    pub streams: Vec<i64>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct SubtextReply {
    /// One per stream asked for: SRT or ASS, or null when it gave none.
    pub texts: Vec<Option<String>>,
}

/// The 503s that mean "not now": the pass waits and asks again.
pub const NOT_NOW: &[&str] = &["transcoding", "box_busy", "subtext_busy"];

#[derive(Debug, PartialEq, Eq)]
enum NoText {
    /// Something more important is running: what.
    Later(String),
    /// The transcoder is away: end the pass.
    Down(String),
    /// About this file.
    Failed(String),
}

struct Transcoder {
    url: String,
    secret: Option<String>,
    server_id: String,
    http: emerald_fetch::InternalFetcher,
}

impl Transcoder {
    fn from_config(config: &crate::config::Config) -> Option<Self> {
        let url = config.transcoder_url.as_deref()?.trim_end_matches('/');
        Some(Transcoder {
            url: format!("{url}/api/transcode/subtext"),
            secret: config.internal_principal_secret.clone(),
            server_id: config.server_id.clone(),
            http: emerald_fetch::InternalFetcher::builder()
                .origin(url)
                .timeout(REQUEST_TIMEOUT)
                // Never take the principal to wherever a redirect points.
                .no_redirects()
                .build()
                .expect("HTTP client (TLS init)"),
        })
    }

    async fn texts(&self, path: &str, streams: Vec<i64>) -> Result<Vec<Option<String>>, NoText> {
        let mut request = self.http.post(&self.url).json(&SubtextRequest {
            path: path.into(),
            streams,
        });
        if let Some(secret) = &self.secret {
            request = request.bearer_auth(crate::lang_gate::service_bearer(
                secret,
                &self.server_id,
                "service:media-core-moments",
            ));
        }
        let response = request
            .send()
            .await
            .map_err(|e| NoText::Down(e.without_url().to_string()))?;
        let status = response.status().as_u16();
        if status == 200 {
            return response
                .json::<SubtextReply>()
                .await
                .map(|r| r.texts)
                .map_err(|e| NoText::Down(format!("unreadable reply: {}", e.without_url())));
        }
        let body: Value = response.json().await.unwrap_or(Value::Null);
        let error = body["error"].as_str().unwrap_or_default();
        Err(match status {
            503 if NOT_NOW.contains(&error) => NoText::Later(error.into()),
            403 | 422 => NoText::Failed(format!("transcoder_{status}")),
            _ => NoText::Down(format!("status {status} {error}")),
        })
    }
}

// --- the pass ----------------------------------------------------------------------------

/// Knobs for [`run_pass`]; tests shrink the waits to zero.
#[derive(Debug, Clone, Copy)]
pub struct Pacing {
    /// Least rest after a file; after a longer read, as long as it took.
    pub rest: Duration,
    /// How often a waiting pass looks whether it may go on.
    pub poll: Duration,
}

impl Default for Pacing {
    fn default() -> Self {
        Pacing {
            rest: Duration::from_millis(500),
            poll: Duration::from_secs(30),
        }
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct PassReport {
    pub indexed: u64,
    pub no_text: u64,
    pub errors: u64,
    pub removed: u64,
    /// Why the pass ended early.
    pub stopped: Option<String>,
}

/// A movie or episode file of the library.
#[derive(Debug, Clone, sqlx::FromRow)]
struct LibraryFile {
    id: i64,
    path: String,
    size_bytes: i64,
    mtime: String,
    /// `movie_7,episode_9`: whose saved subtitles are this file's.
    refs: String,
}

/// Most watched titles first (a line is remembered from something seen), then
/// the newest.
const LIBRARY: &str = "WITH seen AS ( \
       SELECT m.file_id AS file_id, COUNT(*) AS n FROM media_watch_state w \
       JOIN movies m ON w.media_kind = 'movie' AND m.id = w.media_id GROUP BY m.file_id \
       UNION ALL \
       SELECT e.file_id, s.n FROM episodes e JOIN ( \
         SELECT e2.show_id AS show_id, COUNT(*) AS n FROM media_watch_state w \
         JOIN episodes e2 ON w.media_kind = 'episode' AND e2.id = w.media_id \
         GROUP BY e2.show_id) s ON s.show_id = e.show_id), \
     titles AS (SELECT file_id, 'movie_' || id AS ref FROM movies \
       UNION ALL SELECT file_id, 'episode_' || id FROM episodes) \
     SELECT mf.id, mf.path, mf.size_bytes, mf.mtime, t.refs \
     FROM (SELECT file_id, group_concat(ref) AS refs FROM titles GROUP BY file_id) t \
     JOIN media_files mf ON mf.id = t.file_id \
     LEFT JOIN (SELECT file_id, MAX(n) AS n FROM seen GROUP BY file_id) s ON s.file_id = mf.id \
     ORDER BY COALESCE(s.n, 0) DESC, mf.id DESC";

/// `(rule, size_bytes, mtime, sidecars)` of an indexed file.
type Known = (i64, i64, String, String);

async fn known(store: &Store) -> Result<HashMap<i64, Known>, sqlx::Error> {
    let rows: Vec<(i64, i64, i64, String, String)> =
        sqlx::query_as("SELECT file_id, rule, size_bytes, mtime, sidecars FROM files")
            .fetch_all(&store.pool)
            .await?;
    Ok(rows
        .into_iter()
        .map(|(id, rule, size, mtime, sidecars)| (id, (rule, size, mtime, sidecars)))
        .collect())
}

fn current(f: &LibraryFile, known: &Known) -> bool {
    known.0 == RULE && known.1 == f.size_bytes && known.2 == f.mtime
}

/// `(library files, of those not indexed as they are now)`, for the admin
/// read. A changed subtitle file shows only once a pass has seen it.
pub async fn progress(state: &AppState, store: &Store) -> Result<(usize, usize), sqlx::Error> {
    let files: Vec<LibraryFile> = sqlx::query_as(LIBRARY).fetch_all(&state.db.pool).await?;
    let known = known(store).await?;
    let pending = files
        .iter()
        .filter(|f| !known.get(&f.id).is_some_and(|k| current(f, k)))
        .count();
    Ok((files.len(), pending))
}

/// The subtitle files near the library's videos, each folder read once.
struct Nearby {
    folders: HashMap<PathBuf, (Vec<String>, Vec<PathBuf>)>,
    /// `movie_7` -> its downloaded and transcribed files.
    saved: HashMap<String, Vec<PathBuf>>,
}

impl Nearby {
    fn new(subtitles_dir: &Path) -> Self {
        let mut saved: HashMap<String, Vec<PathBuf>> = HashMap::new();
        for path in list(subtitles_dir) {
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            let mut parts = name.splitn(3, '_');
            if let (Some(kind), Some(id), Some(_)) = (parts.next(), parts.next(), parts.next()) {
                saved
                    .entry(format!("{kind}_{id}"))
                    .or_default()
                    .push(path.clone());
            }
        }
        Nearby {
            folders: HashMap::new(),
            saved,
        }
    }

    /// `(beside with the rest of their names, saved)` for one video.
    fn of(&mut self, f: &LibraryFile) -> (Vec<(PathBuf, String)>, Vec<PathBuf>) {
        let video = Path::new(&f.path);
        let dir = video.parent().unwrap_or(Path::new("")).to_path_buf();
        let (names, subs) = self.folders.entry(dir).or_insert_with_key(|dir| {
            let mut names = Vec::new();
            let mut subs = Vec::new();
            for path in list(dir) {
                let name = path.file_name().unwrap_or_default().to_string_lossy();
                if matches!(name.to_lowercase().as_str(), "subs" | "subtitles") {
                    for p in list(&path) {
                        if p.is_dir() {
                            subs.extend(list(&p));
                        } else {
                            subs.push(p);
                        }
                    }
                } else {
                    names.push(name.into_owned());
                }
            }
            subs.retain(|p| tracks::is_subtitle_file(&p.to_string_lossy()));
            (names, subs)
        });
        let videos = names
            .iter()
            .filter(|n| crate::scanner::is_video_file(n))
            .count();
        let saved = f
            .refs
            .split(',')
            .filter_map(|r| self.saved.get(r))
            .flatten()
            .cloned()
            .collect();
        (tracks::beside(video, names, subs, videos == 1), saved)
    }

    /// Changes when any of the file's subtitle files does; empty without any.
    fn fingerprint(&mut self, f: &LibraryFile) -> String {
        let (beside, mut paths) = self.of(f);
        paths.extend(beside.into_iter().map(|b| b.0));
        if paths.is_empty() {
            return String::new();
        }
        paths.sort();
        let mut hash = Sha256::new();
        for p in paths {
            let meta = std::fs::metadata(&p).ok();
            let when = meta.as_ref().and_then(|m| m.modified().ok());
            hash.update(format!("{p:?} {:?} {when:?}\n", meta.map(|m| m.len())));
        }
        hash.finalize()[..8]
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }
}

/// A folder's entries by name; none when it cannot be read.
fn list(dir: &Path) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .collect();
    out.sort();
    out
}

/// One pass: forget files that left the library, then index every file that
/// is new, changed, or has a changed subtitle file, one at a time. Each file is
/// one transaction, so a restart carries on where it stopped.
pub async fn run_pass(state: &AppState, store: &Store, pacing: Pacing) -> PassReport {
    let mut report = PassReport::default();
    if let Err(e) = pass(state, store, pacing, &mut report).await {
        tracing::warn!(error = %e, "moments: pass ended by a database error");
        report.stopped = Some("database".into());
    }
    report
}

async fn pass(
    state: &AppState,
    store: &Store,
    pacing: Pacing,
    report: &mut PassReport,
) -> Result<(), sqlx::Error> {
    let transcoder = Transcoder::from_config(&state.config);
    let started = Instant::now();
    // Looked at in this pass, whatever came of it.
    let mut done: HashSet<i64> = HashSet::new();
    // Indexed ones whose subtitle files changed: found once per pass, since
    // it means reading every folder of the library.
    let mut resubtitled: Option<HashSet<i64>> = None;
    loop {
        let files: Vec<LibraryFile> = sqlx::query_as(LIBRARY).fetch_all(&state.db.pool).await?;
        let known = known(store).await?;
        let here: HashSet<i64> = files.iter().map(|f| f.id).collect();
        for id in known.keys().filter(|id| !here.contains(id)) {
            store.remove(*id).await?;
            report.removed += 1;
        }
        let resubtitled = match &resubtitled {
            Some(set) => set,
            None => {
                let indexed: Vec<(LibraryFile, String)> = files
                    .iter()
                    .filter_map(|f| Some((f.clone(), known.get(&f.id)?.3.clone())))
                    .collect();
                let dir = state.config.subtitles_dir.clone();
                resubtitled.insert(
                    tokio::task::spawn_blocking(move || {
                        let mut nearby = Nearby::new(&dir);
                        indexed
                            .iter()
                            .filter(|(f, was)| nearby.fingerprint(f) != *was)
                            .map(|(f, _)| f.id)
                            .collect()
                    })
                    .await
                    .unwrap_or_default(),
                )
            }
        };
        let batch: Vec<LibraryFile> = files
            .into_iter()
            .filter(|f| !done.contains(&f.id))
            .filter(|f| {
                resubtitled.contains(&f.id) || !known.get(&f.id).is_some_and(|k| current(f, k))
            })
            .take(BATCH)
            .collect();
        if batch.is_empty() {
            break;
        }
        for file in batch {
            done.insert(file.id);
            while state.scanning.load(Ordering::SeqCst) {
                tokio::time::sleep(pacing.poll).await;
            }
            // Missing or resized: the scanner's to notice first.
            match tokio::fs::metadata(&file.path).await {
                Ok(m) if m.len() as i64 == file.size_bytes => {}
                _ => continue,
            }
            let began = Instant::now();
            let (indexed, lines) = match index_file(state, transcoder.as_ref(), &file, pacing)
                .await?
            {
                Ok(done) => done,
                Err(reason) => {
                    tracing::info!(reason = %reason, "moments: transcoder did not answer; pass stopped");
                    report.stopped = Some(reason);
                    return Ok(());
                }
            };
            store.put(&indexed, &lines).await?;
            match indexed.status {
                "ok" => report.indexed += 1,
                "no_text" => report.no_text += 1,
                _ => {
                    report.errors += 1;
                    tracing::debug!(file_id = file.id, error = ?indexed.error, "moments: not indexed");
                }
            }
            tokio::time::sleep(pacing.rest.max(began.elapsed().min(MAX_REST))).await;
        }
        tracing::info!(
            indexed = report.indexed,
            no_text = report.no_text,
            errors = report.errors,
            elapsed_secs = started.elapsed().as_secs(),
            "moments: pass progress"
        );
    }
    if *report != PassReport::default() {
        tracing::info!(?report, "moments: pass complete");
    }
    Ok(())
}

/// The lines of one file and where they came from; `Err` when the transcoder
/// is away.
async fn index_file(
    state: &AppState,
    transcoder: Option<&Transcoder>,
    file: &LibraryFile,
    pacing: Pacing,
) -> Result<Result<(Indexed, Vec<Line>), String>, sqlx::Error> {
    let (audio, subtitles, duration): (String, String, Option<i64>) = sqlx::query_as(
        "SELECT audio_tracks_json, subtitle_tracks_json, duration_secs FROM media_files WHERE id = ?",
    )
    .bind(file.id)
    .fetch_optional(&state.db.pool)
    .await?
    .unwrap_or_default();
    let audio: Vec<AudioTrack> = serde_json::from_str(&audio).unwrap_or_default();
    let embedded: Vec<SubtitleTrack> = serde_json::from_str(&subtitles).unwrap_or_default();
    let spoken = audio
        .first()
        .and_then(|a| a.language.as_deref())
        .and_then(crate::lang_gate::whisper_code);
    let dir = state.config.subtitles_dir.clone();
    let f = file.clone();
    let (sidecars, tracks) = tokio::task::spawn_blocking(move || {
        let mut nearby = Nearby::new(&dir);
        let (beside, saved) = nearby.of(&f);
        (
            nearby.fingerprint(&f),
            tracks::ranked(&embedded, &beside, &saved, spoken),
        )
    })
    .await
    .unwrap_or_default();

    let enough = (duration.unwrap_or(0) as f64 / 60.0 * THIN_LINES_PER_MINUTE).max(1.0) as usize;
    let mut best: Option<(&Track, Vec<Line>)> = None;
    let mut error = None;
    // Filled by the first embedded track that is tried.
    let mut copied: Option<HashMap<i64, String>> = None;
    for track in &tracks {
        let raw = match &track.source {
            Source::File(p) | Source::Saved(p) => read_subtitle(p).await,
            Source::Embedded(stream) => {
                let texts = match &copied {
                    Some(texts) => texts,
                    None => {
                        let streams: Vec<i64> = tracks
                            .iter()
                            .filter_map(|t| match t.source {
                                Source::Embedded(i) => Some(i),
                                _ => None,
                            })
                            .take(EMBEDDED_TRIES)
                            .collect();
                        let Some(transcoder) = transcoder else {
                            return Ok(Err("no MEDIA_TRANSCODER_URL".into()));
                        };
                        let mut waited = false;
                        let texts = loop {
                            wait_for_streams(state, pacing).await;
                            match transcoder.texts(&file.path, streams.clone()).await {
                                Err(NoText::Later(why)) => {
                                    if !waited {
                                        tracing::info!(why = %why, "moments: waiting");
                                        waited = true;
                                    }
                                    tokio::time::sleep(pacing.poll).await;
                                }
                                Err(NoText::Down(reason)) => return Ok(Err(reason)),
                                Err(NoText::Failed(e)) => {
                                    error = Some(e);
                                    break vec![];
                                }
                                Ok(texts) => break texts,
                            }
                        };
                        copied.insert(
                            streams
                                .into_iter()
                                .zip(texts)
                                .filter_map(|(s, t)| Some((s, t?)))
                                .collect(),
                        )
                    }
                };
                texts.get(stream).cloned()
            }
        };
        let Some(raw) = raw else {
            error.get_or_insert_with(|| "unreadable".to_string());
            continue;
        };
        let lines = tokio::task::spawn_blocking(move || text::parse(&raw))
            .await
            .unwrap_or_default();
        let full = lines.len() >= enough;
        if best.as_ref().is_none_or(|(_, b)| lines.len() > b.len()) && !lines.is_empty() {
            best = Some((track, lines));
        }
        if full {
            break;
        }
    }
    let mut indexed = Indexed {
        file_id: file.id,
        size_bytes: file.size_bytes,
        mtime: file.mtime.clone(),
        sidecars,
        status: if error.is_some() { "error" } else { "no_text" },
        error,
        ..Indexed::default()
    };
    let Some((track, lines)) = best else {
        return Ok(Ok((indexed, vec![])));
    };
    let name = |p: &Path| {
        p.file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned()
    };
    indexed.status = "ok";
    indexed.error = None;
    indexed.language = track.language.map(String::from);
    indexed.source = Some(match &track.source {
        Source::File(p) => format!("file:{}", name(p)),
        Source::Saved(p) => format!("saved:{}", name(p)),
        Source::Embedded(i) => format!("embedded:{i}"),
    });
    Ok(Ok((indexed, lines)))
}

/// Nothing reads the disk hard while a film is streamed off it from here.
async fn wait_for_streams(state: &AppState, pacing: Pacing) {
    let slots = crate::stream_concurrency_from_env();
    while state.stream_semaphore.available_permits() < slots {
        tokio::time::sleep(pacing.poll).await;
    }
}

/// `None` when missing, or too large to be subtitles.
async fn read_subtitle(path: &Path) -> Option<String> {
    let size = tokio::fs::metadata(path).await.ok()?.len();
    if size > crate::subtitles::MAX_SUBTITLE_BYTES as u64 {
        return None;
    }
    Some(text::decode(&tokio::fs::read(path).await.ok()?))
}

/// What the admin read shows: how far the index has got.
pub async fn status(state: &AppState, store: &Store) -> Result<Value, sqlx::Error> {
    let (files, pending) = progress(state, store).await?;
    let by_status: serde_json::Map<String, Value> = store
        .counts()
        .await?
        .into_iter()
        .map(|(status, files, lines)| (status, json!({ "files": files, "lines": lines })))
        .collect();
    Ok(json!({ "files": files, "pending": pending, "by_status": by_status }))
}

#[cfg(test)]
mod tests;
