//! Room correction: measuring sessions, their captures, and the profiles
//! solved from them (contract: crates/room-correction/README.md). Like the
//! household's collections, every signed-in member sees everything and only
//! the maker or an admin changes it.

use std::ffi::OsString;
use std::io::Cursor;
use std::path::{Path as FsPath, PathBuf};
use std::time::Duration;

use axum::body::Body;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use room_correction::{
    Capture, Curve, FilterMatrix, Layout, MIN_SPOTS, Measurement, Responses, SeatReport, Solution,
    analyze_capture, measure, period_seconds, read_mono, record_seconds, solve, write_period,
};
use serde::Serialize;

use super::*;
use crate::launch::{self, Tool};
use crate::models::preferred_audio_index;
use crate::room::{
    FirProbe, PlayableRoom, RoomMatrix, RoomWire, aac_kbps, client_fits, track_fits,
};

/// Largest recording accepted. The longest programme asks for about 60 s of
/// 48 kHz mono float32 (11.5 MB); this is two minutes of it.
pub const CAPTURE_BODY_LIMIT: usize = 24 * 1024 * 1024;
/// How long a session, its captures and the encoded programmes live.
const SESSION_TTL_SECS: i64 = 24 * 60 * 60;
/// The programme is one period repeated for this long.
const PROGRAMME_SECS: u32 = 300;
const ENCODE_TIMEOUT: Duration = Duration::from_secs(300);
const MAX_SEAT_OR_SPOT: u32 = 64;
const MAX_NAME_CHARS: usize = 100;
/// The analysis works on a power of two of samples, so its memory jumps from
/// a quarter to half a gigabyte above this: 80 s, where a recording needs 60.
/// The container has 768 MB for everything.
const MAX_RECORDING_SAMPLES: usize = 80 * room_correction::SAMPLE_RATE as usize;
/// A phone that stops sending must not keep the others waiting.
const UPLOAD_TIMEOUT: Duration = Duration::from_secs(120);
/// A solve redesigns the correction once per spot, so its time grows with the
/// square of these. Eight seats of three.
const MAX_CAPTURES: i64 = 24;
/// Of the whole household: a capture is up to 1.4 MB and lives a day.
const MAX_LIVE_SESSIONS: i64 = 8;
/// A profile is up to 4 MB and lives until it is deleted.
const MAX_PROFILES: i64 = 32;

/// Held by whatever needs hundreds of megabytes or minutes of CPU: analysing
/// a recording (from before its body is read), a solve, encoding a programme.
/// One at a time, however many ask.
static HEAVY: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn is_admin(claims: &Option<InternalClaims>) -> bool {
    claims.as_ref().is_some_and(|c| c.role == "admin")
}

fn may_change(owner: &str, sub: &str, claims: &Option<InternalClaims>) -> AppResult<()> {
    if owner == sub || is_admin(claims) {
        Ok(())
    } else {
        Err(AppError::Forbidden(
            "only its maker or an admin can change it".into(),
        ))
    }
}

/// An id as the API writes it, a string. A malformed one names nothing.
fn parse_id(id: &str) -> AppResult<i64> {
    id.parse().map_err(|_| AppError::NotFound)
}

fn parse_layout(layout: &str) -> AppResult<Layout> {
    layout
        .parse()
        .map_err(|e: room_correction::UnknownLayout| AppError::BadRequest(e.to_string()))
}

fn oldest_live_session() -> i64 {
    chrono::Utc::now().timestamp() - SESSION_TTL_SECS
}

// ── Sessions ────────────────────────────────────────────────────────────

#[derive(sqlx::FromRow)]
struct SessionRow {
    id: i64,
    sub: String,
    name: String,
    layout: String,
    verify_profile: Option<i64>,
    captures_rev: i64,
    solved_profile: Option<i64>,
    solved_rev: Option<i64>,
}

const SESSION_COLUMNS: &str =
    "id, sub, name, layout, verify_profile, captures_rev, solved_profile, solved_rev";

impl SessionRow {
    fn to_json(&self) -> AppResult<Value> {
        let layout = parse_layout(&self.layout)?;
        Ok(json!({
            "id": self.id.to_string(),
            "name": self.name,
            "layout": layout,
            "period_seconds": period_seconds(layout),
            "record_seconds": record_seconds(layout),
            "signal_url": format!("/api/media/room/sessions/{}/signal.m4a", self.id),
            "verify_profile": self.verify_profile.map(|p| p.to_string()),
        }))
    }
}

async fn load_session(state: &AppState, id: i64) -> AppResult<SessionRow> {
    let sql =
        format!("SELECT {SESSION_COLUMNS} FROM room_sessions WHERE id = ? AND created_at > ?");
    sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(oldest_live_session())
        .fetch_optional(&state.db.pool)
        .await?
        .ok_or(AppError::NotFound)
}

pub(super) async fn list_room_sessions(
    State(state): State<AppState>,
    claims: Option<Extension<InternalClaims>>,
    Query(q): Query<WatchQuery>,
) -> AppResult<Json<Value>> {
    acting_sub(
        &claims.map(|Extension(c)| c),
        q.sub,
        &state.config.principal_mode,
    )?;
    let sql = format!(
        "SELECT {SESSION_COLUMNS} FROM room_sessions WHERE created_at > ? ORDER BY id DESC"
    );
    let rows: Vec<SessionRow> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(oldest_live_session())
        .fetch_all(&state.db.pool)
        .await?;
    let sessions = rows
        .iter()
        .map(SessionRow::to_json)
        .collect::<AppResult<Vec<_>>>()?;
    Ok(Json(json!({ "sessions": sessions })))
}

#[derive(Debug, Deserialize)]
pub struct SessionBody {
    name: String,
    layout: String,
    #[serde(default)]
    verify_profile: Option<String>,
}

