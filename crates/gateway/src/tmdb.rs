//! /api/tmdb (routes/tmdb.ts): the TMDB proxy that keeps the key server-side
//! (credits, person and filmography, trending, videos, related, title art,
//! reviews), the trailer
//! grant and the muxed-trailer stream; and [`crate::ratings`]'s route.
//!
//! Every route needs a session except `/trailer/<id>/stream.mp4?t=...`, which
//! authenticates by a `vod` media token bound to that video id so AVPlayer
//! can fetch it cookielessly; its member must still be allowed.

use std::cmp::Ordering;
use std::collections::HashMap;
use std::sync::Arc;

use axum::Json;
use axum::Router;
use axum::body::Body;
use axum::extract::{FromRequestParts, Path, Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use indexmap::IndexMap;
use serde_json::{Value, json};
use tower::ServiceExt;
use tower_http::services::ServeFile;

use crate::AppState;
use crate::app::js_number;
use crate::arr::shared::{query_first, query_pairs};
use crate::routes::{err, js_str_number, safe_positive, truthy};
use crate::trailer::{muxed_path, valid_youtube_id};
use crate::upstream::{Reply, WAN_TIMEOUT};
use crate::{media_token, ratings};

/// A prolific actor has 200+ credits; the most popular survive the cut.
const PERSON_CAST_CAP: usize = 40;
const RELATED_CAP: usize = 20;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/tmdb/credits", get(credits))
        .route("/api/tmdb/stills", get(stills))
        .route("/api/tmdb/person/{person_id}", get(person))
        .route("/api/tmdb/person/{person_id}/credits", get(person_credits))
        .route("/api/tmdb/trending/{kind}", get(trending))
        .route("/api/tmdb/videos", get(videos))
        .route("/api/tmdb/related", get(related))
        .route("/api/tmdb/art", get(art))
        .route("/api/tmdb/reviews", get(reviews))
        .route("/api/tmdb/trailer", get(trailer))
        .route("/api/tmdb/trailer/{key}/stream.mp4", get(trailer_stream))
        .route("/api/ratings", get(ratings::get))
}

// --- helpers ---------------------------------------------------------------------------

/// A positive safe integer (`Number(raw)`), validated before any upstream
/// call so garbage cannot turn into TMDB requests on the shared budget.
pub(crate) fn positive_id(raw: Option<&str>) -> Option<u64> {
    safe_positive(js_str_number(raw?))
}

fn internal() -> Response {
    err(StatusCode::INTERNAL_SERVER_ERROR, "internal")
}

fn not_configured() -> Response {
    err(StatusCode::SERVICE_UNAVAILABLE, "tmdb_not_configured")
}

/// `{error, status}` with the upstream's status.
fn failed(code: &str, reply: &Reply) -> Response {
    (
        StatusCode::BAD_GATEWAY,
        Json(json!({ "error": code, "status": reply.status.as_u16() })),
    )
        .into_response()
}

/// A JS value interpolated into a path.
pub(crate) fn js_string(v: &Value) -> String {
    match v {
        Value::Number(n) => n
            .as_f64()
            .map_or_else(|| n.to_string(), |f| js_number(f).to_string()),
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

fn parse(reply: &Reply) -> Option<Value> {
    serde_json::from_slice(&reply.body).ok()
}

/// The parsed body forwarded as TMDB wrote it (Hono re-serialized the same
/// value).
fn forward(reply: &Reply) -> Response {
    if parse(reply).is_none() {
        return internal();
    }
    (
        [(header::CONTENT_TYPE, "application/json")],
        reply.body.clone(),
    )
        .into_response()
}

/// `x ?? null`.
fn or_null(v: &Value, k: &str) -> Value {
    v.get(k).cloned().unwrap_or(Value::Null)
}

/// `x ?? []` for a list field: None when it is something else (the TS threw).
fn list<'a>(v: &'a Value, k: &str) -> Option<&'a [Value]> {
    match v.get(k) {
        None | Some(Value::Null) => Some(&[]),
        Some(Value::Array(a)) => Some(a),
        Some(_) => None,
    }
}

async fn tmdb_fetch(st: &AppState, path: &str, params: &[(&str, &str)]) -> Reply {
    let c = &st.config;
    let req = match emerald_fetch::Url::parse(&format!("{}{path}", c.ext.tmdb_base)) {
        Ok(mut url) => {
            {
                let mut q = url.query_pairs_mut();
                for (k, v) in params {
                    q.append_pair(k, v);
                }
                if c.tmdb_read_access_token.is_none()
                    && let Some(key) = &c.tmdb_api_key
                {
                    q.append_pair("api_key", key);
                }
            }
            let mut req = st
                .upstream
                .service(&c.ext.tmdb_base)
                .get(url)
                .header(header::ACCEPT, "application/json");
            if let Some(token) = &c.tmdb_read_access_token {
                req = req.bearer_auth(token);
            }
            req
        }
        // An unusable base: the client's own error becomes the synthesized 504.
        Err(_) => st.upstream.service("").get("http://invalid.invalid/"),
    };
    st.upstream
        .fetch(req, WAN_TIMEOUT, &format!("tmdb{path}"))
        .await
}

// --- credits ---------------------------------------------------------------------------

async fn credits(State(st): State<AppState>, _auth: auth::RequireAuth, uri: Uri) -> Response {
    if !st.config.tmdb_configured() {
        return not_configured();
    }
    let q = query_pairs(&uri);
    match query_first(&q, "type") {
        Some("tv") => {
            let Some(tvdb_id) = positive_id(query_first(&q, "tvdbId")) else {
                return err(StatusCode::BAD_REQUEST, "invalid_tvdbId");
            };
            let find = tmdb_fetch(
                &st,
                &format!("/find/{tvdb_id}"),
                &[("external_source", "tvdb_id")],
            )
            .await;
            if !find.is_success() {
                return failed("tmdb_find_failed", &find);
            }
            let Some(data) = parse(&find) else {
                return internal();
            };
            let id = data.pointer("/tv_results/0/id").filter(|v| truthy(v));
            let Some(id) = id else {
                return Json(json!({ "cast": [], "crew": [] })).into_response();
            };
            let reply = tmdb_fetch(
                &st,
                &format!("/tv/{}/aggregate_credits", js_string(id)),
                &[],
            )
            .await;
            if !reply.is_success() {
                return failed("tmdb_credits_failed", &reply);
            }
            forward(&reply)
        }
        Some("movie") => {
            let Some(tmdb_id) = positive_id(query_first(&q, "tmdbId")) else {
                return err(StatusCode::BAD_REQUEST, "invalid_tmdbId");
            };
            let reply = tmdb_fetch(&st, &format!("/movie/{tmdb_id}/credits"), &[]).await;
            if !reply.is_success() {
                return failed("tmdb_credits_failed", &reply);
            }
            forward(&reply)
        }
        _ => err(StatusCode::BAD_REQUEST, "invalid_query"),
    }
}

