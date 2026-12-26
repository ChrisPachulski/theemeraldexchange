//! The Home "Tonight" row: what the household already owns and the people in
//! the room have not watched, ranked by the recommender.
//!
//! - `GET /api/tonight?members=a,b&n=&tz=`: the candidates are every movie
//!   and show in media.db with each room member's watch state; the
//!   recommender's `/tonight` orders them. With the recommender off, slow or
//!   failing, the row is "recently added, unwatched" instead, so it never
//!   breaks. A room always contains the caller and only active members; a
//!   member who is not an admin is alone in it unless the owner sets
//!   TONIGHT_SHARED_PICKER. The
//!   browser knows the other members by name and an opaque [`handle`], never
//!   by sub; handles are resolved here.
//! - `POST /api/tonight/event`: a card in the row started playback. Stored in
//!   `tonight-events.jsonl` beside the usage log, with the room the picker
//!   showed: play history only knows who pressed play, so the picker is the
//!   one record of who else was watching. Every playback grant appends a
//!   `playback_start` line to the same file, and [`live_share`] reads the two
//!   for the admin metrics: the share of evenings that start from the row.
//!   The file holds subs (it joins the watch history) and stays on this box.
//! - A background reconcile sends what members finished (Emerald plays and
//!   the Plex plays `scripts/import-plex-watch.sh` copies into media.db) to
//!   the recommender, 500 rows a pass, so history arrives without anyone
//!   running anything. It keeps them for this row alone: the suggestion strip
//!   does not read them. Nothing here leaves the box.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::SqlitePool;

use crate::AppState;
use crate::jsonl::JsonlLog;
use crate::parental::rating_allowed;
use crate::recommender::{self, Caller};
use crate::routes::{err, ok};
use crate::stores::effective_cap;

/// A cold recommender (first catalog build, a model fit) keeps working after
/// this; the row is served from the fallback meanwhile.
pub const RANK_TIMEOUT: Duration = Duration::from_secs(3);
pub const MAX_ROOM: usize = 8;
const DEFAULT_N: usize = 20;
const MAX_N: usize = 40;
const EVENT_BODY_LIMIT: usize = 4 * 1024;
/// A position past this is finished (credits).
const FINISHED_AT: f64 = 0.92;
/// The recommender's `/tonight/watched` batch ceiling.
const BACKFILL_PAGE: i64 = 500;
const RECONCILE_STARTUP_DELAY: Duration = Duration::from_secs(30);
const RECONCILE_EVERY: Duration = Duration::from_secs(10 * 60);
/// Between passes while history is still draining.
const RECONCILE_FULL_PAGE_DELAY: Duration = Duration::from_secs(5);

pub struct Tonight {
    pub events: JsonlLog,
}

impl Tonight {
    pub fn new(config: &crate::config::Config) -> Tonight {
        let path = Path::new(&config.usage_log_path).with_file_name("tonight-events.jsonl");
        Tonight {
            events: JsonlLog::new(path),
        }
    }
}

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/tonight", get(row))
        .route("/api/tonight/event", post(event))
}

// --- the room ----------------------------------------------------------------

/// The name the browser knows a member by: 128 bits of HKDF-SHA256 (an HMAC)
/// over the sub, keyed by SESSION_SECRET under this feature's own label. The
/// same member has the same handle until that secret changes, another server
/// gives them another, and a sub cannot be recovered from it or checked
/// against it without the secret.
fn handle(st: &AppState, sub: &str) -> String {
    use base64::Engine as _;
    let info = format!("eex/tonight-member/v1:{sub}");
    let key = emerald_contracts::hkdf::derive_key(
        st.config.auth.session_secret.as_bytes(),
        info.as_bytes(),
    );
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&key[..16])
}

/// The subs of the room asked for by handle: the caller first, then the
/// others. 403 when the caller is left out or a handle is not an active
/// member's.
async fn room(
    st: &AppState,
    caller: &auth::Principal,
    people: &[Person],
    asked: Option<&[String]>,
) -> Result<Vec<String>, Response> {
    let me = &caller.session.sub;
    let Some(asked) = asked.filter(|a| !a.is_empty()) else {
        return Ok(vec![me.clone()]);
    };
    if !asked.contains(&handle(st, me)) {
        return Err(err(StatusCode::FORBIDDEN, "room_without_caller"));
    }
    let mut room = vec![me.clone()];
    for asked in asked {
        let Some(Person { sub, .. }) = people.iter().find(|p| p.id == *asked) else {
            return Err(err(StatusCode::FORBIDDEN, "unknown_member"));
        };
        if room.contains(sub) {
            continue;
        }
        if room.len() >= MAX_ROOM {
            return Err(err(StatusCode::BAD_REQUEST, "room_too_large"));
        }
        match auth::member_status(&st.auth.pool, &st.config.auth.admin_subs, sub).await {
            Ok(auth::members::MemberStatus::Allowed) => room.push(sub.clone()),
            Ok(_) => return Err(err(StatusCode::FORBIDDEN, "unknown_member")),
            Err(e) => return Err(e.into_response()),
        }
    }
    Ok(room)
}