pub(super) async fn create_room_session(
    State(state): State<AppState>,
    claims: Option<Extension<InternalClaims>>,
    Query(q): Query<WatchQuery>,
    Json(body): Json<SessionBody>,
) -> AppResult<Json<Value>> {
    let claims = claims.map(|Extension(c)| c);
    let sub = acting_sub(&claims, q.sub, &state.config.principal_mode)?;
    let name = body.name.trim();
    if name.is_empty() || name.chars().count() > MAX_NAME_CHARS {
        return Err(AppError::BadRequest(format!(
            "name must have 1 to {MAX_NAME_CHARS} characters"
        )));
    }
    let layout = parse_layout(&body.layout)?;
    let verify = match &body.verify_profile {
        None => None,
        Some(id) => {
            let profile = load_profile(&state, parse_id(id)?).await?;
            // Solving a verify session writes to the profile.
            may_change(&profile.sub, &sub, &claims)?;
            if profile.layout != layout.as_str() {
                return Err(AppError::BadRequest(
                    "the profile was made for another layout".into(),
                ));
            }
            Some(profile.id)
        }
    };
    purge_expired(&state).await?;
    let (sessions, profiles): (i64, i64) = sqlx::query_as(
        "SELECT (SELECT COUNT(*) FROM room_sessions), (SELECT COUNT(*) FROM room_profiles)",
    )
    .fetch_one(&state.db.pool)
    .await?;
    if sessions >= MAX_LIVE_SESSIONS {
        return Err(AppError::BadRequest(format!(
            "{MAX_LIVE_SESSIONS} rooms are being measured; delete one first"
        )));
    }
    if verify.is_none() && profiles >= MAX_PROFILES {
        return Err(AppError::BadRequest(format!(
            "{MAX_PROFILES} profiles are kept; delete one first"
        )));
    }
    let id = sqlx::query(
        "INSERT INTO room_sessions (sub, name, layout, created_at, verify_profile) \
         VALUES (?, ?, ?, ?, ?)",
    )
    .bind(&sub)
    .bind(name)
    .bind(layout.as_str())
    .bind(chrono::Utc::now().timestamp())
    .bind(verify)
    .execute(&state.db.pool)
    .await?
    .last_insert_rowid();
    let session = load_session(&state, id).await?;
    // Encoding takes longer than a player waits for its first bytes, so start
    // now. Not in unit tests, which share one data directory.
    if !cfg!(test) {
        let (state, verify) = (state.clone(), session.verify_profile);
        tokio::spawn(async move {
            if let Err(e) = session_programme(&state, layout, verify).await {
                tracing::warn!(error = %e, "test programme not ready ahead of time");
            }
        });
    }
    Ok(Json(session.to_json()?))
}