// --- episode stills --------------------------------------------------------------------

/// TMDB's still CDN at a TV card's size.
const STILL_BASE: &str = "https://image.tmdb.org/t/p/w780";

/// GET /api/tmdb/stills?tvdbId=&season=: `{ stills: { "<episode>": url },
/// episodes?: { "<episode>": { vote_average?, vote_count?, directors? } } }`,
/// TMDB's per-episode stills for one season, and from the same season
/// payload each episode's TMDB score and directors ([`project_episode_facts`];
/// `episodes` is left out when no episode has either). Sonarr has no screenshot for many
/// older shows, so the apps' episode cards all showed the same series art
/// (24 on the Apple TV, 2026-11-18). An unknown show or season is empty.
async fn stills(State(st): State<AppState>, _auth: auth::RequireAuth, uri: Uri) -> Response {
    if !st.config.tmdb_configured() {
        return not_configured();
    }
    let q = query_pairs(&uri);
    let Some(tvdb_id) = positive_id(query_first(&q, "tvdbId")) else {
        return err(StatusCode::BAD_REQUEST, "invalid_tvdbId");
    };
    let Some(season) = query_first(&q, "season").and_then(|s| s.parse::<u32>().ok()) else {
        return err(StatusCode::BAD_REQUEST, "invalid_season");
    };
    let key = format!("{tvdb_id}:{season}");
    if let Some(body) = st.stills_cache.seasons.get(&key) {
        return Json(body).into_response();
    }
    match season_stills(&st, tvdb_id, season).await {
        Ok((body, cacheable)) => {
            if cacheable {
                st.stills_cache.seasons.put(&key, body.clone());
            }
            Json(body).into_response()
        }
        Err(failure) => failure,
    }
}

/// TVDB `season`'s stills body as the route answers it and whether the answer
/// may be cached, or the failure response (never cached). An answer that
/// rests on a TMDB failure further in (the TVDB order, or the split lookup
/// past the found entry) is given but not cached, so the next call retries.
async fn season_stills(
    st: &AppState,
    tvdb_id: u64,
    season: u32,
) -> Result<(Value, bool), Response> {
    let find = tmdb_fetch(
        st,
        &format!("/find/{tvdb_id}"),
        &[("external_source", "tvdb_id")],
    )
    .await;
    if !find.is_success() {
        return Err(failed("tmdb_find_failed", &find));
    }
    let Some(data) = parse(&find) else {
        return Err(internal());
    };
    let Some(id) = data.pointer("/tv_results/0/id").filter(|v| truthy(v)) else {
        return Ok((stills_body(IndexMap::new(), IndexMap::new()), true));
    };
    // A TVDB-ordered show (One Piece): TVDB season N is not TMDB's own.
    let (order, order_known) = tvdb_order_stills(st, id, season).await;
    if let Some(stills) = order {
        return Ok((stills_body(stills, IndexMap::new()), true));
    }
    let mut reply = tmdb_fetch(st, &format!("/tv/{}/season/{season}", js_string(id)), &[]).await;
    let own = reply.status != StatusCode::NOT_FOUND;
    if reply.status == StatusCode::NOT_FOUND {
        // Past the found entry's last season: a split show continues in a
        // later same-name TMDB entry (Bake Off UK series 8 = 87012 season 1).
        let Some((next_id, next_season)) = split_season(st, id, tvdb_id, season).await else {
            // Not split: a season TMDB's own seasons lack may sit in a group
            // that extends them (Dragon Ball's TVDB seasons 2-6).
            return Ok(match other_order_stills(st, id, season).await {
                Some(stills) => (stills_body(stills, IndexMap::new()), true),
                None => (stills_body(IndexMap::new(), IndexMap::new()), false),
            });
        };
        reply = tmdb_fetch(st, &format!("/tv/{next_id}/season/{next_season}"), &[]).await;
        if reply.status == StatusCode::NOT_FOUND {
            return Ok((stills_body(IndexMap::new(), IndexMap::new()), true));
        }
    }
    if !reply.is_success() {
        return Err(failed("tmdb_season_failed", &reply));
    }
    let Some(body) = parse(&reply) else {
        return Err(internal());
    };
    let stills = project_stills(&body);
    let facts = project_episode_facts(&body);
    if !own {
        return Ok((stills_body(stills, facts), order_known));
    }
    // A library row titled by another episode of its season than its slot's
    // (media-core's season_titles) shows that episode's still.
    let matched = match (id.as_i64(), i64::try_from(tvdb_id)) {
        (Some(id), Ok(tvdb)) => {
            season_pins(&st.config.media_db_path, (tvdb, id), i64::from(season))
                .await
                .unwrap_or_else(|e| {
                    tracing::debug!(error = %e, "stills: media.db unread, slots stand");
                    Vec::new()
                })
        }
        _ => Vec::new(),
    };
    Ok((
        stills_body(
            remap_stills(stills, &matched),
            remap_stills(facts, &matched),
        ),
        order_known,
    ))
}

/// The /stills answer: `{ stills }`, plus `episodes` when any episode has a
/// score or a director (older apps read only `stills`).
fn stills_body(stills: IndexMap<String, Value>, episodes: IndexMap<String, Value>) -> Value {
    let mut body = json!({ "stills": stills });
    if !episodes.is_empty() {
        body["episodes"] = json!(episodes);
    }
    body
}

/// `(slot, TMDB episode)` for every library row of `season` of TVDB series
/// `tvdb` on TMDB entry `tmdb`: the episode its file name matched
/// (`episodes.tmdb_episode`, maybe the slot's own), `None` when it matched
/// none. From media.db opened read-only per call (media-core owns it).
async fn season_pins(
    path: &str,
    (tvdb, tmdb): (i64, i64),
    season: i64,
) -> Result<Vec<(i64, Option<i64>)>, String> {
    use sqlx::ConnectOptions;
    let mut conn = sqlx::sqlite::SqliteConnectOptions::new()
        .filename(path)
        .read_only(true)
        .connect()
        .await
        .map_err(|e| format!("open media.db: {e}"))?;
    let rows = sqlx::query_as::<_, (i64, Option<i64>)>(
        "SELECT e.episode, e.tmdb_episode FROM episodes e JOIN shows s ON s.id = e.show_id \
         WHERE s.tvdb_id = ? AND s.tmdb_id = ? AND e.season = ?",
    )
    .bind(tvdb)
    .bind(tmdb)
    .bind(season)
    .fetch_all(&mut conn)
    .await
    .map_err(|e| e.to_string());
    let _ = sqlx::Connection::close(conn).await;
    rows
}