#[derive(Serialize)]
struct Person {
    /// The member's [`handle`].
    id: String,
    name: String,
    #[serde(skip)]
    sub: String,
}

/// Who the picker can offer, and so who a room may hold: the caller, then
/// every active member when the caller is an admin or the owner has turned
/// TONIGHT_SHARED_PICKER on. Invited members need not know each other, and a
/// room also hints at what the others in it have finished.
async fn household(st: &AppState, caller: &auth::Principal) -> Vec<Person> {
    let me = &caller.session;
    let mut out = vec![Person {
        id: handle(st, &me.sub),
        sub: me.sub.clone(),
        name: me.username.clone(),
    }];
    if me.role != auth::Role::Admin && !st.config.tonight_shared_picker {
        if out[0].name.trim().is_empty() {
            out[0].name = "You".into();
        }
        return out;
    }
    match auth::members::list(&st.auth.pool).await {
        Ok(members) => {
            for m in members {
                if m.revoked_at.is_some() || m.sub == me.sub {
                    continue;
                }
                let name = m.display_name.filter(|n| !n.trim().is_empty());
                out.push(Person {
                    id: handle(st, &m.sub),
                    sub: m.sub,
                    name: name.unwrap_or_else(|| "Member".into()),
                });
            }
        }
        Err(e) => tracing::warn!(event = "tonight", error = %e, "member list unavailable"),
    }
    if out[0].name.trim().is_empty() {
        out[0].name = "You".into();
    }
    out[1..].sort_by(|a, b| a.name.cmp(&b.name).then(a.id.cmp(&b.id)));
    out
}

/// The caps of the room's non-admin members: a title must pass every one.
async fn caps(st: &AppState, caller: &auth::Principal, room: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for sub in room {
        let admin = if *sub == caller.session.sub {
            caller.session.role == auth::Role::Admin
        } else {
            matches!(
                auth::members::effective_role(&st.auth.pool, &st.config.auth.admin_subs, sub).await,
                Ok(auth::Role::Admin)
            )
        };
        if admin {
            continue;
        }
        match st.stores.policies.policy(sub).await {
            Ok(p) => out.extend(effective_cap(&p).map(String::from)),
            // Fail closed: an unreadable policy is the strictest cap.
            Err(_) => out.push("G".into()),
        }
    }
    out
}

// --- the owned library and its watch state -------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Movie,
    Tv,
}

#[derive(Clone, Debug)]
struct Episode {
    id: i64,
    season: i64,
    episode: i64,
    duration: Option<i64>,
}

#[derive(Clone, Debug)]
struct Title {
    kind: Kind,
    tmdb_id: i64,
    title: String,
    year: Option<i64>,
    poster_path: Option<String>,
    content_rating: Option<String>,
    added_at: Option<i64>,
    /// The movie's media id and length.
    movie: Option<(i64, Option<i64>)>,
    /// In watch order (specials left out).
    episodes: Vec<Episode>,
}

#[derive(Clone, Copy, Debug)]
struct Watch {
    position: i64,
    duration: Option<i64>,
    at: Option<i64>,
    completed: bool,
}

impl Watch {
    fn fraction(&self) -> Option<f64> {
        self.duration
            .filter(|d| *d > 0)
            .map(|d| (self.position as f64 / d as f64).clamp(0.0, 1.0))
    }
}

/// (sub, is an episode, media id) -> the member's row.
type Watches = HashMap<(String, bool, i64), Watch>;

pub struct Library {
    titles: Vec<Title>,
    watches: Watches,
}

/// RFC 3339, or SQLite's `YYYY-MM-DD HH:MM:SS`, as unix seconds.
fn epoch(s: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(s)
        .map(|t| t.timestamp())
        .ok()
        .or_else(|| {
            chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S")
                .ok()
                .map(|t| t.and_utc().timestamp())
        })
}

type TitleRow = (
    i64,
    i64,
    String,
    Option<i64>,
    Option<String>,
    Option<String>,
    Option<String>,
);

/// A [`TitleRow`] plus the file's length.
type MovieRow = (
    i64,
    i64,
    String,
    Option<i64>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<i64>,
);

/// (sub, media kind, media id, position, duration, watched at, completed).
type WatchRow = (
    String,
    String,
    i64,
    i64,
    Option<i64>,
    Option<String>,
    Option<i64>,
);

