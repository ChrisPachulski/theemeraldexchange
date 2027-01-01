//! The apps' layout as a server document: which tabs and rows show, in what
//! order and under what title. The Apple TV and iPhone apps fetch it and
//! arrange themselves, so an admin (or a household's agent) changes every
//! screen in the house without a new app build.
//!
//! [`get`], [`set`], [`revert`] and [`history`] are the whole module; the
//! routes only add who is asking. [`set`] validates, so no caller can store a
//! document the apps would misread.
//!
//! Every change is a new revision in server.db (one server is one household),
//! so it travels with that file's backups. The table is created on first use:
//! a server without one has simply never been rearranged.

use std::collections::HashSet;

use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::SqlitePool;

use crate::AppState;
use crate::routes::err;

/// The document version the apps read.
const SCHEMA: u64 = 1;
const MAX_BYTES: usize = 64 * 1024;
const MAX_ENTRIES: usize = 200;
const MAX_TITLE_CHARS: usize = 60;
const MAX_ID_LEN: usize = 64;
/// Revisions kept, the current one included.
const KEEP: i64 = 50;
/// Settings live here: hiding it would lock the household out of them.
const ACCOUNT_TAB: &str = "account";

pub fn router() -> Router<AppState> {
    // Here and not at the top, where `get` is this module's own.
    use axum::routing::{get, post};
    Router::new()
        .route("/api/layout", get(read).put(write))
        .route("/api/layout/history", get(list))
        .route("/api/layout/revert", post(undo))
}

// --- the document -----------------------------------------------------------------

/// Unknown keys are refused, so a misspelt one is an answer and not a change
/// that silently does nothing. Ids are not checked against a list: the apps
/// ignore the ones they do not know.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Layout {
    schema: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    tabs: Option<Vec<Tab>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    home: Option<Page>,
    #[serde(skip_serializing_if = "Option::is_none")]
    movies: Option<Page>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tv: Option<Page>,
    #[serde(skip_serializing_if = "Option::is_none")]
    theme: Option<Theme>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Tab {
    id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    visible: Option<bool>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Page {
    #[serde(skip_serializing_if = "Option::is_none")]
    rows: Option<Vec<Row>>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Row {
    id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    visible: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    title: Option<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Theme {
    #[serde(skip_serializing_if = "Option::is_none")]
    accent: Option<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("schema must be {SCHEMA}")]
    Schema,
    #[error("the document is over {MAX_BYTES} bytes")]
    TooLarge,
    /// A wrong shape, in words an admin or an agent can act on.
    #[error("{0}")]
    Invalid(String),
    #[error("the account tab cannot be hidden: it holds the settings")]
    AccountHidden,
    #[error("revision {0} does not exist or is no longer kept")]
    NoSuchRevision(i64),
    #[error("the layout has been changed since")]
    Moved,
    #[error(transparent)]
    Db(#[from] sqlx::Error),
}

impl Error {
    /// The stable `error` code.
    pub fn code(&self) -> &'static str {
        match self {
            Error::Schema => "unsupported_schema",
            Error::TooLarge => "body_too_large",
            Error::Invalid(_) => "invalid_layout",
            Error::AccountHidden => "account_tab_hidden",
            Error::NoSuchRevision(_) => "revision_not_found",
            Error::Moved => "changed_since",
            Error::Db(_) => "internal",
        }
    }
}

impl IntoResponse for Error {
    fn into_response(self) -> Response {
        let status = match self {
            Error::Db(e) => return auth::Error::from(e).into_response(),
            Error::TooLarge => StatusCode::PAYLOAD_TOO_LARGE,
            Error::NoSuchRevision(_) => StatusCode::NOT_FOUND,
            Error::Moved => StatusCode::CONFLICT,
            _ => StatusCode::BAD_REQUEST,
        };
        let body = json!({ "error": self.code(), "message": self.to_string() });
        (status, Json(body)).into_response()
    }
}

/// The stored text of a valid document.
fn validate(doc: &Value) -> Result<String, Error> {
    if doc.to_string().len() > MAX_BYTES {
        return Err(Error::TooLarge);
    }
    if !doc.is_object() {
        return Err(Error::Invalid("the layout must be a JSON object".into()));
    }
    if doc.get("schema").and_then(Value::as_u64) != Some(SCHEMA) {
        return Err(Error::Schema);
    }
    let layout = Layout::deserialize(doc).map_err(|e| Error::Invalid(e.to_string()))?;

    let tabs = layout.tabs.as_deref().unwrap_or_default();
    check_ids("tabs", tabs.iter().map(|t| t.id.as_str()))?;
    if tabs
        .iter()
        .any(|t| t.id == ACCOUNT_TAB && t.visible == Some(false))
    {
        return Err(Error::AccountHidden);
    }
    let pages = [
        ("home.rows", &layout.home),
        ("movies.rows", &layout.movies),
        ("tv.rows", &layout.tv),
    ];
    for (at, page) in pages {
        let rows = page.as_ref().and_then(|p| p.rows.as_deref());
        let rows = rows.unwrap_or_default();
        check_ids(at, rows.iter().map(|r| r.id.as_str()))?;
        for row in rows {
            if row.title.as_deref().is_some_and(|t| !valid_title(t)) {
                return Err(Error::Invalid(format!(
                    "{at}: the title of {} must be 1 to {MAX_TITLE_CHARS} characters on one line",
                    row.id
                )));
            }
        }
    }
    if let Some(accent) = layout.theme.as_ref().and_then(|t| t.accent.as_deref())
        && !valid_id(accent)
    {
        return Err(Error::Invalid(format!("theme.accent: {BAD_ID}")));
    }
    Ok(serde_json::to_string(&layout).expect("plain structs serialize"))
}

const BAD_ID: &str = "a name is 1 to 64 of a-z, 0-9, dot, underscore and hyphen";

fn valid_id(id: &str) -> bool {
    (1..=MAX_ID_LEN).contains(&id.len())
        && id
            .bytes()
            .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'.' | b'_' | b'-'))
}