/// `stills` (TMDB episode number -> URL, or -> facts: the same rule moves
/// both) with each `(slot, TMDB episode)`
/// of `rows` ([`season_pins`]) showing that episode's still at the slot,
/// or none when that episode has none. Read from the unmapped answer, so two
/// rows that trade places both get the other's. A row with no episode of its
/// own whose slot's episode another row shows (Dora 1x8 "Three L'il
/// Piggies", whose slot is "Beaches", shown by 1x4) shows none: a wrong
/// picture is worse than none.
fn remap_stills(
    stills: IndexMap<String, Value>,
    rows: &[(i64, Option<i64>)],
) -> IndexMap<String, Value> {
    let mut out = stills.clone();
    let shown_elsewhere = |slot: i64| {
        rows.iter()
            .any(|(at, pin)| *at != slot && *pin == Some(slot))
    };
    for (slot, pin) in rows {
        let episode = match pin {
            Some(episode) if episode != slot => episode,
            None if shown_elsewhere(*slot) => {
                out.shift_remove(&slot.to_string());
                continue;
            }
            _ => continue,
        };
        match stills.get(&episode.to_string()) {
            Some(url) => {
                out.insert(slot.to_string(), url.clone());
            }
            None => {
                out.shift_remove(&slot.to_string());
            }
        }
    }
    out
}

/// How long a stills answer and a series' TVDB order are kept. The
/// gateway had no stills cache to match; this is the trailer resolver's 3
/// hours, its other cache of slow-changing TMDB-derived data. Stills and
/// episode groups change when someone edits them on TMDB, which is rare.
const STILLS_TTL: std::time::Duration = std::time::Duration::from_secs(3 * 60 * 60);
/// Past this many keys a cache starts over (a household library holds a
/// few hundred shows).
const STILLS_MAX: usize = 4096;

/// A string-keyed map whose entries expire after `STILLS_TTL`.
pub struct TtlMap<V> {
    entries: std::sync::Mutex<HashMap<String, (V, std::time::Instant)>>,
}

impl<V> Default for TtlMap<V> {
    fn default() -> Self {
        Self {
            entries: std::sync::Mutex::default(),
        }
    }
}

impl<V: Clone> TtlMap<V> {
    fn get(&self, key: &str) -> Option<V> {
        let entries = self.entries.lock().ok()?;
        let (value, at) = entries.get(key)?;
        (at.elapsed() < STILLS_TTL).then(|| value.clone())
    }

    fn put(&self, key: &str, value: V) {
        if let Ok(mut entries) = self.entries.lock() {
            if entries.len() >= STILLS_MAX {
                entries.clear();
            }
            entries.insert(key.to_string(), (value, std::time::Instant::now()));
        }
    }
}

/// /api/tmdb/stills' caches: each answer by `"<tvdb id>:<season>"`, and each
/// series' TVDB order by TMDB series id (one listing and one group request
/// per series, whichever season is asked); /art's and /reviews' answers by
/// `"<movie|tv>:<tmdb id>"`. Failures are never kept.
#[derive(Default)]
pub struct StillsCache {
    seasons: TtlMap<Value>,
    orders: TtlMap<TvdbOrder>,
    art: TtlMap<Value>,
    reviews: TtlMap<Value>,
}

type TvdbOrder = Option<Arc<Vec<media_core::episode_group::GroupEpisode>>>;

/// Series `found`'s TVDB order ([`media_core::episode_group`]), through
/// [`StillsCache`]: `Ok(None)` when it has none, `Err` when TMDB failed.
async fn tvdb_order(st: &AppState, found: &Value) -> Result<TvdbOrder, ()> {
    use media_core::episode_group::{group_episodes, tvdb_order_id};
    let series = js_string(found);
    if let Some(hit) = st.stills_cache.orders.get(&series) {
        return Ok(hit);
    }
    let listing = tmdb_fetch(st, &format!("/tv/{series}/episode_groups"), &[]).await;
    if listing.status == StatusCode::NOT_FOUND {
        st.stills_cache.orders.put(&series, None);
        return Ok(None);
    }
    if !listing.is_success() {
        return Err(());
    }
    let Some(group) = parse(&listing).as_ref().and_then(tvdb_order_id) else {
        st.stills_cache.orders.put(&series, None);
        return Ok(None);
    };
    let doc = tmdb_fetch(st, &format!("/tv/episode_group/{group}"), &[]).await;
    let Some(doc) = parse(&doc).filter(|_| doc.is_success()) else {
        return Err(());
    };
    let order = Some(Arc::new(group_episodes(&doc)));
    st.stills_cache.orders.put(&series, order.clone());
    Ok(order)
}

/// Stills for TVDB `season` from the series' TVDB order ([`tvdb_order`]),
/// keyed by TVDB episode number, when that order numbers the season
/// differently from TMDB's own (One Piece's TVDB season 15 is TMDB 13x517
/// onwards). `None` without a TVDB order, when it lacks the season or
/// numbers it as TMDB does, or on a TMDB failure: the route then answers
/// from TMDB's own season, as before. The flag is `false` after a TMDB
/// failure, when that answer must not be cached.
async fn tvdb_order_stills(
    st: &AppState,
    found: &Value,
    season: u32,
) -> (Option<IndexMap<String, Value>>, bool) {
    let episodes = match tvdb_order(st, found).await {
        Ok(Some(episodes)) => episodes,
        Ok(None) => return (None, true),
        Err(()) => return (None, false),
    };
    let season = i64::from(season);
    if !episodes.iter().any(|e| e.season == season)
        || media_core::episode_group::season_is_own(&episodes, season)
    {
        return (None, true);
    }
    let stills = episodes
        .iter()
        .filter(|e| e.season == season)
        .filter_map(|e| {
            let path = e.still_path.as_deref()?;
            Some((
                e.episode.to_string(),
                Value::String(format!("{STILL_BASE}{path}")),
            ))
        })
        .collect();
    (Some(stills), true)
}

/// Stills for TVDB `season`, a season TMDB's own seasons lack, from the
/// series' one other air-date group that only extends TMDB's own numbering
/// ([`media_core::episode_group::keeps_own_seasons`]), keyed by TVDB
/// episode number. The rule media-core's episode titles follow, less its
/// check against the library's titled rows, which only media-core has.
/// `None` when there is no such group, it lacks the season, or TMDB failed.
async fn other_order_stills(
    st: &AppState,
    found: &Value,
    season: u32,
) -> Option<IndexMap<String, Value>> {
    let episodes = other_order(st, found).await?;
    let season = i64::from(season);
    let stills: IndexMap<String, Value> = episodes
        .iter()
        .filter(|e| e.season == season)
        .filter_map(|e| {
            let path = e.still_path.as_deref()?;
            Some((
                e.episode.to_string(),
                Value::String(format!("{STILL_BASE}{path}")),
            ))
        })
        .collect();
    episodes
        .iter()
        .any(|e| e.season == season)
        .then_some(stills)
}