/// Every identified movie and show with a file, and the room's watch rows.
pub async fn load_library(db: &SqlitePool, room: &[String]) -> Result<Library, sqlx::Error> {
    let mut titles = Vec::new();
    let movies: Vec<MovieRow> = sqlx::query_as(
        "SELECT m.id, m.tmdb_id, m.title, m.year, m.added_at, m.poster_path, m.content_rating, \
                f.duration_secs \
         FROM movies m JOIN media_files f ON f.id = m.file_id \
         WHERE m.tmdb_id IS NOT NULL AND m.tmdb_id > 0 ORDER BY m.id",
    )
    .fetch_all(db)
    .await?;
    for (id, tmdb_id, title, year, added_at, poster_path, content_rating, duration) in movies {
        titles.push(Title {
            kind: Kind::Movie,
            tmdb_id,
            title,
            year,
            poster_path,
            content_rating,
            added_at: added_at.as_deref().and_then(epoch),
            movie: Some((id, duration)),
            episodes: Vec::new(),
        });
    }
    let episodes: Vec<(i64, i64, i64, i64, Option<i64>)> = sqlx::query_as(
        "SELECT e.show_id, e.id, e.season, e.episode, f.duration_secs \
         FROM episodes e JOIN media_files f ON f.id = e.file_id \
         WHERE e.season > 0 ORDER BY e.show_id, e.season, e.episode",
    )
    .fetch_all(db)
    .await?;
    let mut by_show: HashMap<i64, Vec<Episode>> = HashMap::new();
    for (show_id, id, season, episode, duration) in episodes {
        by_show.entry(show_id).or_default().push(Episode {
            id,
            season,
            episode,
            duration,
        });
    }
    let shows: Vec<TitleRow> = sqlx::query_as(
        "SELECT id, tmdb_id, title, year, added_at, poster_path, content_rating \
         FROM shows WHERE tmdb_id IS NOT NULL AND tmdb_id > 0 ORDER BY id",
    )
    .fetch_all(db)
    .await?;
    for (id, tmdb_id, title, year, added_at, poster_path, content_rating) in shows {
        let Some(episodes) = by_show.remove(&id) else {
            continue; // nothing on disk to play
        };
        titles.push(Title {
            kind: Kind::Tv,
            tmdb_id,
            title,
            year,
            poster_path,
            content_rating,
            added_at: added_at.as_deref().and_then(epoch),
            movie: None,
            episodes,
        });
    }

    let placeholders = vec!["?"; room.len()].join(",");
    // The list holds only placeholders.
    let sql = format!(
        "SELECT sub, media_kind, media_id, position_secs, duration_secs, watched_at, completed \
         FROM media_watch_state \
         WHERE media_kind IN ('movie', 'episode') AND sub IN ({placeholders})"
    );
    let mut q = sqlx::query_as::<_, WatchRow>(sqlx::AssertSqlSafe(sql));
    for sub in room {
        q = q.bind(sub);
    }
    let mut watches = Watches::new();
    for (sub, kind, id, position, duration, at, completed) in q.fetch_all(db).await? {
        watches.insert(
            (sub, kind == "episode", id),
            Watch {
                position,
                duration,
                at: at.as_deref().and_then(epoch),
                completed: completed == Some(1),
            },
        );
    }
    Ok(Library { titles, watches })
}

/// One member's standing with one title.
#[derive(Clone, Debug, Default)]
struct View {
    watched: bool,
    progress: Option<f64>,
    last_played: Option<i64>,
    started: bool,
    /// Index into the show's episodes of the member's next one.
    next: Option<usize>,
    touched: bool,
}

fn view(lib: &Library, t: &Title, sub: &str) -> View {
    if let Some((id, _)) = t.movie {
        let Some(w) = lib.watches.get(&(sub.to_string(), false, id)) else {
            return View::default();
        };
        let progress = w.fraction();
        return View {
            watched: w.completed || progress.is_some_and(|p| p >= FINISHED_AT),
            progress,
            last_played: w.at,
            started: false,
            next: None,
            touched: true,
        };
    }
    let rows: Vec<Option<&Watch>> = t
        .episodes
        .iter()
        .map(|e| lib.watches.get(&(sub.to_string(), true, e.id)))
        .collect();
    let last_done = rows.iter().rposition(|w| w.is_some_and(|w| w.completed));
    let touched = rows.iter().any(Option::is_some);
    // Next up follows the latest finished episode; an early gap is not it.
    let next = match last_done {
        Some(i) if i + 1 < rows.len() => Some(i + 1),
        Some(_) => None,
        None => Some(0),
    };
    View {
        watched: last_done.is_some() && next.is_none(),
        progress: next.and_then(|i| rows[i]).and_then(Watch::fraction),
        last_played: rows.iter().flatten().filter_map(|w| w.at).max(),
        started: last_done.is_some() || rows.iter().flatten().any(|w| w.position > 0),
        next,
        touched,
    }
}