pub(super) async fn delete_room_session(
    State(state): State<AppState>,
    claims: Option<Extension<InternalClaims>>,
    Path(id): Path<String>,
    Query(q): Query<WatchQuery>,
) -> AppResult<StatusCode> {
    let claims = claims.map(|Extension(c)| c);
    let sub = acting_sub(&claims, q.sub, &state.config.principal_mode)?;
    let session = load_session(&state, parse_id(&id)?).await?;
    may_change(&session.sub, &sub, &claims)?;
    sqlx::query("DELETE FROM room_sessions WHERE id = ?")
        .bind(session.id)
        .execute(&state.db.pool)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Delete sessions past their day (captures go with them) and the encoded
/// programmes nobody has asked to encode for as long.
pub(crate) async fn purge_expired(state: &AppState) -> AppResult<()> {
    sqlx::query("DELETE FROM room_sessions WHERE created_at <= ?")
        .bind(oldest_live_session())
        .execute(&state.db.pool)
        .await?;
    let ttl = Duration::from_secs(SESSION_TTL_SECS as u64);
    remove_programmes(&state.config.room_dir, |age| age > ttl).await;
    Ok(())
}

/// At boot: every encoded programme goes, since this build's test signal may
/// differ from the one that wrote it.
pub(crate) async fn clear_programmes(state: &AppState) {
    remove_programmes(&state.config.room_dir, |_| true).await;
}

async fn remove_programmes(dir: &FsPath, old: impl Fn(Duration) -> bool) {
    let Ok(mut entries) = tokio::fs::read_dir(dir).await else {
        return; // not created until the first programme
    };
    while let Ok(Some(entry)) = entries.next_entry().await {
        let age = match entry.metadata().await.and_then(|m| m.modified()) {
            Ok(at) => at.elapsed().unwrap_or_default(),
            Err(_) => continue,
        };
        if entry
            .file_name()
            .to_string_lossy()
            .starts_with(PROGRAMME_PREFIX)
            && old(age)
            && let Err(e) = tokio::fs::remove_file(entry.path()).await
        {
            tracing::warn!(error = %e, "could not remove an old test programme");
        }
    }
}

// ── The test programme ──────────────────────────────────────────────────

const FFMPEG: &str = "ffmpeg";
const PROGRAMME_PREFIX: &str = "programme_";

pub(super) async fn room_signal(
    State(state): State<AppState>,
    claims: Option<Extension<InternalClaims>>,
    Path(id): Path<String>,
    Query(q): Query<WatchQuery>,
    req: Request,
) -> AppResult<axum::response::Response> {
    acting_sub(
        &claims.map(|Extension(c)| c),
        q.sub,
        &state.config.principal_mode,
    )?;
    let session = load_session(&state, parse_id(&id)?).await?;
    let layout = parse_layout(&session.layout)?;
    let path = session_programme(&state, layout, session.verify_profile).await?;
    let mut resp = ServeFile::new(&path)
        .oneshot(req)
        .await
        .map_err(|e| AppError::Internal(format!("programme serve failed: {e}")))?
        .into_response();
    resp.headers_mut().insert(
        axum::http::header::CONTENT_TYPE,
        axum::http::HeaderValue::from_static("audio/mp4"),
    );
    Ok(resp)
}

async fn session_programme(
    state: &AppState,
    layout: Layout,
    verify_profile: Option<i64>,
) -> AppResult<PathBuf> {
    static FIR: std::sync::LazyLock<FirProbe> = std::sync::LazyLock::new(|| FirProbe::new(FFMPEG));
    let matrix = match verify_profile {
        Some(profile) => profile_matrix(state, profile).await?,
        None => None,
    };
    let room = match matrix {
        Some(matrix) => {
            let gain = FIR.gain().await.ok_or_else(|| {
                AppError::FeatureDisabled(
                    "this server's ffmpeg cannot apply room correction".into(),
                )
            })?;
            Some(PlayableRoom::new(matrix, gain))
        }
        None => None,
    };
    programme(FFMPEG, &state.config.room_dir, layout, room).await
}

/// The encoded programme for `layout`, through `matrix` when given, encoding
/// it on first use. Runs on its own task, so a client that gives up does not
/// throw the work away.
async fn programme(
    ffmpeg_bin: &'static str,
    dir: &FsPath,
    layout: Layout,
    matrix: Option<PlayableRoom>,
) -> AppResult<PathBuf> {
    let path = dir.join(match &matrix {
        None => format!("{PROGRAMME_PREFIX}{layout}.m4a"),
        Some(m) => format!("{PROGRAMME_PREFIX}{layout}_{}.m4a", m.digest()),
    });
    if tokio::fs::try_exists(&path).await.unwrap_or(false) {
        return Ok(path);
    }
    let dir = dir.to_path_buf();
    tokio::spawn(async move {
        let _slot = HEAVY.lock().await;
        if !tokio::fs::try_exists(&path).await.unwrap_or(false) {
            encode_programme(ffmpeg_bin, &dir, &path, layout, matrix).await?;
        }
        Ok(path)
    })
    .await
    .map_err(|e| AppError::Internal(format!("programme task: {e}")))?
}

/// ffmpeg's arguments for the test programme: `period` looped, through the
/// `impulses` file's filters when there are any, to `out`.
pub(crate) fn programme_args(
    layout: Layout,
    period: &FsPath,
    impulses: Option<(&FsPath, &PlayableRoom)>,
    out: &FsPath,
) -> Vec<OsString> {
    let mut args: Vec<OsString> = Vec::new();
    let mut push = |list: &[&str]| args.extend(list.iter().map(OsString::from));
    push(&["-nostdin", "-v", "error", "-y", "-stream_loop", "-1"]);
    push(&crate::local_input::LOCAL_INPUT);
    push(&["-i"]);
    args.push(launch::file_operand(period));
    // The WAV may name its channels otherwise; their order is what counts.
    let channels = layout.channels();
    let mut graph = format!(
        "[0:a:0]pan={}",
        match layout {
            Layout::Stereo => "stereo",
            Layout::Surround51 => "5.1",
            Layout::Surround71 => "7.1",
        }
    );
    for c in 0..channels {
        graph.push_str(&format!("|c{c}=c{c}"));
    }
    if let Some((file, room)) = impulses {
        args.extend(crate::local_input::LOCAL_INPUT.map(OsString::from));
        args.push("-i".into());
        args.push(launch::file_operand(file));
        graph.push_str("[programme];");
        graph.push_str(&room.graph("programme", channels as i64, "1:a:0", "out", 0));
    } else {
        graph.push_str("[out]");
    }
    let (seconds, rate) = (PROGRAMME_SECS.to_string(), format!("{}k", aac_kbps(layout)));
    let mut push = |list: &[&str]| args.extend(list.iter().map(OsString::from));
    push(&["-filter_complex", &graph, "-map", "[out]", "-t", &seconds]);
    push(&["-c:a", "aac", "-b:a", &rate, "-movflags", "+faststart"]);
    push(&["-f", "mp4"]);
    args.push(out.into());
    args
}

async fn encode_programme(
    ffmpeg_bin: &str,
    dir: &FsPath,
    path: &FsPath,
    layout: Layout,
    matrix: Option<PlayableRoom>,
) -> AppResult<()> {
    let io = |e: std::io::Error| AppError::Internal(format!("test programme: {e}"));
    tokio::fs::create_dir_all(dir).await.map_err(io)?;
    let period = dir.join(format!("{PROGRAMME_PREFIX}period.wav"));
    let impulses = dir.join(format!("{PROGRAMME_PREFIX}impulses.wav"));
    let partial = path.with_extension("partial");

    let wav = period.clone();
    tokio::task::spawn_blocking(move || {
        let file = std::fs::File::create(wav).map_err(|e| e.to_string())?;
        write_period(layout, std::io::BufWriter::new(file)).map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| AppError::Internal(format!("test signal: {e}")))?
    .map_err(|e| AppError::Internal(format!("test signal: {e}")))?;

    if let Some(m) = &matrix {
        tokio::fs::write(&impulses, m.impulse_wav())
            .await
            .map_err(io)?;
    }
    let room = matrix.as_ref().map(|m| (impulses.as_path(), m));
    let args = programme_args(layout, &period, room, &partial);
    let mut cmd = launch::command(Tool::Ffmpeg, ffmpeg_bin, &args).map_err(io)?;
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    let output = tokio::time::timeout(ENCODE_TIMEOUT, cmd.output()).await;
    for temp in [&period, &impulses] {
        let _ = tokio::fs::remove_file(temp).await;
    }
    match output {
        Err(_) => Err(AppError::Internal(
            "test programme: ffmpeg timed out".into(),
        )),
        Ok(Err(e)) if e.kind() == std::io::ErrorKind::NotFound => Err(AppError::FeatureDisabled(
            "room correction needs ffmpeg on the server".into(),
        )),
        Ok(Err(e)) => Err(io(e)),
        Ok(Ok(out)) if !out.status.success() => Err(AppError::Internal(format!(
            "test programme: ffmpeg {}: {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        ))),
        Ok(Ok(_)) => tokio::fs::rename(&partial, path).await.map_err(io),
    }
}

// ── Captures ────────────────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
pub struct CaptureQuery {
    sub: Option<String>,
    seat: u32,
    spot: u32,
}

/// Analyse one recording. Only an accepted one is kept, so a failed second
/// try does not lose the first.
pub(super) async fn post_room_capture(
    State(state): State<AppState>,
    claims: Option<Extension<InternalClaims>>,
    Path(id): Path<String>,
    Query(q): Query<CaptureQuery>,
    body: Body,
) -> AppResult<Json<Value>> {
    let claims = claims.map(|Extension(c)| c);
    let sub = acting_sub(&claims, q.sub, &state.config.principal_mode)?;
    let session = load_session(&state, parse_id(&id)?).await?;
    may_change(&session.sub, &sub, &claims)?;
    let places = 1..=MAX_SEAT_OR_SPOT;
    if !places.contains(&q.seat) || !places.contains(&q.spot) {
        return Err(AppError::BadRequest(format!(
            "seat and spot go from 1 to {MAX_SEAT_OR_SPOT}"
        )));
    }
    let layout = parse_layout(&session.layout)?;

    let slot = HEAVY.lock().await;
    let others: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM room_captures WHERE session_id = ? AND NOT (seat = ? AND spot = ?)",
    )
    .bind(session.id)
    .bind(q.seat)
    .bind(q.spot)
    .fetch_one(&state.db.pool)
    .await?;
    if others >= MAX_CAPTURES {
        return Err(AppError::BadRequest(format!(
            "a session holds {MAX_CAPTURES} spots; record one of them again or solve"
        )));
    }
    let body = tokio::time::timeout(
        UPLOAD_TIMEOUT,
        axum::body::to_bytes(body, CAPTURE_BODY_LIMIT),
    )
    .await
    .map_err(|_| AppError::BadRequest("the recording took too long to arrive".into()))?
    .map_err(|e| AppError::BadRequest(format!("recording: {e}")))?;
    let mut capture = tokio::task::spawn_blocking(move || -> AppResult<Capture> {
        // Kept to the end of the work, which outlives a caller that hangs up.
        let _slot = slot;
        let mut recording = read_mono(Cursor::new(body))
            .map_err(|e| AppError::BadRequest(format!("recording: {e}")))?;
        recording.truncate(MAX_RECORDING_SAMPLES);
        Ok(analyze_capture(layout, &recording))
    })
    .await
    .map_err(|e| AppError::Internal(format!("capture analysis: {e}")))??;

    if let Some(responses) = capture.responses.take() {
        let mut tx = state.db.pool.begin().await?;
        sqlx::query(
            "INSERT INTO room_captures (session_id, seat, spot, responses) VALUES (?, ?, ?, ?) \
             ON CONFLICT(session_id, seat, spot) DO UPDATE SET responses = excluded.responses",
        )
        .bind(session.id)
        .bind(q.seat)
        .bind(q.spot)
        .bind(responses_to_blob(&responses))
        .execute(&mut *tx)
        .await?;
        sqlx::query("UPDATE room_sessions SET captures_rev = captures_rev + 1 WHERE id = ?")
            .bind(session.id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
    }

    #[derive(Serialize)]
    struct Answer {
        seat: u32,
        spot: u32,
        #[serde(flatten)]
        capture: Capture,
    }
    let answer = serde_json::to_value(Answer {
        seat: q.seat,
        spot: q.spot,
        capture,
    })
    .map_err(|e| AppError::Internal(e.to_string()))?;
    Ok(Json(answer))
}

fn responses_to_blob(r: &Responses) -> Vec<u8> {
    let mut blob = Vec::new();
    for impulse in &r.impulses {
        blob.extend((impulse.len() as u32).to_le_bytes());
        blob.extend(impulse.iter().flat_map(|s| s.to_le_bytes()));
    }
    blob
}

fn responses_from_blob(mut blob: &[u8]) -> Option<Responses> {
    let mut impulses = Vec::new();
    while !blob.is_empty() {
        let (len, rest) = blob.split_first_chunk::<4>()?;
        let bytes = (u32::from_le_bytes(*len) as usize).checked_mul(4)?;
        let (samples, rest) = rest.split_at_checked(bytes)?;
        impulses.push(floats(samples));
        blob = rest;
    }
    Some(Responses { impulses })
}

fn floats(bytes: &[u8]) -> Vec<f32> {
    bytes
        .chunks_exact(4)
        .map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]]))
        .collect()
}

// ── Solving ─────────────────────────────────────────────────────────────

/// Solve the session. The work runs on its own task and its result is kept, so
/// a client or proxy that times out asks again and gets the same profile.
pub(super) async fn solve_room_session(
    State(state): State<AppState>,
    claims: Option<Extension<InternalClaims>>,
    Path(id): Path<String>,
    Query(q): Query<WatchQuery>,
) -> AppResult<Json<Value>> {
    let claims = claims.map(|Extension(c)| c);
    let sub = acting_sub(&claims, q.sub, &state.config.principal_mode)?;
    let session = load_session(&state, parse_id(&id)?).await?;
    may_change(&session.sub, &sub, &claims)?;
    let profile = tokio::spawn(run_solve(state, session.id))
        .await
        .map_err(|e| AppError::Internal(format!("solve task: {e}")))??;
    Ok(Json(profile))
}

async fn run_solve(state: AppState, id: i64) -> AppResult<Value> {
    let _slot = HEAVY.lock().await;
    // Read inside the slot: an earlier request may have just solved it.
    let session = load_session(&state, id).await?;
    if let Some(profile) = session.solved_profile
        && session.solved_rev == Some(session.captures_rev)
    {
        return load_profile(&state, profile).await?.to_json();
    }
    let layout = parse_layout(&session.layout)?;
    let rows: Vec<(u32, u32, Vec<u8>)> = sqlx::query_as(
        "SELECT seat, spot, responses FROM room_captures WHERE session_id = ? ORDER BY seat, spot",
    )
    .bind(id)
    .fetch_all(&state.db.pool)
    .await?;
    if rows.len() < MIN_SPOTS {
        return Err(AppError::BadRequest(format!(
            "need recordings from at least {MIN_SPOTS} spots, got {}",
            rows.len()
        )));
    }
    let measurements = rows
        .into_iter()
        .map(|(seat, spot, blob)| {
            Some(Measurement {
                seat,
                spot,
                responses: responses_from_blob(&blob)?,
            })
        })
        .collect::<Option<Vec<_>>>()
        .ok_or_else(|| AppError::Internal("a stored capture is damaged".into()))?;

    let profile = match session.verify_profile {
        Some(profile) => {
            let measured = tokio::task::spawn_blocking(move || measure(layout, &measurements))
                .await
                .map_err(|e| AppError::Internal(format!("measure: {e}")))?;
            store_measured(&state, profile, &measured).await?;
            profile
        }
        None => {
            let solution = tokio::task::spawn_blocking(move || solve(layout, &measurements))
                .await
                .map_err(|e| AppError::Internal(format!("solve: {e}")))?
                .map_err(|e| AppError::BadRequest(e.to_string()))?;
            store_solution(&state, &session, layout, &solution).await?
        }
    };
    sqlx::query("UPDATE room_sessions SET solved_profile = ?, solved_rev = ? WHERE id = ?")
        .bind(profile)
        .bind(session.captures_rev)
        .bind(id)
        .execute(&state.db.pool)
        .await?;
    load_profile(&state, profile).await?.to_json()
}

/// Write the session's profile: a new one, or over the one an earlier solve of
/// this session made.
async fn store_solution(
    state: &AppState,
    session: &SessionRow,
    layout: Layout,
    solution: &Solution,
) -> AppResult<i64> {
    let corrects = solution.report.corrects;
    let matrix = &solution.filters;
    if corrects {
        RoomMatrix::new(layout, matrix)
            .map_err(|e| AppError::Internal(format!("the solve gave unusable filters: {e}")))?;
    }
    let (pairs, filters) = if corrects {
        let (pairs, filters) = sounding_filters(matrix);
        (pairs, Some(filters))
    } else {
        (Vec::new(), None)
    };
    let report = ReportJson {
        seats: solution.report.seats.clone(),
        curve: solution.report.curve.clone(),
    };
    let encode = |r: serde_json::Result<String>| r.map_err(|e| AppError::Internal(e.to_string()));
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO room_profiles (id, sub, name, layout, created_at, corrects, report_json, \
         taps, latency_samples, pairs_json, filters) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) \
         ON CONFLICT(id) DO UPDATE SET corrects = excluded.corrects, \
         report_json = excluded.report_json, taps = excluded.taps, \
         latency_samples = excluded.latency_samples, pairs_json = excluded.pairs_json, \
         filters = excluded.filters RETURNING id",
    )
    .bind(session.solved_profile)
    .bind(&session.sub)
    .bind(&session.name)
    .bind(&session.layout)
    .bind(chrono::Utc::now().to_rfc3339())
    .bind(corrects)
    .bind(encode(serde_json::to_string(&report))?)
    .bind(matrix.taps as i64)
    .bind(matrix.latency_samples as i64)
    .bind(encode(serde_json::to_string(&pairs))?)
    .bind(filters)
    .fetch_one(&state.db.pool)
    .await?;
    Ok(id)
}