fn valid_title(title: &str) -> bool {
    !auth::js_trim(title).is_empty()
        && title.chars().count() <= MAX_TITLE_CHARS
        && !title.chars().any(char::is_control)
}

/// An id listed twice would have two places, so it is refused.
fn check_ids<'a>(at: &str, ids: impl ExactSizeIterator<Item = &'a str>) -> Result<(), Error> {
    if ids.len() > MAX_ENTRIES {
        return Err(Error::Invalid(format!("{at}: over {MAX_ENTRIES} entries")));
    }
    let mut seen = HashSet::new();
    for (i, id) in ids.enumerate() {
        if !valid_id(id) {
            return Err(Error::Invalid(format!("{at}[{i}].id: {BAD_ID}")));
        }
        if !seen.insert(id) {
            return Err(Error::Invalid(format!("{at}: {id} is listed twice")));
        }
    }
    Ok(())
}

// --- the revisions ----------------------------------------------------------------

/// Who made a change.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Actor {
    /// A member, by sub.
    Member(String),
    /// A household's agent, by the name its token was given.
    Agent(String),
}

/// The layout as of `rev`; 0 is the apps' own arrangement.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Current {
    pub rev: i64,
    pub doc: Value,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Revision {
    pub rev: i64,
    /// When, as ISO 8601 in UTC.
    pub at: String,
    pub actor: ActorView,
}

/// An [`Actor`] as the history shows it.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum ActorView {
    /// `name` is the member's current display name, null for an owner who is
    /// named in the configuration only.
    Member {
        sub: String,
        name: Option<String>,
    },
    Agent {
        name: String,
    },
}

fn default_doc() -> Value {
    json!({ "schema": SCHEMA })
}

async fn ensure_table(pool: &SqlitePool) -> Result<(), sqlx::Error> {
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS layout_revisions (rev INTEGER PRIMARY KEY, \
         doc TEXT NOT NULL, actor_kind TEXT NOT NULL CHECK (actor_kind IN ('member', 'agent')), \
         actor TEXT NOT NULL, at TEXT NOT NULL)",
    )
    .execute(pool)
    .await
    .map(drop)
}

fn parse_stored(doc: &str) -> Result<Value, Error> {
    serde_json::from_str(doc).map_err(|e| Error::Db(sqlx::Error::Decode(e.into())))
}

/// The current layout.
pub async fn get(pool: &SqlitePool) -> Result<Current, Error> {
    ensure_table(pool).await?;
    let row: Option<(i64, String)> =
        sqlx::query_as("SELECT rev, doc FROM layout_revisions ORDER BY rev DESC LIMIT 1")
            .fetch_optional(pool)
            .await?;
    Ok(match row {
        Some((rev, doc)) => Current {
            rev,
            doc: parse_stored(&doc)?,
        },
        None => Current {
            rev: 0,
            doc: default_doc(),
        },
    })
}

/// `doc` as it would be stored, when it is valid.
pub fn normalize(doc: &Value) -> Result<Value, Error> {
    parse_stored(&validate(doc)?)
}

/// Validate `doc` and make it the current layout; returns its revision.
pub async fn set(pool: &SqlitePool, actor: &Actor, doc: &Value) -> Result<i64, Error> {
    set_from(pool, actor, doc, None).await
}

/// [`set`], but only while the current revision is `from`, when given.
pub async fn set_from(
    pool: &SqlitePool,
    actor: &Actor,
    doc: &Value,
    from: Option<i64>,
) -> Result<i64, Error> {
    let text = validate(doc)?;
    let (kind, who) = match actor {
        Actor::Member(sub) => ("member", sub),
        Actor::Agent(name) => ("agent", name),
    };
    ensure_table(pool).await?;
    let mut tx = pool.begin().await?;
    // One statement takes the write lock and the number, so two writers never
    // get the same one. The newest row is never pruned, so MAX never falls.
    let rev: i64 = sqlx::query_scalar(
        "INSERT INTO layout_revisions (rev, doc, actor_kind, actor, at) \
         SELECT COALESCE(MAX(rev), 0) + 1, ?, ?, ?, ? FROM layout_revisions RETURNING rev",
    )
    .bind(text)
    .bind(kind)
    .bind(who)
    .bind(auth::now_iso())
    .fetch_one(&mut *tx)
    .await?;
    if from.is_some_and(|from| rev != from + 1) {
        return Err(Error::Moved); // and the insert is rolled back
    }
    sqlx::query("DELETE FROM layout_revisions WHERE rev <= ?")
        .bind(rev - KEEP)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(rev)
}