/// The body of the recommender's `/tonight` for this room.
fn rank_request(
    lib: &Library,
    titles: &[&Title],
    room: &[String],
    clock: &Clock,
    n: usize,
) -> Value {
    let candidates: Vec<Value> = titles
        .iter()
        .map(|t| {
            let views: Vec<View> = room.iter().map(|m| view(lib, t, m)).collect();
            let mut members = serde_json::Map::new();
            for (sub, v) in room.iter().zip(&views) {
                if !v.touched && t.kind == Kind::Movie {
                    continue;
                }
                let ep = v.next.map(|i| &t.episodes[i]);
                members.insert(
                    sub.clone(),
                    json!({
                        "watched": v.watched,
                        "progress": v.progress,
                        "last_played": v.last_played,
                        "started": v.started,
                        "season": ep.map(|e| e.season),
                        "episode": ep.map(|e| e.episode),
                    }),
                );
            }
            let duration = match t.movie {
                Some((_, d)) => d,
                // The room's episode is its furthest-behind member's.
                None => views
                    .iter()
                    .filter_map(|v| v.next)
                    .min()
                    .and_then(|i| t.episodes[i].duration),
            };
            json!({
                "tmdb_id": t.tmdb_id,
                "kind": t.kind,
                "added_at": t.added_at,
                "runtime_min": duration.filter(|d| *d > 0).map(|d| d as f64 / 60.0),
                "members": members,
            })
        })
        .collect();
    json!({
        "members": room,
        "candidates": candidates,
        "local_hour": clock.hour,
        "local_minute": clock.minute,
        "weekday": clock.weekday,
        "now": clock.now,
        "n": n,
    })
}

/// `now` on the household's wall clock. `tz` is JavaScript's
/// `getTimezoneOffset()`: minutes behind UTC. The server's own zone when the
/// client sent none, or nonsense.
fn local(now: chrono::DateTime<chrono::Utc>, tz: Option<i64>) -> chrono::NaiveDateTime {
    match tz.filter(|m| (-14 * 60..=14 * 60).contains(m)) {
        Some(minutes) => (now - chrono::Duration::minutes(minutes)).naive_utc(),
        None => now.with_timezone(&chrono::Local).naive_local(),
    }
}

/// The date the evening began: before 05:00 belongs to the night before.
fn evening(now: chrono::DateTime<chrono::Utc>, tz: Option<i64>) -> chrono::NaiveDate {
    (local(now, tz) - chrono::Duration::hours(5)).date()
}

/// The household's wall clock.
#[derive(Clone, Copy, Debug)]
pub struct Clock {
    pub now: i64,
    pub hour: u32,
    pub minute: u32,
    /// 0 = Monday.
    pub weekday: u32,
}

impl Clock {
    pub fn at(now: chrono::DateTime<chrono::Utc>, tz: Option<i64>) -> Clock {
        use chrono::{Datelike, Timelike};
        let local = local(now, tz);
        Clock {
            now: now.timestamp(),
            hour: local.hour(),
            minute: local.minute(),
            weekday: local.weekday().num_days_from_monday(),
        }
    }
}

// --- the row -----------------------------------------------------------------

#[derive(Deserialize)]
struct Ranked {
    items: Vec<RankedItem>,
}

#[derive(Deserialize)]
struct RankedItem {
    tmdb_id: i64,
    kind: Kind,
    score: f64,
    reason: String,
    #[serde(default)]
    resume: bool,
    #[serde(default)]
    season: Option<i64>,
    #[serde(default)]
    episode: Option<i64>,
}

/// What a card needs to show the title and start it.
fn card(
    lib: &Library,
    t: &Title,
    room: &[String],
    episode: Option<(i64, i64)>,
    reason: &str,
    score: Option<f64>,
    resume: bool,
) -> Option<Value> {
    let me = &room[0];
    let (media_kind, media_id, duration, season, number) = match t.movie {
        Some((id, d)) => ("movie", id, d, None, None),
        None => {
            let by_number = episode
                .and_then(|(s, e)| t.episodes.iter().find(|x| x.season == s && x.episode == e));
            let ep = by_number.or_else(|| {
                room.iter()
                    .filter_map(|m| view(lib, t, m).next)
                    .min()
                    .map(|i| &t.episodes[i])
            })?;
            (
                "episode",
                ep.id,
                ep.duration,
                Some(ep.season),
                Some(ep.episode),
            )
        }
    };
    // Playback saves to, and so resumes from, the caller's own position.
    let position = lib
        .watches
        .get(&(me.clone(), media_kind == "episode", media_id))
        .filter(|w| !w.completed && w.fraction().is_none_or(|p| p < FINISHED_AT))
        .map_or(0, |w| w.position);
    Some(json!({
        "kind": t.kind,
        "tmdbId": t.tmdb_id,
        "title": t.title,
        "year": t.year,
        "posterPath": t.poster_path,
        "reason": reason,
        "score": score,
        "resume": resume || position > 0,
        "play": {
            "mediaKind": media_kind,
            "mediaId": media_id,
            "season": season,
            "episode": number,
            "positionSecs": position,
            "durationSecs": duration,
        },
    }))
}