/// The `[input, output]` pairs that make sound, and their filters as bytes.
fn sounding_filters(m: &FilterMatrix) -> (Vec<[usize; 2]>, Vec<u8>) {
    let mut pairs = Vec::new();
    let mut bytes = Vec::new();
    for input in 0..m.inputs {
        for output in 0..m.outputs {
            let filter = m.filter(input, output);
            if filter.iter().any(|t| *t != 0.0) {
                pairs.push([input, output]);
                bytes.extend(filter.iter().flat_map(|t| t.to_le_bytes()));
            }
        }
    }
    (pairs, bytes)
}

async fn store_measured(state: &AppState, profile: i64, measured: &[(u32, f64)]) -> AppResult<()> {
    let mut report = load_profile(state, profile).await?.report()?;
    for seat in &mut report.seats {
        seat.measured_after_db = measured
            .iter()
            .find(|(s, _)| *s == seat.seat)
            .map(|(_, db)| *db);
    }
    let report = serde_json::to_string(&report).map_err(|e| AppError::Internal(e.to_string()))?;
    sqlx::query("UPDATE room_profiles SET report_json = ? WHERE id = ?")
        .bind(report)
        .bind(profile)
        .execute(&state.db.pool)
        .await?;
    Ok(())
}

// ── Profiles ────────────────────────────────────────────────────────────

