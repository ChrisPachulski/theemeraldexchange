//! POST /api/admin/import/jellyfin: bring members' watch state, resume
//! positions and favourites over from a Jellyfin server.
//!
//! A route, where the Plex import is a command: Jellyfin is read over HTTP
//! with a key an administrator types, and favourites go to the watchlist,
//! which the running server holds in memory. Matching and writing watch state
//! are media_core::plex_import's.
//!
//! Who writes media.db depends on the install. Where this process may write it
//! (one container, the single program), it does. Where it may only read it
//! (five containers), media-core makes the backup and writes each member's
//! history, by the same rules (`media_core::plex_import::Handover`).
//!
//! Without `"apply": true` it only reports. Whose history goes to whom is
//! never guessed: every pair is named in the request. The key is used for this
//! one request; it is not stored, logged or sent back.

use std::collections::HashSet;
use std::path::Path;
use std::time::Duration;

use axum::body::Body;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use chrono::Utc;
use emerald_fetch::{InternalFetcher, Url};
use media_core::plex_import::{self as import, jellyfin, matching::Library};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::sqlite::SqliteConnectOptions;
use sqlx::{ConnectOptions, Connection, SqliteConnection};

use crate::AppState;
use crate::routes::err;
use crate::stores::Kind;

const BODY_LIMIT: usize = 64 * 1024;
const PAGE: usize = 500;
/// 500,000 items of one kind: no household's library, so a server that ignores
/// `startIndex` ends here.
const MAX_PAGES: usize = 1000;
const PAGE_BYTES: usize = 32 * 1024 * 1024;
const PAGE_TIMEOUT: Duration = Duration::from_secs(60);
const BACKUP_PREFIX: &str = "pre-jellyfin-import";
const BACKUPS_KEPT: usize = 5;

/// One import at a time: two would back up and write over each other.
static RUNNING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

pub fn router() -> Router<AppState> {
    Router::new().route("/api/admin/import/jellyfin", post(run))
}

#[derive(Deserialize)]
struct Ask {
    base_url: String,
    api_key: String,
    #[serde(default)]
    users: Vec<Pair>,
    #[serde(default)]
    apply: bool,
    /// Also carry titles left half-played over 16 weeks ago.
    #[serde(default)]
    old_positions: bool,
}

#[derive(Deserialize)]
struct Pair {
    /// A Jellyfin user's name or id.
    jellyfin: String,
    /// The `sub` of a member here.
    member: String,
}

#[derive(Serialize)]
struct Member {
    sub: String,
    name: String,
}

/// Who changes media.db.
#[derive(Clone, Copy, PartialEq)]
enum Writer {
    Nobody,
    ThisProcess,
    MediaCore,
}

struct Chosen {
    user: jellyfin::User,
    sub: String,
    matched: jellyfin::Matched,
}

fn bad(code: &str) -> Response {
    err(StatusCode::BAD_REQUEST, code)
}

fn media_db(e: sqlx::Error) -> Response {
    tracing::error!(event = "jellyfin_import", "media.db: {e}");
    err(StatusCode::SERVICE_UNAVAILABLE, "media_db_unavailable")
}

async fn run(
    State(st): State<AppState>,
    _admin: auth::RequireAdmin,
    body: Body,
) -> Result<Response, Response> {
    let body = auth::json_body(body, BODY_LIMIT).await?;
    // serde's own message could quote the key.
    let ask: Ask = serde_json::from_value(body).map_err(|_| bad("invalid_body"))?;
    let base = base_url(&ask.base_url).ok_or_else(|| bad("invalid_base_url"))?;
    let key_ok = (1..=256).contains(&ask.api_key.len())
        && ask
            .api_key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'));
    if !key_ok {
        return Err(bad("invalid_api_key"));
    }
    if ask.apply && ask.users.is_empty() {
        return Err(bad("users_required"));
    }
    let running = RUNNING
        .try_lock()
        .map_err(|_| err(StatusCode::CONFLICT, "import_running"))?;
    // On its own task: a caller that hangs up must not stop it between the
    // members.
    let task = tokio::spawn(async move {
        let _running = running;
        import(&st, &ask, &base).await
    });
    match task.await {
        Ok(done) => done,
        Err(_) => Err(err(StatusCode::INTERNAL_SERVER_ERROR, "internal")),
    }
}