/// Series `found`'s one air-date group that is not a TVDB order and only
/// extends TMDB's own seasons, through [`StillsCache`]. `None` when it has
/// none (kept) or TMDB failed (not kept).
async fn other_order(st: &AppState, found: &Value) -> TvdbOrder {
    use media_core::episode_group::{group_episodes, keeps_own_seasons, other_order_ids};
    let series = js_string(found);
    let key = format!("{series}:other");
    if let Some(hit) = st.stills_cache.orders.get(&key) {
        return hit;
    }
    let listing = tmdb_fetch(st, &format!("/tv/{series}/episode_groups"), &[]).await;
    if listing.status == StatusCode::NOT_FOUND {
        st.stills_cache.orders.put(&key, None);
        return None;
    }
    let ids = other_order_ids(&parse(&listing).filter(|_| listing.is_success())?);
    if ids.is_empty() {
        st.stills_cache.orders.put(&key, None);
        return None;
    }
    let details = tmdb_fetch(st, &format!("/tv/{series}"), &[]).await;
    let details = parse(&details).filter(|_| details.is_success())?;
    let own: Vec<i64> = details
        .get("seasons")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|s| s.get("season_number").and_then(Value::as_i64))
        .filter(|s| *s > 0)
        .collect();
    let mut extending = Vec::new();
    for id in ids {
        let doc = tmdb_fetch(st, &format!("/tv/episode_group/{id}"), &[]).await;
        let doc = parse(&doc).filter(|_| doc.is_success())?;
        let episodes = group_episodes(&doc);
        if keeps_own_seasons(&episodes, &own) {
            extending.push(episodes);
        }
    }
    let order = match extending.len() {
        1 => extending.pop().map(Arc::new),
        _ => None,
    };
    st.stills_cache.orders.put(&key, order.clone());
    order
}

/// The TMDB `(tmdb_id, season)` that TVDB `season` of a split show lives
/// at, by the rule media-core's episode enrichment uses
/// ([`media_core::tmdb_split`]); `None` when the show is not split, the
/// split is ambiguous, or TMDB failed (the route then answers empty, as for
/// any unknown season).
async fn split_season(
    st: &AppState,
    found: &Value,
    tvdb_id: u64,
    season: u32,
) -> Option<(i64, i64)> {
    use media_core::tmdb::TmdbFetch;
    let fetch = |path: String, query: Vec<(&'static str, String)>| async move {
        let params: Vec<(&str, &str)> = query.iter().map(|(k, v)| (*k, v.as_str())).collect();
        let reply = tmdb_fetch(st, &path, &params).await;
        if reply.status == StatusCode::NOT_FOUND {
            TmdbFetch::DefinitiveMiss
        } else if !reply.is_success() {
            TmdbFetch::Transient
        } else {
            parse(&reply).map_or(TmdbFetch::Transient, TmdbFetch::Found)
        }
    };
    let found = found.as_i64()?;
    let tvdb = i64::try_from(tvdb_id).ok()?;
    match media_core::tmdb_split::resolve(fetch, found, Some(tvdb), i64::from(season)).await {
        TmdbFetch::Found(Some(chain)) => {
            let (id, s, _) = chain.map(i64::from(season), 1)?;
            // The chain only ever moves a season off the found entry.
            (id != found).then_some((id, s))
        }
        _ => None,
    }
}

/// Episode number -> `{ vote_average, vote_count, directors }` from the
/// season payload the stills come from (no extra TMDB call): the score only
/// when TMDB has votes for it (an unrated episode reads 0.0), the names of its
/// crew whose job is "Director" (deduplicated, TMDB's order), each key left
/// out when absent, and an episode with neither left out.
pub(crate) fn project_episode_facts(season: &Value) -> IndexMap<String, Value> {
    season
        .get("episodes")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|e| {
            let n = e.get("episode_number").and_then(Value::as_u64)?;
            let mut facts = serde_json::Map::new();
            let votes = e.get("vote_count").and_then(Value::as_u64).unwrap_or(0);
            let score = e
                .get("vote_average")
                .and_then(Value::as_f64)
                .filter(|s| *s > 0.0 && s.is_finite());
            if let (Some(score), true) = (score, votes > 0) {
                facts.insert("vote_average".into(), json!(score));
                facts.insert("vote_count".into(), json!(votes));
            }
            let mut directors: Vec<&str> = Vec::new();
            for c in e
                .get("crew")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                if c.get("job").and_then(Value::as_str) == Some("Director")
                    && let Some(name) = text_at(c, "name").map(str::trim).filter(|s| !s.is_empty())
                    && !directors.contains(&name)
                {
                    directors.push(name);
                }
            }
            if !directors.is_empty() {
                facts.insert("directors".into(), json!(directors));
            }
            (!facts.is_empty()).then(|| (n.to_string(), Value::Object(facts)))
        })
        .collect()
}

/// Episode number -> still URL, for the episodes TMDB has a still for.
pub(crate) fn project_stills(season: &Value) -> IndexMap<String, Value> {
    season
        .get("episodes")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|e| {
            let n = e.get("episode_number").and_then(Value::as_u64)?;
            let path = e
                .get("still_path")
                .and_then(Value::as_str)
                .filter(|p| p.starts_with('/'))?;
            Some((n.to_string(), Value::String(format!("{STILL_BASE}{path}"))))
        })
        .collect()
}

// --- person ----------------------------------------------------------------------------

/// `(x ?? 0)` as the subtraction coerces it.
fn sort_key(r: &Value, k: &str) -> f64 {
    match r.get(k) {
        None | Some(Value::Null) => 0.0,
        v => crate::routes::js_number(v),
    }
}

/// Popularity then rating, highest first.
fn by_popularity(a: &Value, b: &Value) -> Ordering {
    use crate::arr::shared::high_first;
    high_first(sort_key(a, "popularity"), sort_key(b, "popularity"))
        .then_with(|| high_first(sort_key(a, "vote_average"), sort_key(b, "vote_average")))
}