#[derive(Serialize, Deserialize)]
struct ReportJson {
    seats: Vec<SeatReport>,
    curve: Curve,
}

#[derive(sqlx::FromRow)]
struct ProfileRow {
    id: i64,
    sub: String,
    name: String,
    layout: String,
    created_at: String,
    corrects: bool,
    report_json: String,
}

const PROFILE_COLUMNS: &str = "id, sub, name, layout, created_at, corrects, report_json";

impl ProfileRow {
    fn report(&self) -> AppResult<ReportJson> {
        serde_json::from_str(&self.report_json)
            .map_err(|e| AppError::Internal(format!("room profile {}: {e}", self.id)))
    }

    fn to_json(&self) -> AppResult<Value> {
        let report = self.report()?;
        Ok(json!({
            "id": self.id.to_string(),
            "name": self.name,
            "layout": self.layout,
            "created_at": self.created_at,
            "corrects": self.corrects,
            "seats": report.seats,
            "curve": report.curve,
        }))
    }
}

async fn load_profile(state: &AppState, id: i64) -> AppResult<ProfileRow> {
    let sql = format!("SELECT {PROFILE_COLUMNS} FROM room_profiles WHERE id = ?");
    sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(&state.db.pool)
        .await?
        .ok_or(AppError::NotFound)
}

pub(super) async fn list_room_profiles(
    State(state): State<AppState>,
    claims: Option<Extension<InternalClaims>>,
    Query(q): Query<WatchQuery>,
) -> AppResult<Json<Value>> {
    acting_sub(
        &claims.map(|Extension(c)| c),
        q.sub,
        &state.config.principal_mode,
    )?;
    let sql = format!("SELECT {PROFILE_COLUMNS} FROM room_profiles ORDER BY id DESC");
    let rows: Vec<ProfileRow> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .fetch_all(&state.db.pool)
        .await?;
    let profiles = rows
        .iter()
        .map(ProfileRow::to_json)
        .collect::<AppResult<Vec<_>>>()?;
    Ok(Json(json!({ "profiles": profiles })))
}

pub(super) async fn delete_room_profile(
    State(state): State<AppState>,
    claims: Option<Extension<InternalClaims>>,
    Path(id): Path<String>,
    Query(q): Query<WatchQuery>,
) -> AppResult<StatusCode> {
    let claims = claims.map(|Extension(c)| c);
    let sub = acting_sub(&claims, q.sub, &state.config.principal_mode)?;
    let profile = load_profile(&state, parse_id(&id)?).await?;
    may_change(&profile.sub, &sub, &claims)?;
    sqlx::query("DELETE FROM room_profiles WHERE id = ?")
        .bind(profile.id)
        .execute(&state.db.pool)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

type FilterRow = (String, i64, i64, String, Vec<u8>);

async fn profile_filters(state: &AppState, id: i64) -> AppResult<Option<FilterRow>> {
    Ok(sqlx::query_as(
        "SELECT layout, taps, latency_samples, pairs_json, filters FROM room_profiles \
         WHERE id = ? AND corrects AND filters IS NOT NULL",
    )
    .bind(id)
    .fetch_optional(&state.db.pool)
    .await?)
}

/// The profile's filters, or `None` for one that corrects nothing.
async fn profile_matrix(state: &AppState, id: i64) -> AppResult<Option<RoomMatrix>> {
    let Some(row) = profile_filters(state, id).await? else {
        return Ok(None);
    };
    let wire = to_wire(row).map_err(|e| AppError::Internal(format!("room profile {id}: {e}")))?;
    RoomMatrix::from_wire(&wire)
        .map(Some)
        .map_err(|e| AppError::Internal(format!("room profile {id}: {e}")))
}

fn to_wire((layout, taps, latency, pairs, filters): FilterRow) -> Result<RoomWire, String> {
    Ok(RoomWire {
        layout: layout.parse().map_err(|e| format!("{e}"))?,
        taps: usize::try_from(taps).map_err(|e| e.to_string())?,
        latency_samples: usize::try_from(latency).map_err(|e| e.to_string())?,
        pairs: serde_json::from_str(&pairs).map_err(|e| e.to_string())?,
        filters: BASE64.encode(filters),
    })
}

// ── Playback ────────────────────────────────────────────────────────────

/// What becomes of the room profile a play request named: the
/// `room_correction` of its answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum RoomStatus {
    /// The sound plays through the profile.
    Applied,
    UnknownProfile,
    /// The track that would play has no usable channel count, or the client
    /// cannot play every speaker of the profile.
    UnsuitableTrack,
    /// The profile corrects nothing, or this server cannot apply it now.
    Unavailable,
}