/// "Recently added, unwatched": what nobody in the room has finished, newest
/// add first.
fn fallback(lib: &Library, titles: &[&Title], room: &[String], n: usize) -> Vec<Value> {
    let mut fresh: Vec<&&Title> = titles
        .iter()
        .filter(|t| room.iter().all(|m| !view(lib, t, m).watched))
        .collect();
    fresh.sort_by(|a, b| {
        b.added_at
            .cmp(&a.added_at)
            .then(a.tmdb_id.cmp(&b.tmdb_id))
            .then((a.kind == Kind::Tv).cmp(&(b.kind == Kind::Tv)))
    });
    fresh
        .into_iter()
        .filter_map(|t| card(lib, t, room, None, "recently added", None, false))
        .take(n)
        .collect()
}

fn param<'a>(q: &'a [(String, String)], key: &str) -> Option<&'a str> {
    q.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
}

async fn row(
    State(st): State<AppState>,
    auth::RequireAuth(p): auth::RequireAuth,
    headers: HeaderMap,
    Query(q): Query<Vec<(String, String)>>,
) -> Response {
    let asked: Option<Vec<String>> = param(&q, "members").map(|m| {
        m.split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from)
            .collect()
    });
    let people = household(&st, &p).await;
    let room = match room(&st, &p, &people, asked.as_deref()).await {
        Ok(r) => r,
        Err(res) => return res,
    };
    let room_ids: Vec<String> = room.iter().map(|sub| handle(&st, sub)).collect();
    let n = param(&q, "n")
        .and_then(|v| v.parse::<usize>().ok())
        .map_or(DEFAULT_N, |n| n.clamp(1, MAX_N));
    let tz = param(&q, "tz").and_then(|v| v.parse::<i64>().ok());
    let reply = |items: Vec<Value>, source: &str| {
        axum::Json(json!({
            "items": items,
            "source": source,
            "room": room_ids,
            "household": people,
        }))
        .into_response()
    };

    let db = match st.config.use_media_core {
        true => st.suggestions.media_db.get(&st.config.media_db_path).await,
        false => None,
    };
    let Some(db) = db else {
        tracing::info!(event = "tonight", path = "no_library", room = room.len());
        return reply(vec![], "none");
    };
    let lib = match load_library(&db, &room).await {
        Ok(lib) => lib,
        Err(e) => {
            tracing::warn!(event = "tonight", path = "library_error", error = %e);
            return reply(vec![], "none");
        }
    };
    let caps = caps(&st, &p, &room).await;
    let titles: Vec<&Title> = lib
        .titles
        .iter()
        .filter(|t| {
            caps.iter()
                .all(|cap| rating_allowed(t.content_rating.as_deref(), Some(cap)))
        })
        .collect();

    if !st.config.use_local_recommender {
        let items = fallback(&lib, &titles, &room, n);
        tracing::info!(
            event = "tonight",
            path = "fallback",
            why = "recommender_disabled",
            room = room.len(),
            candidates = titles.len(),
            returned = items.len()
        );
        return reply(items, "recent");
    }
    let clock = Clock::at(chrono::Utc::now(), tz);
    let body = rank_request(&lib, &titles, &room, &clock, n);
    let caller = Caller::new(&p, &headers);
    let started = std::time::Instant::now();
    let ranked: Result<Ranked, _> =
        recommender::post_json(&st, "/tonight", &body, Some(&caller), RANK_TIMEOUT).await;
    let elapsed_ms = started.elapsed().as_millis() as u64;
    match ranked {
        Ok(ranked) => {
            let by_key: HashMap<(Kind, i64), &Title> =
                titles.iter().map(|t| ((t.kind, t.tmdb_id), *t)).collect();
            let items: Vec<Value> = ranked
                .items
                .iter()
                .filter_map(|it| {
                    let t = by_key.get(&(it.kind, it.tmdb_id))?;
                    let ep = it.season.zip(it.episode);
                    card(&lib, t, &room, ep, &it.reason, Some(it.score), it.resume)
                })
                .collect();
            tracing::info!(
                event = "tonight",
                path = "recommender",
                room = room.len(),
                candidates = titles.len(),
                returned = items.len(),
                elapsed_ms
            );
            reply(items, "recommender")
        }
        Err(e) => {
            let items = fallback(&lib, &titles, &room, n);
            tracing::warn!(
                event = "tonight",
                path = "fallback",
                why = "recommender_error",
                error = %e.message,
                status = e.status,
                room = room.len(),
                candidates = titles.len(),
                returned = items.len(),
                elapsed_ms
            );
            reply(items, "recent")
        }
    }
}