/// The server's address, without a trailing slash. It may sit under a path.
fn base_url(raw: &str) -> Option<String> {
    let url = Url::parse(raw.trim()).ok()?;
    let plain = matches!(url.scheme(), "http" | "https")
        && url.host_str().is_some()
        && url.username().is_empty()
        && url.password().is_none()
        && url.query().is_none()
        && url.fragment().is_none();
    plain.then(|| url.as_str().trim_end_matches('/').to_string())
}

async fn import(st: &AppState, ask: &Ask, base: &str) -> Result<Response, Response> {
    let members = members(st).await?;
    let server = Jellyfin {
        http: st.upstream.service(base),
        base,
        auth: format!("MediaBrowser Token=\"{}\"", ask.api_key),
    };
    let users: Vec<jellyfin::User> = server.get("/Users", &[]).await?;
    let pairs = pairs(&ask.users, &users, &members)?;

    let mut conn = open(&st.config.media_db_path, !ask.apply).await?;
    let library = Library::load(&mut conn).await.map_err(media_db)?;
    let mut chosen = Vec::new();
    for (user, sub) in pairs {
        let items = server.items(&user.id).await?;
        let matched = jellyfin::match_items(&mut conn, &library, &items)
            .await
            .map_err(media_db)?;
        chosen.push(Chosen { user, sub, matched });
    }

    let opts = import::Options {
        now: Utc::now(),
        old_positions: ask.old_positions,
    };
    let writer = match ask.apply {
        true => writer(st, &mut conn).await?,
        false => Writer::Nobody,
    };
    let backup = match writer {
        Writer::Nobody => None,
        Writer::ThisProcess => Some(back_up(st, &mut conn).await?),
        Writer::MediaCore => Some(back_up_there(st).await?),
    };
    let mut results: Vec<Value> = Vec::new();
    for c in &chosen {
        let (sub, history) = (&c.sub, &c.matched.history);
        let done = async {
            let sum = match writer {
                Writer::Nobody => import::preview_watch(&mut conn, sub, history, &opts)
                    .await
                    .map_err(|e| e.to_string())?,
                Writer::ThisProcess => {
                    import::apply_watch(&mut conn, sub, history, &library.durations, &opts)
                        .await
                        .map_err(|e| e.to_string())?
                }
                Writer::MediaCore => {
                    let member = import::Handover::new(sub, history, opts.old_positions);
                    media_core_step(st, "watch", &member).await?
                }
            };
            let (added, already) = watchlist(st, sub, &c.matched.favorites, ask.apply).await?;
            Ok::<_, String>((sum, added, already))
        };
        let (sum, added, already) = match done.await {
            Ok(done) => done,
            Err(e) => {
                tracing::error!(event = "jellyfin_import", "{sub}: {e}");
                // Members before this one are done; running it again finishes.
                let body = json!({
                    "error": "import_stopped",
                    "stopped_at": sub,
                    "applied": ask.apply,
                    "backup": backup,
                    "results": results,
                });
                return Err((StatusCode::INTERNAL_SERVER_ERROR, Json(body)).into_response());
            }
        };
        results.push(json!({
            "jellyfin_user": c.user.name,
            "member": sub,
            "watch": {
                "titles": history.titles,
                "matched": history.found(),
                "mark_watched": sum.watched,
                "resume": sum.resume,
                "already_imported": sum.already,
                "kept_newer_here": sum.kept,
                "old_positions_left_out": sum.old_positions,
            },
            "watchlist": { "add": added, "already_there": already },
            "unmatched": c.matched.unmatched,
        }));
    }
    let _ = conn.close().await;
    let listed: Vec<Value> = users
        .iter()
        .map(|u| {
            let to = chosen.iter().find(|c| c.user.id == u.id).map(|c| &c.sub);
            json!({ "id": u.id, "name": u.name, "member": to })
        })
        .collect();
    Ok(Json(json!({
        "applied": ask.apply,
        "backup": backup,
        "jellyfin_users": listed,
        "members": members,
        "results": results,
    }))
    .into_response())
}

/// Who may receive a history: active members, and owners by ADMIN_SUBS who
/// have not signed in yet.
async fn members(st: &AppState) -> Result<Vec<Member>, Response> {
    let rows = auth::members::list(&st.auth.pool).await.map_err(|e| {
        tracing::error!(event = "jellyfin_import", "members: {e}");
        err(StatusCode::INTERNAL_SERVER_ERROR, "internal")
    })?;
    let owners = &st.config.auth.admin_subs;
    let mut out: Vec<Member> = rows
        .into_iter()
        .filter(|m| m.revoked_at.is_none() || owners.contains(&m.sub))
        .map(|m| Member {
            name: m.display_name.unwrap_or_else(|| m.sub.clone()),
            sub: m.sub,
        })
        .collect();
    for sub in owners {
        if !out.iter().any(|m| m.sub == *sub) {
            out.push(Member {
                sub: sub.clone(),
                name: sub.clone(),
            });
        }
    }
    Ok(out)
}