/// The filters to play `file` through, or why it plays the original sound. A
/// playback request never fails over its profile. The filters are checked as
/// the transcoder checks them, so `Ok` is what it will play.
pub(super) async fn playable_room(
    state: &AppState,
    requested: &str,
    file: &MediaFileRow,
    caps: &ClientCaps,
) -> Result<RoomWire, RoomStatus> {
    let unavailable = |e: &dyn std::fmt::Display| {
        tracing::warn!(profile = %requested, error = %e, "room profile unusable; playing the original sound");
        RoomStatus::Unavailable
    };
    let id = parse_id(requested).map_err(|_| RoomStatus::UnknownProfile)?;
    let profile = load_profile(state, id).await.map_err(|e| match e {
        AppError::NotFound => RoomStatus::UnknownProfile,
        e => unavailable(&e),
    })?;
    if !profile.corrects || state.config.transcoder_url.is_none() {
        return Err(RoomStatus::Unavailable);
    }
    let layout = parse_layout(&profile.layout).map_err(|e| unavailable(&e))?;
    let track = file
        .audio_tracks()
        .into_iter()
        .nth(preferred_audio_index(file));
    if !client_fits(layout, caps) || !track.is_some_and(|t| track_fits(&t)) {
        return Err(RoomStatus::UnsuitableTrack);
    }
    let filters = profile_filters(state, id)
        .await
        .map_err(|e| unavailable(&e))?
        .ok_or(RoomStatus::Unavailable)?;
    let wire = to_wire(filters).map_err(|e| unavailable(&e))?;
    RoomMatrix::from_wire(&wire).map_err(|e| unavailable(&e))?;
    Ok(wire)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes::testsupport::*;
    use axum::http::Request as HttpRequest;
    use tower::ServiceExt;

    const SECRET: &str = "room-test-secret-0123456789abcdef0123";

    struct Members {
        app: Router,
        maker: String,
        other: String,
        admin: String,
    }

    async fn members(state: &AppState) -> Members {
        Members {
            app: crate::build_router(state.clone()),
            maker: signed_principal_for(SECRET, "user", "plex:1"),
            other: signed_principal_for(SECRET, "user", "plex:2"),
            admin: signed_principal_for(SECRET, "admin", "plex:3"),
        }
    }

    async fn call(
        app: &Router,
        method: &str,
        uri: &str,
        token: &str,
        body: impl Into<Body>,
    ) -> (StatusCode, Value) {
        let req = HttpRequest::builder()
            .method(method)
            .uri(format!("/api/media{uri}"))
            .header("authorization", format!("Bearer {token}"))
            .header("content-type", "application/json")
            .body(body.into())
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    /// Store a profile as a solve would.
    async fn seed_profile(state: &AppState, sub: &str, layout: Layout, corrects: bool) -> i64 {
        let session = SessionRow {
            id: 0,
            sub: sub.into(),
            name: "Living room".into(),
            layout: layout.to_string(),
            verify_profile: None,
            captures_rev: 0,
            solved_profile: None,
            solved_rev: None,
        };
        let solution = Solution {
            filters: FilterMatrix::identity(layout.channels(), 64),
            report: room_correction::Report {
                layout,
                corrects,
                seats: vec![SeatReport {
                    seat: 1,
                    before_db: 6.0,
                    predicted_after_db: 3.0,
                    measured_after_db: None,
                }],
                curve: Curve::default(),
            },
        };
        store_solution(state, &session, layout, &solution)
            .await
            .unwrap()
    }

    async fn seed_captures(state: &AppState, session: &str, layout: Layout, spots: u32) {
        let blob = responses_to_blob(&Responses {
            impulses: vec![
                (0..4096)
                    .map(|n| if n == 100 { 1.0 } else { 0.0 })
                    .collect();
                layout.channels()
            ],
        });
        for spot in 1..=spots {
            sqlx::query("INSERT INTO room_captures VALUES (?, ?, ?, ?)")
                .bind(session.parse::<i64>().unwrap())
                .bind(1)
                .bind(spot)
                .bind(&blob)
                .execute(&state.db.pool)
                .await
                .unwrap();
        }
    }

    #[tokio::test]
    async fn every_member_sees_sessions_and_profiles_and_only_the_maker_changes_them() {
        let state = test_state_enforce(SECRET).await;
        let m = members(&state).await;
        let new = r#"{"name":" Living room ","layout":"5.1"}"#;
        let (status, first) = call(&m.app, "POST", "/room/sessions", &m.maker, new).await;
        assert_eq!(status, StatusCode::OK, "{first}");
        let id = first["id"].as_str().expect("ids are strings").to_string();
        assert_eq!(first["name"], "Living room");
        assert_eq!(first["layout"], "5.1");
        assert_eq!(first["verify_profile"], Value::Null);
        assert_eq!(
            first["signal_url"],
            format!("/api/media/room/sessions/{id}/signal.m4a")
        );
        assert!(first["record_seconds"].as_f64() >= first["period_seconds"].as_f64());

        let (_, second) = call(&m.app, "POST", "/room/sessions", &m.other, new).await;
        let (_, list) = call(&m.app, "GET", "/room/sessions", &m.other, "").await;
        assert_eq!(list, json!({ "sessions": [second, first] }), "newest first");

        let solve = format!("/room/sessions/{id}/solve");
        let (status, _) = call(&m.app, "POST", &solve, &m.other, "").await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let gone = format!("/room/sessions/{}", second["id"].as_str().unwrap());
        let (status, _) = call(&m.app, "DELETE", &gone, &m.maker, "").await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (status, _) = call(&m.app, "DELETE", &gone, &m.other, "").await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        let (status, _) = call(&m.app, "DELETE", &gone, &m.admin, "").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let captures = format!("/room/sessions/{id}/captures?seat=1&spot=1");
        let (status, _) = call(&m.app, "POST", &captures, &m.other, "RIFF").await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (status, _) = call(&m.app, "POST", &captures, &m.maker, "RIFF").await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "not a recording");
        let (status, _) = call(&m.app, "POST", &solve, &m.maker, "").await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "nothing measured yet");

        let profile = seed_profile(&state, "plex:1", Layout::Surround51, true).await;
        let (_, list) = call(&m.app, "GET", "/room/profiles", &m.other, "").await;
        assert_eq!(list["profiles"][0]["id"], profile.to_string());
        assert_eq!(list["profiles"][0]["seats"][0]["before_db"], 6.0);
        assert_eq!(
            list["profiles"][0]["seats"][0]["measured_after_db"],
            Value::Null
        );
        let verify = format!(r#"{{"name":"v","layout":"5.1","verify_profile":"{profile}"}}"#);
        let (status, _) = call(&m.app, "POST", "/room/sessions", &m.other, verify.clone()).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (status, v) = call(&m.app, "POST", "/room/sessions", &m.maker, verify.clone()).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(v["verify_profile"], profile.to_string());
        let other_layout = verify.replace("5.1", "2.0");
        let (status, _) = call(&m.app, "POST", "/room/sessions", &m.maker, other_layout).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        let one = format!("/room/profiles/{profile}");
        let (status, _) = call(&m.app, "DELETE", &one, &m.other, "").await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (status, _) = call(&m.app, "DELETE", &one, &m.admin, "").await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        let (status, _) = call(&m.app, "DELETE", &one, &m.maker, "").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        for (uri, body) in [
            ("/room/sessions", r#"{"name":"x","layout":"9.1"}"#),
            ("/room/sessions", r#"{"name":" ","layout":"2.0"}"#),
        ] {
            let (status, _) = call(&m.app, "POST", uri, &m.maker, body).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        }
        let resp = m
            .app
            .clone()
            .oneshot(req("GET", "/api/media/room/sessions"))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    /// The test programme as a phone hears it from speakers that roll off below `low_hz`, as a
    /// 16-bit mono WAV.
    fn heard_from(layout: Layout, low_hz: f64) -> Vec<u8> {
        let mut played = vec![0.0; room_correction::period_samples(layout)];
        for channel in room_correction::period(layout) {
            for (sum, x) in played.iter_mut().zip(channel) {
                *sum += f64::from(x);
            }
        }
        // Four first-order high-passes in a row.
        let keep = (-std::f64::consts::TAU * low_hz / 48_000.0).exp();
        for _ in 0..4 {
            let (mut before, mut out) = (0.0, 0.0);
            for x in &mut played {
                out = keep * (out + *x - before);
                before = *x;
                *x = out;
            }
        }
        let len = (room_correction::record_seconds(layout) * 48_000.0) as usize;
        let mut wav = b"RIFF".to_vec();
        wav.extend((36 + 2 * len as u32).to_le_bytes());
        wav.extend(b"WAVEfmt \x10\0\0\0\x01\0\x01\0");
        wav.extend(48_000_u32.to_le_bytes());
        wav.extend(96_000_u32.to_le_bytes());
        wav.extend(b"\x02\0\x10\0data");
        wav.extend((2 * len as u32).to_le_bytes());
        for x in played.iter().cycle().take(len) {
            wav.extend(((x * 32_767.0) as i16).to_le_bytes());
        }
        wav
    }

    #[tokio::test]
    async fn an_accepted_capture_says_how_low_each_speaker_plays() {
        let state = test_state_enforce(SECRET).await;
        let m = members(&state).await;
        let new = r#"{"name":"r","layout":"2.0"}"#;
        let (_, session) = call(&m.app, "POST", "/room/sessions", &m.maker, new).await;
        let id = session["id"].as_str().unwrap();
        for (spot, corner_hz, little_to_gain) in [(1, 60.0, true), (2, 5.0, false)] {
            let uri = format!("/room/sessions/{id}/captures?seat=1&spot={spot}");
            let wav = heard_from(Layout::Stereo, corner_hz);
            let (status, answer) = call(&m.app, "POST", &uri, &m.maker, wav).await;
            assert_eq!(status, StatusCode::OK, "{answer}");
            assert_eq!(answer["accepted"], true, "{answer}");
            assert_eq!(answer["little_to_gain"], little_to_gain, "{answer}");
            for speaker in answer["speakers"].as_array().unwrap() {
                let low_hz = speaker["low_hz"].as_f64().unwrap();
                assert_eq!(low_hz >= 50.0, little_to_gain, "{answer}");
            }
        }
        let uri = format!("/room/sessions/{id}/captures?seat=1&spot=1");
        let silence = b"RIFF\x24\0\0\0WAVEfmt \x10\0\0\0\x01\0\x01\0\x80\xbb\0\0\0\x77\x01\0\x02\0\x10\0data\0\0\0\0";
        let (_, answer) = call(&m.app, "POST", &uri, &m.maker, silence.to_vec()).await;
        assert_eq!(answer["problem"], "too_short");
        assert_eq!(answer["little_to_gain"], false);
    }

    #[tokio::test]
    async fn a_session_ends_after_a_day_with_its_captures() {
        let state = test_state_enforce(SECRET).await;
        let m = members(&state).await;
        let new = r#"{"name":"a","layout":"2.0"}"#;
        let (_, s) = call(&m.app, "POST", "/room/sessions", &m.maker, new).await;
        let id = s["id"].as_str().unwrap();
        seed_captures(&state, id, Layout::Stereo, 3).await;
        sqlx::query("UPDATE room_sessions SET created_at = created_at - ?")
            .bind(SESSION_TTL_SECS)
            .execute(&state.db.pool)
            .await
            .unwrap();
        let (_, list) = call(&m.app, "GET", "/room/sessions", &m.maker, "").await;
        assert_eq!(list, json!({ "sessions": [] }));
        let solve = format!("/room/sessions/{id}/solve");
        let (status, _) = call(&m.app, "POST", &solve, &m.maker, "").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        purge_expired(&state).await.unwrap();
        let left: i64 = sqlx::query_scalar(
            "SELECT (SELECT COUNT(*) FROM room_sessions) + (SELECT COUNT(*) FROM room_captures)",
        )
        .fetch_one(&state.db.pool)
        .await
        .unwrap();
        assert_eq!(left, 0);
    }

    #[tokio::test]
    async fn asking_for_a_solve_again_gives_the_same_profile_until_a_new_capture() {
        let state = test_state_enforce(SECRET).await;
        let m = members(&state).await;
        let new = r#"{"name":"a","layout":"2.0"}"#;
        let (_, s) = call(&m.app, "POST", "/room/sessions", &m.maker, new).await;
        let id = s["id"].as_str().unwrap();
        let solve = format!("/room/sessions/{id}/solve");
        seed_captures(&state, id, Layout::Stereo, 3).await;
        let ask = || call(&m.app, "POST", &solve, &m.maker, "");
        let ((s1, first), (s2, second)) = tokio::join!(ask(), ask());
        assert_eq!((s1, s2), (StatusCode::OK, StatusCode::OK), "{first}");
        assert_eq!(first, second);
        assert_eq!(first["name"], "a");
        // Another capture: solved anew, into the same profile.
        sqlx::query("UPDATE room_sessions SET captures_rev = captures_rev + 1")
            .execute(&state.db.pool)
            .await
            .unwrap();
        let (_, third) = ask().await;
        assert_eq!(third["id"], first["id"]);
        let (_, list) = call(&m.app, "GET", "/room/profiles", &m.maker, "").await;
        assert_eq!(list["profiles"].as_array().unwrap().len(), 1);

        // A verify session fills in the measured figure of its profile.
        let profile = seed_profile(&state, "plex:1", Layout::Stereo, true).await;
        let new = format!(r#"{{"name":"v","layout":"2.0","verify_profile":"{profile}"}}"#);
        let (_, v) = call(&m.app, "POST", "/room/sessions", &m.maker, new).await;
        let id = v["id"].as_str().unwrap();
        seed_captures(&state, id, Layout::Stereo, 3).await;
        let solve = format!("/room/sessions/{id}/solve");
        let (status, p) = call(&m.app, "POST", &solve, &m.maker, "").await;
        assert_eq!(status, StatusCode::OK, "{p}");
        assert_eq!(p["id"], profile.to_string());
        assert!(p["seats"][0]["measured_after_db"].is_number(), "{p}");
    }

    #[tokio::test]
    async fn sessions_captures_and_profiles_are_bounded() {
        let state = test_state_enforce(SECRET).await;
        let m = members(&state).await;
        let new = r#"{"name":"a","layout":"2.0"}"#;
        let (_, s) = call(&m.app, "POST", "/room/sessions", &m.maker, new).await;
        let id = s["id"].as_str().unwrap();
        seed_captures(&state, id, Layout::Stereo, MAX_CAPTURES as u32).await;
        let at = |spot| format!("/room/sessions/{id}/captures?seat=1&spot={spot}");
        let wav = || heard_from(Layout::Stereo, 5.0);
        let (status, answer) = call(&m.app, "POST", &at(60), &m.maker, wav()).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "one more spot: {answer}");
        let (status, answer) = call(&m.app, "POST", &at(1), &m.maker, wav()).await;
        assert_eq!(status, StatusCode::OK, "a spot again: {answer}");

        for _ in 1..MAX_LIVE_SESSIONS {
            let (status, _) = call(&m.app, "POST", "/room/sessions", &m.other, new).await;
            assert_eq!(status, StatusCode::OK);
        }
        let (status, _) = call(&m.app, "POST", "/room/sessions", &m.other, new).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let one = format!("/room/sessions/{id}");
        call(&m.app, "DELETE", &one, &m.maker, "").await;
        let (status, _) = call(&m.app, "POST", "/room/sessions", &m.other, new).await;
        assert_eq!(status, StatusCode::OK);

        sqlx::query("DELETE FROM room_sessions")
            .execute(&state.db.pool)
            .await
            .unwrap();
        for _ in 0..MAX_PROFILES {
            seed_profile(&state, "plex:1", Layout::Stereo, true).await;
        }
        let (status, _) = call(&m.app, "POST", "/room/sessions", &m.maker, new).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    /// A recording waiting its turn is still in the network, not in memory.
    #[tokio::test]
    async fn a_recording_is_not_read_before_its_turn() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let state = test_state_enforce(SECRET).await;
        let m = members(&state).await;
        let new = r#"{"name":"a","layout":"2.0"}"#;
        let (_, s) = call(&m.app, "POST", "/room/sessions", &m.maker, new).await;
        let id = s["id"].as_str().unwrap();
        let read = std::sync::Arc::new(AtomicBool::new(false));
        let seen = read.clone();
        let body = Body::from_stream(futures_util::stream::once(async move {
            seen.store(true, Ordering::SeqCst);
            Ok::<_, std::io::Error>(vec![0u8; 16])
        }));
        let uri = format!("/room/sessions/{id}/captures?seat=1&spot=1");
        let slot = HEAVY.lock().await;
        let ask = call(&m.app, "POST", &uri, &m.maker, body);
        let mut ask = std::pin::pin!(ask);
        let wait = tokio::time::timeout(Duration::from_millis(200), &mut ask).await;
        assert!(wait.is_err() && !read.load(Ordering::SeqCst));
        drop(slot);
        assert_eq!(ask.await.0, StatusCode::BAD_REQUEST);
        assert!(read.load(Ordering::SeqCst));
    }

    #[test]
    fn the_longest_recording_kept_holds_every_programme_and_stays_small() {
        let sweep = 4 * room_correction::SAMPLE_RATE as usize;
        assert!((MAX_RECORDING_SAMPLES + sweep).next_power_of_two() <= 1 << 22);
        for layout in Layout::ALL {
            let needed = room_correction::record_seconds(layout) * 48_000.0;
            assert!(needed as usize <= MAX_RECORDING_SAMPLES, "{layout}");
        }
    }

    #[test]
    fn captures_survive_their_stored_form() {
        let r = Responses {
            impulses: vec![vec![0.5, -1.0], vec![], vec![0.25]],
        };
        let blob = responses_to_blob(&r);
        assert_eq!(responses_from_blob(&blob), Some(r));
        assert_eq!(responses_from_blob(&blob[..blob.len() - 1]), None);
    }

    #[tokio::test]
    async fn a_server_without_ffmpeg_says_the_feature_is_off() {
        let dir = tempfile::tempdir().unwrap();
        let e = programme("/nonexistent/ffmpeg", dir.path(), Layout::Stereo, None)
            .await
            .unwrap_err();
        assert!(matches!(e, AppError::FeatureDisabled(_)), "{e}");
        let left = std::fs::read_dir(dir.path()).unwrap().count();
        assert_eq!(left, 0, "no temporary file is left behind");
    }

    #[tokio::test]
    async fn a_profile_plays_only_where_it_fits() {
        let mut state = test_state_enforce(SECRET).await;
        let mut config = (*state.config).clone();
        config.transcoder_url = Some("http://127.0.0.1:9".into());
        state.config = std::sync::Arc::new(config);
        let stereo = seed_profile(&state, "plex:1", Layout::Stereo, true).await;
        let surround = seed_profile(&state, "plex:1", Layout::Surround51, true).await;
        let nothing = seed_profile(&state, "plex:1", Layout::Stereo, false).await;
        let file_id = seed_media_file(&state, "/lib/a.mp4").await;
        let movie = seed_movie_for_file(&state, file_id).await;
        let mut file = super::super::stream::resolve_media_file(&state, "movie", movie)
            .await
            .unwrap();
        file.audio_tracks_json = r#"[{"index":1,"codec":"ac3","channels":6}]"#.into();
        let web = ClientCaps::default();
        let native = ClientCaps {
            native_hls: true,
            ..ClientCaps::default()
        };
        let ask = async |id: String, file: &MediaFileRow, caps: &ClientCaps| {
            playable_room(&state, &id, file, caps)
                .await
                .map(|w| w.layout)
        };
        use RoomStatus::*;
        for (id, caps, want) in [
            (stereo.to_string(), &web, Ok(Layout::Stereo)),
            (surround.to_string(), &native, Ok(Layout::Surround51)),
            (surround.to_string(), &web, Err(UnsuitableTrack)),
            (nothing.to_string(), &web, Err(Unavailable)),
            ("9999".into(), &web, Err(UnknownProfile)),
            ("no-such".into(), &web, Err(UnknownProfile)),
        ] {
            assert_eq!(ask(id.clone(), &file, caps).await, want, "{id}");
        }
        let wire = playable_room(&state, &stereo.to_string(), &file, &web)
            .await
            .unwrap();
        assert_eq!(wire.pairs, [[0, 0], [1, 1]], "silent pairs are not sent");

        // English plays first, so its unknown shape decides, not the other's.
        file.audio_tracks_json = r#"[{"index":1,"codec":"ac3","channels":6},
            {"index":2,"codec":"ac3","language":"eng"}]"#
            .into();
        assert_eq!(
            ask(stereo.to_string(), &file, &web).await,
            Err(UnsuitableTrack)
        );
        file.audio_tracks_json = "[]".into();
        assert_eq!(
            ask(stereo.to_string(), &file, &web).await,
            Err(UnsuitableTrack)
        );

        file.audio_tracks_json = r#"[{"index":1,"codec":"ac3","channels":6}]"#.into();
        sqlx::query("UPDATE room_profiles SET filters = x'00'")
            .execute(&state.db.pool)
            .await
            .unwrap();
        assert_eq!(ask(stereo.to_string(), &file, &web).await, Err(Unavailable));
    }
}