// --- events ------------------------------------------------------------------

/// A card in the row started playback.
async fn event(
    State(st): State<AppState>,
    auth::RequireAuth(p): auth::RequireAuth,
    body: Body,
) -> Response {
    let raw = match auth::json_body(body, EVENT_BODY_LIMIT).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let int = |k: &str| raw.get(k).and_then(Value::as_i64);
    let kind = match raw.get("kind").and_then(Value::as_str) {
        Some(k @ ("movie" | "tv")) => k,
        _ => return err(StatusCode::BAD_REQUEST, "invalid_kind"),
    };
    let media_kind = match raw.get("mediaKind").and_then(Value::as_str) {
        Some(k @ ("movie" | "episode")) => k,
        _ => return err(StatusCode::BAD_REQUEST, "invalid_mediaKind"),
    };
    let (Some(tmdb_id), Some(media_id)) = (
        int("tmdbId").filter(|n| *n > 0),
        int("mediaId").filter(|n| *n > 0),
    ) else {
        return err(StatusCode::BAD_REQUEST, "invalid_id");
    };
    let asked: Option<Vec<String>> = raw.get("room").and_then(Value::as_array).map(|a| {
        a.iter()
            .filter_map(Value::as_str)
            .map(String::from)
            .collect()
    });
    let people = household(&st, &p).await;
    let room = match room(&st, &p, &people, asked.as_deref()).await {
        Ok(r) => r,
        Err(res) => return res,
    };
    let source = raw
        .get("source")
        .and_then(Value::as_str)
        .filter(|s| matches!(*s, "recommender" | "recent"))
        .unwrap_or("unknown");
    let now = chrono::Utc::now();
    let tz = int("tz");
    let line = json!({
        "ts": now.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        "event": "row_play",
        "sub": p.session.sub,
        "room": room,
        "kind": kind,
        "tmdb_id": tmdb_id,
        "media_kind": media_kind,
        "media_id": media_id,
        "rank": int("rank").filter(|r| (0..1000).contains(r)),
        "source": source,
        "evening": evening(now, tz).to_string(),
    });
    if let Err(e) = st.tonight.events.append(&line.to_string()).await {
        tracing::warn!(event = "tonight", error = %e, "row event not stored");
        return err(StatusCode::INTERNAL_SERVER_ERROR, "event_not_stored");
    }
    ok()
}

/// Every playback grant for a movie or episode, wherever it started: the
/// denominator for the row's share of evening sessions. Never fails the grant.
pub fn playback_started(st: &AppState, sub: &str, media_kind: &str, media_id: &str) {
    if media_kind != "movie" && media_kind != "episode" {
        return;
    }
    let line = json!({
        "ts": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        "event": "playback_start",
        "sub": sub,
        "media_kind": media_kind,
        "media_id": media_id.parse::<i64>().ok(),
    });
    let st = st.clone();
    tokio::spawn(async move {
        if let Err(e) = st.tonight.events.append(&line.to_string()).await {
            tracing::warn!(event = "tonight", error = %e, "playback start not stored");
        }
    });
}

// --- the live measure ----------------------------------------------------------

/// Local hour at which an evening opens; it closes at 05:00.
const EVENING_FROM: u32 = 17;
/// How far a `row_play` may lie before and after the `playback_start` it
/// caused. The grant answers once the stream is ready, and the two requests
/// leave the browser together, so either line can be written first.
const ROW_PLAY_BEFORE_SECS: i64 = 5 * 60;
const ROW_PLAY_AFTER_SECS: i64 = 30;

/// The share of evening sessions that started from the Tonight row.
///
/// An *evening session* is one member's evening with at least one playback in
/// it: an evening runs from 17:00 to 05:00 on the household's clock and is
/// named after the day it began, and everything the member plays in it is the
/// same session. Its *start* is the first movie or episode granted to that
/// member that evening; a player that was already rolling into another episode
/// at 17:00 counts as starting then. The session *started from the row* when
/// that same member pressed play on that same movie or episode in the Tonight
/// row, within five minutes before the grant (or half a minute after it: the
/// two lines race). A row play later in the evening does not count, and neither
/// does one whose playback was never granted. Only the member who pressed play
/// has a session: nobody else in the room is known to the play log.
///
/// Evenings that opened within the last `window_days` count, tonight's too: its
/// start is settled as soon as it happens. `share` and its 95% Wilson interval
/// are null while there are no sessions.
#[derive(Debug, PartialEq, Serialize)]
pub struct LiveShare {
    pub window_days: i64,
    pub evening_sessions: usize,
    pub started_from_row: usize,
    pub share: Option<f64>,
    pub lo: Option<f64>,
    pub hi: Option<f64>,
}