#[allow(clippy::result_large_err)]
fn pairs(
    asked: &[Pair],
    users: &[jellyfin::User],
    members: &[Member],
) -> Result<Vec<(jellyfin::User, String)>, Response> {
    let (mut from, mut to) = (HashSet::new(), HashSet::new());
    let mut out = Vec::new();
    for pair in asked {
        let name = pair.jellyfin.trim().to_lowercase();
        let user = users
            .iter()
            .find(|u| u.id.to_lowercase() == name)
            .or_else(|| users.iter().find(|u| u.name.to_lowercase() == name))
            .ok_or_else(|| bad("unknown_jellyfin_user"))?;
        if !members.iter().any(|m| m.sub == pair.member) {
            return Err(bad("unknown_member"));
        }
        if !from.insert(&user.id) {
            return Err(bad("jellyfin_user_named_twice"));
        }
        // Two people's histories are not mixed.
        if !to.insert(&pair.member) {
            return Err(bad("member_named_twice"));
        }
        out.push((user.clone(), pair.member.clone()));
    }
    Ok(out)
}

async fn open(path: &str, read_only: bool) -> Result<SqliteConnection, Response> {
    let mut conn = SqliteConnectOptions::new()
        .filename(path)
        .read_only(read_only)
        .create_if_missing(false)
        .busy_timeout(Duration::from_secs(30))
        .connect()
        .await
        .map_err(media_db)?;
    let schema: i64 = sqlx::query_scalar("SELECT COALESCE(MAX(version), 0) FROM schema_migrations")
        .fetch_one(&mut conn)
        .await
        .map_err(media_db)?;
    if schema != media_core::SCHEMA_VERSION {
        return Err(err(StatusCode::CONFLICT, "media_db_other_version"));
    }
    Ok(conn)
}

/// This process if it can write media.db, else media-core if there is one.
async fn writer(st: &AppState, conn: &mut SqliteConnection) -> Result<Writer, Response> {
    let probe = async {
        let mut tx = conn.begin().await?;
        // Not BEGIN IMMEDIATE: on a file it may only read, SQLite quietly
        // makes that a read transaction. A write is refused, changed rows or
        // not.
        sqlx::query("UPDATE schema_migrations SET version = version WHERE 0")
            .execute(&mut *tx)
            .await?;
        tx.rollback().await
    };
    let Err(e): Result<(), sqlx::Error> = probe.await else {
        return Ok(Writer::ThisProcess);
    };
    if st.config.use_media_core {
        return Ok(Writer::MediaCore);
    }
    tracing::error!(event = "jellyfin_import", "media.db is not writable: {e}");
    Err(err(StatusCode::CONFLICT, "media_db_not_writable"))
}

/// One step of the import in media-core, and its answer.
async fn media_core_step<T: serde::de::DeserializeOwned>(
    st: &AppState,
    step: &str,
    body: &impl Serialize,
) -> Result<T, String> {
    let body = serde_json::to_string(body).map_err(|e| e.to_string())?;
    let sent = crate::proxy::import_step(st, step, body).await;
    let res = sent
        .map_err(|r| format!("media-core {step}: {}", r.status()))?
        .ok_or_else(|| format!("media-core {step}: no answer"))?;
    let status = res.status();
    if !status.is_success() {
        return Err(format!("media-core {step}: HTTP {status}"));
    }
    res.json()
        .await
        .map_err(|e| format!("media-core {step}: {}", e.without_url()))
}

async fn back_up_there(st: &AppState) -> Result<String, Response> {
    #[derive(Deserialize)]
    struct Done {
        backup: String,
    }
    match media_core_step::<Done>(st, "backup", &json!({})).await {
        Ok(done) => Ok(done.backup),
        Err(e) => {
            tracing::error!(event = "jellyfin_import", "{e}");
            Err(err(StatusCode::INTERNAL_SERVER_ERROR, "backup_failed"))
        }
    }
}

async fn back_up(st: &AppState, conn: &mut SqliteConnection) -> Result<String, Response> {
    let dir = Path::new(&st.config.db_backup_dir);
    media_core::backup::snapshot(conn, dir, BACKUP_PREFIX, BACKUPS_KEPT, Utc::now())
        .await
        .map(|file| file.display().to_string())
        .map_err(|e| {
            tracing::error!(event = "jellyfin_import", "backup: {e}");
            err(StatusCode::INTERNAL_SERVER_ERROR, "backup_failed")
        })
}