/// Movie and TV roles with a title or name, popularity then rating first,
/// capped, projected onto the fields the apps render.
pub(crate) fn project_person_cast(cast: &[Value]) -> Vec<IndexMap<&'static str, Value>> {
    let mut rows: Vec<&Value> = cast
        .iter()
        .filter(|r| {
            matches!(
                r.get("media_type").and_then(Value::as_str),
                Some("movie" | "tv")
            ) && (r.get("title").is_some_and(truthy) || r.get("name").is_some_and(truthy))
        })
        .collect();
    rows.sort_by(|a, b| by_popularity(a, b));
    rows.into_iter()
        .take(PERSON_CAST_CAP)
        .map(|r| {
            let mut m = IndexMap::new();
            // An absent id stays absent, as JSON.stringify dropped undefined.
            if let Some(id) = r.get("id") {
                m.insert("id", id.clone());
            }
            m.insert("media_type", or_null(r, "media_type"));
            for k in [
                "title",
                "name",
                "poster_path",
                "release_date",
                "first_air_date",
                "character",
                "vote_average",
            ] {
                m.insert(k, or_null(r, k));
            }
            m
        })
        .collect()
}

/// Movie and TV crew rows with a title or name, each with its `job`:
/// directing first, then popularity and rating, capped, projected onto the
/// cast row's fields with `job` for `character` (the apps' PersonCredit;
/// "More by {director}" reads the Director rows). One row per (title, job).
pub(crate) fn project_person_crew(crew: &[Value]) -> Vec<IndexMap<&'static str, Value>> {
    let titled = |r: &&Value| {
        matches!(
            r.get("media_type").and_then(Value::as_str),
            Some("movie" | "tv")
        ) && (r.get("title").is_some_and(truthy) || r.get("name").is_some_and(truthy))
            && r.get("job")
                .and_then(Value::as_str)
                .is_some_and(|j| !j.is_empty())
            // The apps key a credit by its id: a row without one is unusable.
            && r.get("id").is_some_and(Value::is_number)
    };
    let directing = |r: &Value| r.get("job").and_then(Value::as_str) == Some("Director");
    let mut rows: Vec<&Value> = crew.iter().filter(titled).collect();
    rows.sort_by(|a, b| {
        directing(b)
            .cmp(&directing(a))
            .then_with(|| by_popularity(a, b))
    });
    let mut seen: Vec<(String, String, String)> = Vec::new();
    rows.into_iter()
        .filter(|r| {
            let key = (
                js_string(r.get("media_type").unwrap_or(&Value::Null)),
                js_string(r.get("id").unwrap_or(&Value::Null)),
                js_string(r.get("job").unwrap_or(&Value::Null)),
            );
            let fresh = !seen.contains(&key);
            if fresh {
                seen.push(key);
            }
            fresh
        })
        .take(PERSON_CAST_CAP)
        .map(|r| {
            let mut m = IndexMap::new();
            if let Some(id) = r.get("id") {
                m.insert("id", id.clone());
            }
            for k in [
                "media_type",
                "title",
                "name",
                "poster_path",
                "release_date",
                "first_air_date",
                "job",
                "vote_average",
            ] {
                m.insert(k, or_null(r, k));
            }
            m
        })
        .collect()
}

type Credits = Vec<IndexMap<&'static str, Value>>;

/// The projected combined_credits (cast, crew), or the response to send
/// instead.
async fn person_credits_of(st: &AppState, person_id: u64) -> Result<(Credits, Credits), Response> {
    let reply = tmdb_fetch(st, &format!("/person/{person_id}/combined_credits"), &[]).await;
    if !reply.is_success() {
        return Err(err(StatusCode::BAD_GATEWAY, "tmdb_credits_failed"));
    }
    let data = parse(&reply).ok_or_else(internal)?;
    let cast = list(&data, "cast").ok_or_else(internal)?;
    // A malformed crew costs only the crew: cast was all the route ever sent.
    let crew = list(&data, "crew").unwrap_or_default();
    Ok((project_person_cast(cast), project_person_crew(crew)))
}

async fn person(
    State(st): State<AppState>,
    _auth: auth::RequireAuth,
    Path(person_id): Path<String>,
) -> Response {
    if !st.config.tmdb_configured() {
        return not_configured();
    }
    let Some(person_id) = positive_id(Some(&person_id)) else {
        return err(StatusCode::BAD_REQUEST, "invalid_personId");
    };
    let reply = tmdb_fetch(&st, &format!("/person/{person_id}"), &[]).await;
    if !reply.is_success() {
        return failed("tmdb_person_failed", &reply);
    }
    let Some(p) = parse(&reply) else {
        return internal();
    };
    let cast = match person_credits_of(&st, person_id).await {
        Ok((cast, _)) => cast,
        Err(res) => return res,
    };
    let mut body: IndexMap<&str, Value> = IndexMap::new();
    for k in ["id", "name"] {
        if let Some(v) = p.get(k) {
            body.insert(k, v.clone());
        }
    }
    for k in ["profile_path", "biography", "known_for_department"] {
        body.insert(k, or_null(&p, k));
    }
    body.insert("cast", serde_json::to_value(cast).expect("serializes"));
    Json(body).into_response()
}

/// The filmography without the bio fetch: `{ cast, crew? }`, `crew` (rows
/// with their `job`) only when the person has any.
async fn person_credits(
    State(st): State<AppState>,
    _auth: auth::RequireAuth,
    Path(person_id): Path<String>,
) -> Response {
    if !st.config.tmdb_configured() {
        return not_configured();
    }
    let Some(person_id) = positive_id(Some(&person_id)) else {
        return err(StatusCode::BAD_REQUEST, "invalid_personId");
    };
    match person_credits_of(&st, person_id).await {
        Ok((cast, crew)) if crew.is_empty() => Json(json!({ "cast": cast })).into_response(),
        Ok((cast, crew)) => Json(json!({ "cast": cast, "crew": crew })).into_response(),
        Err(res) => res,
    }
}

// --- trending, videos, related ---------------------------------------------------------

/// TMDB's week window (day trending whipsaws on news cycles).
async fn trending(
    State(st): State<AppState>,
    _auth: auth::RequireAuth,
    Path(kind): Path<String>,
) -> Response {
    if !st.config.tmdb_configured() {
        return not_configured();
    }
    if kind != "movie" && kind != "tv" {
        return err(StatusCode::BAD_REQUEST, "invalid_type");
    }
    let reply = tmdb_fetch(&st, &format!("/trending/{kind}/week"), &[]).await;
    if !reply.is_success() {
        return failed("tmdb_trending_failed", &reply);
    }
    forward(&reply)
}