/// Make a new revision equal to `rev`; returns the new one. Revision 0, the
/// apps' own arrangement, can always be gone back to.
pub async fn revert(pool: &SqlitePool, actor: &Actor, rev: i64) -> Result<i64, Error> {
    if rev == 0 {
        return set(pool, actor, &default_doc()).await;
    }
    ensure_table(pool).await?;
    let doc: Option<String> = sqlx::query_scalar("SELECT doc FROM layout_revisions WHERE rev = ?")
        .bind(rev)
        .fetch_optional(pool)
        .await?;
    let doc = doc.ok_or(Error::NoSuchRevision(rev))?;
    set(pool, actor, &parse_stored(&doc)?).await
}

/// The kept revisions, newest first.
pub async fn history(pool: &SqlitePool) -> Result<Vec<Revision>, Error> {
    ensure_table(pool).await?;
    let rows: Vec<(i64, String, String, String, Option<String>)> = sqlx::query_as(
        "SELECT l.rev, l.at, l.actor_kind, l.actor, m.display_name FROM layout_revisions l \
         LEFT JOIN members m ON l.actor_kind = 'member' AND m.sub = l.actor ORDER BY l.rev DESC",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(rev, at, kind, who, name)| Revision {
            rev,
            at,
            actor: if kind == "agent" {
                ActorView::Agent { name: who }
            } else {
                ActorView::Member { sub: who, name }
            },
        })
        .collect())
}

// --- the routes -------------------------------------------------------------------

/// A body of at most `limit` bytes that is JSON.
async fn body_json(body: Body, limit: usize) -> Result<Value, Response> {
    match auth::json_body(body, limit).await? {
        Value::Null => Err(err(StatusCode::BAD_REQUEST, "invalid_json")),
        v => Ok(v),
    }
}

/// RFC 9110's weak comparison: a proxy that compresses the answer weakens
/// the tag on its way through.
fn etag_matches(headers: &HeaderMap, etag: &str) -> bool {
    headers
        .get_all(header::IF_NONE_MATCH)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .map(str::trim)
        .any(|t| t == "*" || t.strip_prefix("W/").unwrap_or(t) == etag)
}

async fn read(
    State(st): State<AppState>,
    _signed_in: auth::RequireAuth,
    headers: HeaderMap,
) -> Result<Response, Error> {
    let current = get(&st.auth.pool).await?;
    let body = serde_json::to_string(&current).expect("plain structs serialize");
    // Of the content and not only the number: a server.db restored from a
    // backup can give a number out a second time.
    let etag = format!("\"{:x}\"", Sha256::digest(&body));
    let caching = [
        (header::ETAG, etag.clone()),
        (header::CACHE_CONTROL, "private, no-cache".into()),
    ];
    if etag_matches(&headers, &etag) {
        return Ok((StatusCode::NOT_MODIFIED, caching).into_response());
    }
    let json = [(header::CONTENT_TYPE, "application/json")];
    Ok((caching, json, body).into_response())
}

async fn write(
    State(st): State<AppState>,
    auth::RequireAdmin(p): auth::RequireAdmin,
    body: Body,
) -> Result<Response, Response> {
    let doc = body_json(body, MAX_BYTES).await?;
    let rev = set(&st.auth.pool, &Actor::Member(p.session.sub), &doc)
        .await
        .map_err(IntoResponse::into_response)?;
    Ok(Json(json!({ "rev": rev })).into_response())
}

async fn list(State(st): State<AppState>, _admin: auth::RequireAdmin) -> Result<Response, Error> {
    let revisions = history(&st.auth.pool).await?;
    Ok(Json(json!({ "revisions": revisions })).into_response())
}

async fn undo(
    State(st): State<AppState>,
    auth::RequireAdmin(p): auth::RequireAdmin,
    body: Body,
) -> Result<Response, Response> {
    let body = body_json(body, 1024).await?;
    let rev = body
        .get("rev")
        .and_then(Value::as_i64)
        .filter(|rev| *rev >= 0)
        .ok_or_else(|| err(StatusCode::BAD_REQUEST, "invalid_rev"))?;
    let rev = revert(&st.auth.pool, &Actor::Member(p.session.sub), rev)
        .await
        .map_err(IntoResponse::into_response)?;
    Ok(Json(json!({ "rev": rev })).into_response())
}

#[cfg(test)]
mod tests;