#[derive(Deserialize)]
struct LogLine {
    ts: chrono::DateTime<chrono::Utc>,
    event: String,
    sub: String,
    media_kind: String,
    media_id: Option<i64>,
}

/// The 95% Wilson score interval of `k` successes in `n` trials.
fn wilson(k: usize, n: usize) -> Option<(f64, f64)> {
    if n == 0 {
        return None;
    }
    const Z: f64 = 1.959_964;
    let (n, p) = (n as f64, k as f64 / n as f64);
    let mid = p + Z * Z / (2.0 * n);
    let half = Z * (p * (1.0 - p) / n + Z * Z / (4.0 * n * n)).sqrt();
    let scale = 1.0 + Z * Z / n;
    Some((
        ((mid - half) / scale).max(0.0),
        ((mid + half) / scale).min(1.0),
    ))
}

/// [`LiveShare`] over log `lines`, in any order. Unreadable lines are skipped.
fn share_of(
    lines: &[String],
    now: chrono::DateTime<chrono::Utc>,
    tz: Option<i64>,
    window_days: i64,
) -> LiveShare {
    use chrono::Timelike;
    let opens = local(now, tz) - chrono::Duration::days(window_days);
    let mut firsts: HashMap<(String, chrono::NaiveDate), LogLine> = HashMap::new();
    let mut row_plays: Vec<LogLine> = Vec::new();
    for line in lines
        .iter()
        .filter_map(|l| serde_json::from_str::<LogLine>(l).ok())
    {
        match line.event.as_str() {
            "row_play" => row_plays.push(line),
            "playback_start" => {
                let day = evening(line.ts, tz);
                let opened = day.and_hms_opt(EVENING_FROM, 0, 0).expect("a valid hour");
                let hour = local(line.ts, tz).hour();
                if (5..EVENING_FROM).contains(&hour) || opened < opens {
                    continue;
                }
                let key = (line.sub.clone(), day);
                if firsts.get(&key).is_none_or(|f| line.ts < f.ts) {
                    firsts.insert(key, line);
                }
            }
            _ => {}
        }
    }
    let from_row = |start: &LogLine| {
        row_plays.iter().any(|r| {
            let lead = (start.ts - r.ts).num_seconds();
            r.sub == start.sub
                && r.media_kind == start.media_kind
                && r.media_id.is_some()
                && r.media_id == start.media_id
                && (-ROW_PLAY_AFTER_SECS..=ROW_PLAY_BEFORE_SECS).contains(&lead)
        })
    };
    let (n, k) = (
        firsts.len(),
        firsts.values().filter(|f| from_row(f)).count(),
    );
    let ci = wilson(k, n);
    LiveShare {
        window_days,
        evening_sessions: n,
        started_from_row: k,
        share: (n > 0).then(|| k as f64 / n as f64),
        lo: ci.map(|c| c.0),
        hi: ci.map(|c| c.1),
    }
}

/// The live measure over the event log (the rotated file included). `tz` as
/// in [`local`].
pub async fn live_share(st: &AppState, window_days: i64, tz: Option<i64>) -> LiveShare {
    let log = &st.tonight.events;
    let mut lines = log.tail(log.path().into(), usize::MAX).await;
    lines.extend(log.tail(log.rotated(), usize::MAX).await);
    share_of(&lines, chrono::Utc::now(), tz, window_days)
}

// --- watch history -> the recommender ----------------------------------------

/// Where the reconcile has got to in (watched at, sub, kind, tmdb id) order.
/// It lives in memory: a restart replays history, which the recommender
/// ignores row by row (and which refills an emptied exchange.db).
#[derive(Clone, Debug, PartialEq)]
pub struct Cursor(i64, String, String, i64);

impl Default for Cursor {
    fn default() -> Self {
        Cursor(-1, String::new(), String::new(), 0)
    }
}

#[derive(Debug, Default, PartialEq)]
pub struct Pass {
    /// Rows the recommender accepted (new or already known).
    pub sent: usize,
    /// Rows of subs that are no longer members.
    pub skipped: usize,
    /// The page was full: more history is waiting.
    pub full: bool,
}

/// The same 40% bar as the live signal (`proxy::media::watch_qualified`).
const QUALIFIED: &str = "(w.completed = 1 OR (w.duration_secs > 0 \
                         AND w.position_secs >= 0.4 * w.duration_secs))";