/// (type, tmdbId | tvdbId) to TMDB's id and path segment; a TV show is
/// looked up by its TVDB id.
async fn resolve_tmdb(
    st: &AppState,
    q: &[(String, String)],
) -> Result<(String, &'static str), Response> {
    let movie_id = positive_id(query_first(q, "tmdbId"));
    let tvdb_id = positive_id(query_first(q, "tvdbId"));
    match query_first(q, "type") {
        Some("movie") => movie_id
            .map(|id| (id.to_string(), "movie"))
            .ok_or_else(|| err(StatusCode::BAD_REQUEST, "invalid_tmdbId")),
        Some("tv") => {
            let Some(tvdb_id) = tvdb_id else {
                return Err(err(StatusCode::BAD_REQUEST, "invalid_tvdbId"));
            };
            let find_failed = || err(StatusCode::BAD_GATEWAY, "tmdb_find_failed");
            let find = tmdb_fetch(
                st,
                &format!("/find/{tvdb_id}"),
                &[("external_source", "tvdb_id")],
            )
            .await;
            if !find.is_success() {
                return Err(find_failed());
            }
            let data = parse(&find).ok_or_else(internal)?;
            match data.pointer("/tv_results/0/id") {
                None | Some(Value::Null) => Err(find_failed()),
                Some(id) => Ok((js_string(id), "tv")),
            }
        }
        _ => Err(err(StatusCode::BAD_REQUEST, "invalid_query")),
    }
}

/// The YouTube trailers and extras, official trailers first; playback goes
/// through /trailer (tvOS cannot embed YouTube).
async fn videos(State(st): State<AppState>, _auth: auth::RequireAuth, uri: Uri) -> Response {
    if !st.config.tmdb_configured() {
        return not_configured();
    }
    let (id, path) = match resolve_tmdb(&st, &query_pairs(&uri)).await {
        Ok(r) => r,
        Err(res) => return res,
    };
    let reply = tmdb_fetch(&st, &format!("/{path}/{id}/videos"), &[]).await;
    if !reply.is_success() {
        return failed("tmdb_videos_failed", &reply);
    }
    let Some(results) = parse(&reply).and_then(|d| list(&d, "results").map(<[Value]>::to_vec))
    else {
        return internal();
    };
    let rank = |v: &IndexMap<&str, Value>| match v.get("type").and_then(Value::as_str) {
        Some("Trailer") if v.get("official").is_some_and(truthy) => 0,
        Some("Trailer") => 1,
        Some("Teaser") => 2,
        _ => 3,
    };
    let mut out: Vec<IndexMap<&str, Value>> = results
        .iter()
        .filter(|v| {
            v.get("site").and_then(Value::as_str) == Some("YouTube")
                && v.get("key")
                    .and_then(Value::as_str)
                    .is_some_and(valid_youtube_id)
        })
        .map(|v| {
            let mut m = IndexMap::new();
            for k in ["key", "name", "type"] {
                if let Some(x) = v.get(k) {
                    m.insert(k, x.clone());
                }
            }
            let official = match v.get("official") {
                None | Some(Value::Null) => Value::Bool(false),
                Some(x) => x.clone(),
            };
            m.insert("official", official);
            m
        })
        .collect();
    out.sort_by_key(rank);
    Json(json!({ "videos": out })).into_response()
}

/// "More like this": TMDB's recommendations, else /similar.
async fn related(State(st): State<AppState>, _auth: auth::RequireAuth, uri: Uri) -> Response {
    if !st.config.tmdb_configured() {
        return not_configured();
    }
    let (id, path) = match resolve_tmdb(&st, &query_pairs(&uri)).await {
        Ok(r) => r,
        Err(res) => return res,
    };
    let fetch_list = async |kind: &str| -> Result<Vec<Value>, Response> {
        let reply = tmdb_fetch(&st, &format!("/{path}/{id}/{kind}"), &[]).await;
        if !reply.is_success() {
            return Ok(vec![]);
        }
        let data = parse(&reply).ok_or_else(internal)?;
        Ok(list(&data, "results").ok_or_else(internal)?.to_vec())
    };
    let mut rows = match fetch_list("recommendations").await {
        Ok(rows) => rows,
        Err(res) => return res,
    };
    if rows.is_empty() {
        rows = match fetch_list("similar").await {
            Ok(rows) => rows,
            Err(res) => return res,
        };
    }
    let first_set = |r: &Value, keys: [&str; 2]| {
        keys.iter()
            .find_map(|k| r.get(*k).filter(|v| !v.is_null()).cloned())
    };
    let items: Vec<IndexMap<&str, Value>> = rows
        .iter()
        .filter(|r| r.get("poster_path").is_some_and(truthy))
        .take(RELATED_CAP)
        .map(|r| {
            let date = first_set(r, ["release_date", "first_air_date"]);
            let year: String = date
                .as_ref()
                .and_then(Value::as_str)
                .unwrap_or_default()
                .chars()
                .take(4)
                .collect();
            let year = js_str_number(&year);
            let mut m = IndexMap::new();
            m.insert("tmdbId", or_null(r, "id"));
            m.insert(
                "title",
                first_set(r, ["title", "name"]).unwrap_or_else(|| Value::String(String::new())),
            );
            m.insert(
                "year",
                if year == 0.0 || year.is_nan() {
                    Value::Null
                } else {
                    Value::Number(js_number(year))
                },
            );
            m.insert("posterPath", or_null(r, "poster_path"));
            m
        })
        .collect();
    Json(json!({ "items": items })).into_response()
}

// --- title art and reviews -----------------------------------------------------------

/// TMDB's CDN at a title logo's, a season poster's and an avatar's size.
const LOGO_BASE: &str = "https://image.tmdb.org/t/p/w500";
const SEASON_POSTER_BASE: &str = "https://image.tmdb.org/t/p/w342";
const AVATAR_BASE: &str = "https://image.tmdb.org/t/p/w185";
const REVIEWS_CAP: usize = 10;
/// A review's text past this many characters is cut, with "…".
// A card opens a reader on Apple. Keep the response bounded even when
// the upstream sends an essay, and signal the excerpt to the reader.
const REVIEW_CHARS: usize = 4096;

/// /art's and /reviews' `type` (TMDB's path segment) and `tmdbId`, both
/// checked before any upstream call; else the 400's error code.
fn kind_and_id(uri: &Uri) -> Result<(&'static str, u64), &'static str> {
    let q = query_pairs(uri);
    let kind = match query_first(&q, "type") {
        Some("movie") => "movie",
        Some("tv") => "tv",
        _ => return Err("invalid_type"),
    };
    let id = positive_id(query_first(&q, "tmdbId")).ok_or("invalid_tmdbId")?;
    Ok((kind, id))
}

/// A non-empty string field.
fn text_at<'a>(v: &'a Value, k: &str) -> Option<&'a str> {
    v.get(k).and_then(Value::as_str).filter(|s| !s.is_empty())
}

/// The first English logo, else the first with no language (a wordless
/// mark), as a CDN URL; never another language's.
fn pick_logo(logos: &[Value]) -> Option<String> {
    let english = |l: &&Value| l.get("iso_639_1").and_then(Value::as_str) == Some("en");
    let unmarked = |l: &&Value| matches!(l.get("iso_639_1"), None | Some(Value::Null));
    fn path(l: &Value) -> Option<&str> {
        text_at(l, "file_path")
    }
    logos
        .iter()
        .filter(english)
        .find_map(path)
        .or_else(|| logos.iter().filter(unmarked).find_map(path))
        .map(|p| format!("{LOGO_BASE}{p}"))
}