/// The favourites missing from `sub`'s watchlist (added when `apply`), and how
/// many were there.
async fn watchlist(
    st: &AppState,
    sub: &str,
    favorites: &[jellyfin::Favorite],
    apply: bool,
) -> Result<(Vec<Value>, usize), String> {
    let store = &st.stores.watchlist;
    let have = store.user(sub).await.map_err(|e| e.to_string())?;
    let mut added = Vec::new();
    for f in favorites {
        let (kind, list) = match f.show {
            true => (Kind::Tv, &have.tv),
            false => (Kind::Movie, &have.movie),
        };
        let id = f.id.unsigned_abs();
        if list.iter().any(|e| e.id == id) {
            continue;
        }
        if apply {
            store
                .upsert(sub, kind, id, &f.title, f.poster_path.as_deref())
                .await
                .map_err(|e| e.to_string())?;
        }
        added.push(json!({ "kind": kind, "id": id, "title": f.title }));
    }
    let already = favorites.len() - added.len();
    Ok((added, already))
}

struct Jellyfin<'a> {
    /// Reaches this one origin.
    http: InternalFetcher,
    base: &'a str,
    auth: String,
}

impl Jellyfin<'_> {
    async fn get<T: serde::de::DeserializeOwned>(
        &self,
        path: &str,
        query: &[(&str, &str)],
    ) -> Result<T, Response> {
        let gateway = |code| err(StatusCode::BAD_GATEWAY, code);
        let unreachable = |e: emerald_fetch::FetchError| {
            tracing::warn!(event = "jellyfin_import", "{path}: {}", e.without_url());
            gateway("jellyfin_unreachable")
        };
        let res = self
            .http
            .get(format!("{}{path}", self.base))
            .query(query)
            .header("Authorization", self.auth.as_str())
            .header("Accept", "application/json")
            .timeout(PAGE_TIMEOUT)
            .send()
            .await
            .map_err(unreachable)?;
        // 401 is kept for this server's own sign-in.
        match res.status().as_u16() {
            200 => {}
            401 | 403 => return Err(gateway("jellyfin_auth_failed")),
            status => {
                tracing::warn!(event = "jellyfin_import", "{path}: HTTP {status}");
                return Err(gateway("jellyfin_error"));
            }
        }
        let body = emerald_fetch::read_capped(res, PAGE_BYTES)
            .await
            .map_err(unreachable)?;
        serde_json::from_slice(&body).map_err(|e| {
            tracing::warn!(event = "jellyfin_import", "{path}: {e}");
            gateway("jellyfin_bad_answer")
        })
    }

    /// What a user has played, started or marked, and every series they see
    /// (an episode is matched by its series' ids).
    async fn items(&self, user: &str) -> Result<Vec<jellyfin::Item>, Response> {
        let mut out = self.pages(user, "Series", None).await?;
        for (kinds, filter) in [
            ("Movie,Episode", ("isPlayed", "true")),
            ("Movie,Episode", ("filters", "IsResumable")),
            ("Movie,Season,Episode", ("isFavorite", "true")),
        ] {
            out.extend(self.pages(user, kinds, Some(filter)).await?);
        }
        Ok(out)
    }

    async fn pages(
        &self,
        user: &str,
        kinds: &str,
        filter: Option<(&str, &str)>,
    ) -> Result<Vec<jellyfin::Item>, Response> {
        let limit = PAGE.to_string();
        let mut out = Vec::new();
        for _ in 0..MAX_PAGES {
            let start = out.len().to_string();
            let mut query = vec![
                ("userId", user),
                ("recursive", "true"),
                ("includeItemTypes", kinds),
                ("fields", "ProviderIds,DateCreated,Path"),
                ("enableUserData", "true"),
                ("enableImages", "false"),
                ("sortBy", "SortName"),
                ("startIndex", &start),
                ("limit", &limit),
            ];
            query.extend(filter);
            let page: jellyfin::Page = self.get("/Items", &query).await?;
            let empty = page.items.is_empty();
            out.extend(page.items);
            if empty || out.len() >= page.total_record_count {
                return Ok(out);
            }
        }
        Err(err(StatusCode::BAD_GATEWAY, "jellyfin_bad_answer"))
    }
}

#[cfg(test)]
mod tests;