/// Send the next page of finished titles to the recommender. The cursor only
/// moves when the whole page was delivered.
pub async fn reconcile_once(st: &AppState, cursor: &mut Cursor) -> Result<Pass, String> {
    let Some(db) = st.suggestions.media_db.get(&st.config.media_db_path).await else {
        return Err("media.db unavailable".into());
    };
    let sql = format!(
        "WITH q AS ( \
           SELECT COALESCE(CAST(strftime('%s', w.watched_at) AS INTEGER), 0) AS at, \
                  w.sub AS sub, 'movie' AS kind, m.tmdb_id AS tmdb_id \
           FROM media_watch_state w JOIN movies m ON m.id = w.media_id \
           WHERE w.media_kind = 'movie' AND m.tmdb_id > 0 AND {QUALIFIED} \
           UNION ALL \
           SELECT COALESCE(MAX(CAST(strftime('%s', w.watched_at) AS INTEGER)), 0), \
                  w.sub, 'tv', s.tmdb_id \
           FROM media_watch_state w JOIN episodes e ON e.id = w.media_id \
                JOIN shows s ON s.id = e.show_id \
           WHERE w.media_kind = 'episode' AND s.tmdb_id > 0 AND {QUALIFIED} \
           GROUP BY w.sub, s.tmdb_id) \
         SELECT at, sub, kind, tmdb_id FROM q \
         WHERE (at, sub, kind, tmdb_id) > (?, ?, ?, ?) \
         ORDER BY at, sub, kind, tmdb_id LIMIT ?"
    );
    let rows: Vec<(i64, String, String, i64)> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(cursor.0)
        .bind(&cursor.1)
        .bind(&cursor.2)
        .bind(cursor.3)
        .bind(BACKFILL_PAGE)
        .fetch_all(&db)
        .await
        .map_err(|e| e.to_string())?;
    let mut pass = Pass {
        full: rows.len() as i64 == BACKFILL_PAGE,
        ..Pass::default()
    };
    let Some(last) = rows.last().cloned() else {
        return Ok(pass);
    };
    let mut by_sub: Vec<(String, Vec<Value>)> = Vec::new();
    for (at, sub, kind, tmdb_id) in rows {
        let ts = chrono::DateTime::from_timestamp(at, 0)
            .filter(|_| at > 0)
            .map(|t| t.to_rfc3339_opts(chrono::SecondsFormat::Secs, true));
        let item = json!({ "kind": kind, "tmdb_id": tmdb_id, "ts": ts });
        match by_sub.iter_mut().find(|(s, _)| *s == sub) {
            Some((_, items)) => items.push(item),
            None => by_sub.push((sub, vec![item])),
        }
    }
    let mut known: HashSet<String> = HashSet::new();
    for (sub, _) in &by_sub {
        let status = auth::member_status(&st.auth.pool, &st.config.auth.admin_subs, sub)
            .await
            .map_err(|e| e.to_string())?;
        if status == auth::members::MemberStatus::Allowed {
            known.insert(sub.clone());
        }
    }
    for (sub, items) in by_sub {
        if !known.contains(&sub) {
            pass.skipped += items.len();
            continue;
        }
        // The recommender binds a write to the principal it names.
        let principal = auth::Principal {
            session: auth::session::Session {
                auth_mode: sub
                    .split(':')
                    .next()
                    .and_then(auth::AuthMode::parse)
                    .unwrap_or(auth::AuthMode::Local),
                username: String::new(),
                role: auth::Role::User,
                sub: sub.clone(),
                plex_auth_token: None,
            },
            device: None,
            login_id: None,
        };
        let caller = Caller {
            principal,
            req_id: None,
        };
        let n = items.len();
        let body = json!({ "sub": sub, "items": items });
        let _: Value = recommender::post_json(
            st,
            "/tonight/watched",
            &body,
            Some(&caller),
            recommender::SCORE_TIMEOUT,
        )
        .await
        .map_err(|e| e.message)?;
        pass.sent += n;
    }
    *cursor = Cursor(last.0, last.1, last.2, last.3);
    Ok(pass)
}

/// The reconcile loop, when both the library and the recommender are on.
pub fn spawn_reconcile(st: AppState) -> Option<tokio::task::JoinHandle<()>> {
    if !(st.config.use_media_core && st.config.use_local_recommender) {
        return None;
    }
    Some(tokio::spawn(async move {
        tokio::time::sleep(RECONCILE_STARTUP_DELAY).await;
        let mut cursor = Cursor::default();
        loop {
            let wait = match reconcile_once(&st, &mut cursor).await {
                Ok(pass) => {
                    if pass.sent + pass.skipped > 0 {
                        tracing::info!(
                            event = "tonight",
                            sent = pass.sent,
                            skipped = pass.skipped,
                            more = pass.full,
                            "watch history sent to the recommender"
                        );
                    }
                    if pass.full {
                        RECONCILE_FULL_PAGE_DELAY
                    } else {
                        RECONCILE_EVERY
                    }
                }
                Err(e) => {
                    tracing::warn!(event = "tonight", error = %e, "watch history reconcile failed");
                    RECONCILE_EVERY
                }
            };
            tokio::time::sleep(wait).await;
        }
    }))
}

#[cfg(test)]
mod tests;