/// `{logo, seasons}` from /movie/{id}/images (logos at the top) or /tv/{id}
/// with images appended (logos under `images`, posters per season).
pub(crate) fn project_art(kind: &str, body: &Value) -> Value {
    let at = if kind == "tv" {
        "/images/logos"
    } else {
        "/logos"
    };
    let logos = body
        .pointer(at)
        .and_then(Value::as_array)
        .map_or(&[][..], Vec::as_slice);
    let mut seasons = IndexMap::new();
    if kind == "tv" {
        let listed = body.get("seasons").and_then(Value::as_array);
        for s in listed.into_iter().flatten() {
            let number = s.get("season_number").and_then(Value::as_i64);
            if let (Some(n), Some(p)) = (number, text_at(s, "poster_path")) {
                seasons.insert(
                    n.to_string(),
                    Value::String(format!("{SEASON_POSTER_BASE}{p}")),
                );
            }
        }
    }
    let mut art = json!({ "logo": pick_logo(logos), "seasons": seasons });
    // A show's TMDB score rides on the /tv/{id} payload already fetched
    // (movies' come from Radarr); only when TMDB has votes for it.
    let votes = body.get("vote_count").and_then(Value::as_u64).unwrap_or(0);
    let score = body
        .get("vote_average")
        .and_then(Value::as_f64)
        .filter(|s| *s > 0.0 && s.is_finite());
    if kind == "tv"
        && votes > 0
        && let Some(score) = score
    {
        art["vote_average"] = json!(score);
        art["vote_count"] = json!(votes);
    }
    art
}

/// GET /api/tmdb/art?type=movie|tv&tmdbId=: `{ logo, seasons: { "<n>": url },
/// vote_average?, vote_count? }`, the English (else wordless) title logo,
/// every season's poster and, for a show TMDB has votes for, its TMDB score. Radarr
/// has a logo for few movies and Sonarr no season posters, so the apps'
/// detail pages ask TMDB. An unknown title is empty (and kept).
async fn art(State(st): State<AppState>, _auth: auth::RequireAuth, uri: Uri) -> Response {
    if !st.config.tmdb_configured() {
        return not_configured();
    }
    let (kind, id) = match kind_and_id(&uri) {
        Ok(r) => r,
        Err(code) => return err(StatusCode::BAD_REQUEST, code),
    };
    let key = format!("{kind}:{id}");
    if let Some(hit) = st.stills_cache.art.get(&key) {
        return Json(hit).into_response();
    }
    let languages = ("include_image_language", "en,null");
    let reply = if kind == "tv" {
        let params = [("append_to_response", "images"), languages];
        tmdb_fetch(&st, &format!("/tv/{id}"), &params).await
    } else {
        tmdb_fetch(&st, &format!("/movie/{id}/images"), &[languages]).await
    };
    let body = if reply.status == StatusCode::NOT_FOUND {
        json!({ "logo": null, "seasons": {} })
    } else if !reply.is_success() {
        return failed("tmdb_art_failed", &reply);
    } else {
        let Some(data) = parse(&reply) else {
            return internal();
        };
        project_art(kind, &data)
    };
    st.stills_cache.art.put(&key, body.clone());
    Json(body).into_response()
}

/// An avatar path as a URL: TMDB stores a Gravatar as "/https://...".
fn avatar_url(path: &str) -> String {
    match path.strip_prefix('/') {
        Some(url) if url.starts_with("http") => url.to_string(),
        _ => format!("{AVATAR_BASE}{path}"),
    }
}

/// `text` trimmed, and past [`REVIEW_CHARS`] characters cut on a char
/// boundary with "…".
fn clip_review(text: &str) -> String {
    let text = text.trim();
    match text.char_indices().nth(REVIEW_CHARS) {
        Some((at, _)) => format!("{}…", &text[..at]),
        None => text.to_string(),
    }
}

/// Page 1's reviews, newest first, at most [`REVIEWS_CAP`].
pub(crate) fn project_reviews(results: &[Value]) -> Vec<Value> {
    fn created(r: &Value) -> Option<&str> {
        r.get("created_at").and_then(Value::as_str)
    }
    let mut rows: Vec<&Value> = results
        .iter()
        .filter(|r| text_at(r, "content").is_some_and(|text| !text.trim().is_empty()))
        .collect();
    rows.sort_by(|a, b| created(b).cmp(&created(a)));
    rows.into_iter()
        .take(REVIEWS_CAP)
        .map(|r| {
            let details = r.get("author_details").unwrap_or(&Value::Null);
            let author = text_at(details, "name")
                .or_else(|| r.get("author").and_then(Value::as_str))
                .unwrap_or_default();
            let rating = details
                .get("rating")
                .filter(|v| v.is_number())
                .cloned()
                .unwrap_or(Value::Null);
            let content = r.get("content").and_then(Value::as_str).unwrap_or_default();
            let mut review = json!({
                "author": author,
                "avatar": text_at(details, "avatar_path").map(avatar_url),
                "rating": rating,
                "date": created(r),
                "content": clip_review(content),
            });
            if content.trim().chars().nth(REVIEW_CHARS).is_some() {
                review["truncated"] = json!(true);
            }
            review
        })
        .collect()
}

/// GET /api/tmdb/reviews?type=movie|tv&tmdbId=: `{ reviews: [{ author,
/// avatar, rating, date, content }] }`, TMDB's newest reviews with their
/// bounded reader text and optional truncated flag. An unknown title has none (and is kept).
async fn reviews(State(st): State<AppState>, _auth: auth::RequireAuth, uri: Uri) -> Response {
    if !st.config.tmdb_configured() {
        return not_configured();
    }
    let (kind, id) = match kind_and_id(&uri) {
        Ok(r) => r,
        Err(code) => return err(StatusCode::BAD_REQUEST, code),
    };
    let key = format!("{kind}:{id}");
    if let Some(hit) = st.stills_cache.reviews.get(&key) {
        return Json(hit).into_response();
    }
    let reply = tmdb_fetch(&st, &format!("/{kind}/{id}/reviews"), &[("page", "1")]).await;
    let body = if reply.status == StatusCode::NOT_FOUND {
        json!({ "reviews": [] })
    } else if !reply.is_success() {
        return failed("tmdb_reviews_failed", &reply);
    } else {
        let Some(results) = parse(&reply).and_then(|d| list(&d, "results").map(project_reviews))
        else {
            return internal();
        };
        json!({ "reviews": results })
    };
    st.stills_cache.reviews.put(&key, body.clone());
    Json(body).into_response()
}

// --- trailers --------------------------------------------------------------------------

fn url(u: &str) -> Response {
    Json(json!({ "url": u })).into_response()
}

/// A directly playable URL for a YouTube id, first that works: the
/// resolver's HLS manifest; its adaptive pair muxed here and handed out as a
/// tokenised /stream.mp4 (full resolution, so ahead of progressive); its
/// progressive mp4 (360p); yt-dlp; else 502 so the app says "Trailer
/// unavailable" rather than opening a dead player.
async fn trailer(
    State(st): State<AppState>,
    auth::RequireAuth(p): auth::RequireAuth,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    let q = query_pairs(&uri);
    let key = query_first(&q, "key").unwrap_or_default();
    if !valid_youtube_id(key) {
        return err(StatusCode::BAD_REQUEST, "invalid_key");
    }
    let ext = &st.config.ext;
    if let Ok(r) = st.trailers.resolve(ext, key).await {
        if let Some(hls) = r.hls.as_deref().filter(|s| !s.is_empty()) {
            return url(hls);
        }
        if r.video.is_some()
            && r.audio.is_some()
            && st
                .trailers
                .ensure_muxed(st.upstream.public(), ext, key, &r)
                .await
                .is_ok()
        {
            let token = media_token::sign(
                &st.config.auth.stream_token_secret,
                &p.session.sub,
                &media_token::resource_id("trailer", key),
                media_token::DIRECT,
                st.config.media_stream_token_ttl_secs,
            );
            let base = public_base_url(&headers, &st.config.auth.allowed_origins);
            return url(&format!(
                "{base}/api/tmdb/trailer/{key}/stream.mp4?t={token}"
            ));
        }
        if let Some(progressive) = r.progressive.as_deref().filter(|s| !s.is_empty()) {
            return url(progressive);
        }
    }
    match st.trailers.ytdlp(ext, key).await {
        Some(u) => url(&u),
        None => err(StatusCode::BAD_GATEWAY, "trailer_unavailable"),
    }
}

/// A muxed trailer, by the `?t=` token for this id (cookieless, for
/// AVPlayer) or a session. Ranges, HEAD and conditional requests are
/// tower-http's ServeFile; the file is faststart, so playback starts early.
async fn trailer_stream(
    State(st): State<AppState>,
    Path(key): Path<String>,
    req: Request,
) -> Response {
    let (mut parts, _) = req.into_parts();
    let q = query_pairs(&parts.uri);
    let token = query_first(&q, "t").filter(|t| !t.is_empty());
    match token {
        Some(token) if valid_youtube_id(&key) => {
            let rid = media_token::resource_id("trailer", &key);
            let sub = match media_token::verify(
                &st.config.auth.stream_token_secret,
                token,
                &[media_token::DIRECT],
                Some(&rid),
            ) {
                Ok(sub) => sub,
                Err(refusal) => return err(StatusCode::UNAUTHORIZED, refusal.as_str()),
            };
            match auth::member_status(&st.auth.pool, &st.config.auth.admin_subs, &sub).await {
                Ok(auth::members::MemberStatus::Allowed) => {}
                Ok(_) => return err(StatusCode::UNAUTHORIZED, "access_revoked"),
                Err(e) => return e.into_response(),
            }
        }
        _ => {
            if let Err(rejection) = auth::RequireAuth::from_request_parts(&mut parts, &st).await {
                return rejection.into_response();
            }
        }
    }
    if !valid_youtube_id(&key) {
        return err(StatusCode::BAD_REQUEST, "invalid_key");
    }
    let path = muxed_path(&st.config.ext.mux_dir, &key);
    if !tokio::fs::metadata(&path).await.is_ok_and(|m| m.is_file()) {
        // Evicted or expired between /trailer and playback: the app re-taps.
        return err(StatusCode::NOT_FOUND, "trailer_not_ready");
    }
    let Ok(mut res) = ServeFile::new(path)
        .oneshot(Request::from_parts(parts, Body::empty()))
        .await;
    res.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, max-age=3600"),
    );
    res.into_response()
}

// --- public base URL -------------------------------------------------------------------

fn first_value(headers: &HeaderMap, name: impl header::AsHeaderName) -> String {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(',').next())
        .unwrap_or_default()
        .trim()
        .to_string()
}

/// Exactly an allowed origin's host, or a subdomain of one (the API lives at
/// `api.<spa-domain>`). A malformed allowlist entry never matches.
fn allowed_host(host: &str, allowed: &[String]) -> bool {
    let lower = host.to_ascii_lowercase();
    let hostname = match lower.rsplit_once(':') {
        Some((h, port)) if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) => h,
        _ => lower.as_str(),
    };
    // Only the characters a name can hold: "evil.test#.<allowed>" also ends
    // with an allowed name, but a URL built from it points at evil.test.
    let name = hostname
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b".-_".contains(&b));
    allowed.iter().any(|origin| {
        emerald_fetch::Url::parse(origin)
            .ok()
            .and_then(|u| u.host_str().map(str::to_ascii_lowercase))
            .is_some_and(|o| hostname == o || (name && hostname.ends_with(&format!(".{o}"))))
    })
}

/// The origin a client reached us on, for URLs handed back. X-Forwarded-Host
/// and Host are attacker-controlled wherever the backend is reachable without
/// the trusted proxy, so a host is echoed only when it belongs to
/// ALLOWED_ORIGINS; otherwise the first parseable configured origin, else the
/// request's own Host. With no allowlist (dev, direct LAN) it passes through.
pub fn public_base_url(headers: &HeaderMap, allowed: &[String]) -> String {
    let request_host = Some(first_value(headers, header::HOST))
        .filter(|h| !h.is_empty())
        .unwrap_or_else(|| "localhost".into());
    let proto = match first_value(headers, "x-forwarded-proto")
        .to_ascii_lowercase()
        .as_str()
    {
        "https" => "https",
        _ => "http",
    };
    let forwarded = first_value(headers, "x-forwarded-host");
    let candidate = if forwarded.is_empty() {
        request_host.clone()
    } else {
        forwarded
    };
    let unsafe_host = candidate
        .chars()
        .any(|c| c.is_whitespace() || c == '/' || c == '\\');
    let host = if unsafe_host {
        request_host.clone()
    } else {
        candidate
    };
    if allowed.is_empty() || allowed_host(&host, allowed) {
        return format!("{proto}://{host}");
    }
    allowed
        .iter()
        .find_map(|o| emerald_fetch::Url::parse(o).ok())
        .map(|u| u.origin().ascii_serialization())
        .unwrap_or_else(|| format!("{proto}://{request_host}"))
}

#[cfg(test)]
pub(crate) mod fake;
#[cfg(test)]
mod goldens;
#[cfg(test)]
mod tests;
