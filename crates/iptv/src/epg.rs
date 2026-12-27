//! EPG ingest (iptvEpg.ts, iptvEpgExternal.ts and the EPG half of syncOnce):
//! the provider XMLTV, West feeds derived from East, channel resolution and
//! the third-party feeds layered under the provider's.
//!
//! Every stored timestamp is `toISOString` form (YYYY-MM-DDTHH:MM:SS.mmmZ):
//! the window checks and the guide queries compare them as strings.

use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;
use std::time::Duration;

use chrono::{DateTime, Utc};
use regex::Regex;
use serde::Serialize;
use sqlx::SqlitePool;
use sqlx::pool::PoolConnection;
use sqlx::sqlite::Sqlite;

use crate::config::Config;
use crate::epg_resolve::{
    CatalogChannel, EpgNameIndex, build_epg_name_index, callsign_ids, catalog_tvg_index, epg_id,
    resolve_epg_id,
};
use crate::xmltv::{Batch, ChannelDef, Parser, Programme};
use crate::xtream::{Upstream, iso, send_guarded};

const EPG_IDLE_TIMEOUT: Duration = Duration::from_secs(5 * 60);
const EPG_WALL_TIMEOUT: Duration = Duration::from_secs(30 * 60);
const EXTERNAL_TIMEOUT: Duration = Duration::from_secs(8 * 60);
const STALE: chrono::TimeDelta = chrono::TimeDelta::hours(24);
const HORIZON: chrono::TimeDelta = chrono::TimeDelta::days(7);
const WEST_DELAY: chrono::TimeDelta = chrono::TimeDelta::hours(3);
/// Bumped whenever guide rows change, so the DVR's rule expander knows to
/// look again without the sync having to call into it.
static GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// How many times the guide has changed since boot.
pub fn generation() -> u64 {
    GENERATION.load(std::sync::atomic::Ordering::Relaxed)
}

/// Call after writing guide rows outside [`refresh`].
pub fn bump_generation() {
    GENERATION.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}

// Bytes handed to the parser per push, about what a Node stream chunk was.
const PUSH_BYTES: usize = 64 * 1024;
const STAGE_BATCH: usize = 1_000;

fn db_err(e: sqlx::Error) -> String {
    format!("db: {e}")
}

/// A client for downloads from the configured `feed` URL: no total timeout,
/// since the provider feed is 150 MB and takes minutes; callers bound it.
fn feed_client(feed: &str) -> Result<Upstream, String> {
    Upstream::new(feed, None, None)
}

/// An XMLTV body parsed as it downloads (plain or gzip, sniffed by the
/// parser). Each batch carries channel defs first, then programmes, so a
/// caller that waits for the first programmes has every def before them.
pub struct Feed {
    res: emerald_fetch::Response,
    parser: Option<Parser>,
    idle: Option<Duration>,
    pending: Option<Batch>,
    done: bool,
}

impl Feed {
    fn new(res: emerald_fetch::Response, idle: Option<Duration>) -> Self {
        Feed {
            res,
            parser: Some(Parser::new(true)),
            idle,
            pending: None,
            done: false,
        }
    }

    pub async fn next(&mut self) -> Result<Option<Batch>, String> {
        if let Some(b) = self.pending.take() {
            return Ok(Some(b));
        }
        if self.done {
            return Ok(None);
        }
        let mut buf = Vec::new();
        let mut eof = false;
        while buf.len() < PUSH_BYTES {
            let chunk = match self.idle {
                Some(idle) => tokio::time::timeout(idle, self.res.chunk())
                    .await
                    .map_err(|_| "epg_idle_timeout".to_string())?,
                None => self.res.chunk().await,
            };
            match chunk.map_err(|e| e.without_url().to_string())? {
                Some(c) => buf.extend_from_slice(&c),
                None => {
                    eof = true;
                    break;
                }
            }
        }
        // Parsing is CPU work (gunzip, XML, up to 4 threads per 8 MB): keep it
        // off the async workers.
        let mut parser = self
            .parser
            .take()
            .expect("parser is put back after every push");
        let (parser, out) = tokio::task::spawn_blocking(move || {
            let out = parser.push(&buf).and_then(|first| {
                let last = if eof { Some(parser.finish()?) } else { None };
                Ok((first, last))
            });
            (parser, out)
        })
        .await
        .map_err(|e| format!("xmltv_parse_task: {e}"))?;
        self.parser = Some(parser);
        self.done = eof;
        let (first, last) = out?;
        self.pending = last;
        Ok(Some(first))
    }

    /// From now on the parser emits only these channels' programmes.
    pub fn keep_channels(&mut self, ids: impl IntoIterator<Item = String>) {
        if let Some(p) = self.parser.as_mut() {
            p.keep_channels(ids);
        }
    }
}

static PLACEHOLDER_FOLD: LazyLock<Regex> = LazyLock::new(|| Regex::new("[^a-z0-9]+").unwrap());

// 2026-10-15: feeds fill slots they have no listing for with filler titles.
// fox.us carried nothing but "No Match Today" and "SIGN OFF", so 11 Fox locals
// resolved to it and their guide rows said "No Match Today" all day. Filler is
// not stored, so an id with only filler has no EPG and resolution looks
// elsewhere.
// ponytail: exact titles seen in the 2026-10-15 snapshot (case and punctuation
// folded); a new filler wording shows until it is added here. Not "Unknown":
// every such row in the snapshot was the 2011 or 2006 film.
const PLACEHOLDER_TITLES: [&str; 14] = [
    "no match today",
    "sign off",
    "signing off",
    "to be announced",
    "movie to be announced",
    "tba",
    "tbd",
    "channel off air",
    "off air",
    "no data",
    "no event today",
    "channel no longer available",
    "programming will resume shortly",
    "end of transmission",
];

pub fn is_placeholder_title(title: Option<&str>) -> bool {
    title.is_some_and(|t| {
        let lower = t.to_lowercase();
        PLACEHOLDER_TITLES.contains(&PLACEHOLDER_FOLD.replace_all(&lower, " ").trim())
    })
}

#[derive(Debug)]
pub struct Staged {
    pub ids: HashSet<String>,
    pub replaced: usize,
    pub placeholders: usize,
}

/// One feed's programmes, staged in a temp table and committed in one
/// transaction as each delivered id's schedule from its first delivered start
/// on. 2026-10-15: upserting by (channel, start) left a programme whose start
/// moved next to its replacement (47 guide rows stacked or interleaved). A
/// failed fetch never commits, so it changes nothing, and an id the feed did
/// not deliver keeps its rows. An id that delivered only filler is cleared.
pub struct Stage {
    conn: PoolConnection<Sqlite>,
    first_start: HashMap<String, String>,
    ids: HashSet<String>,
    placeholders: usize,
    batch: Vec<Programme>,
}

impl Stage {
    pub async fn new(pool: &SqlitePool) -> Result<Self, String> {
        // A temp table lives on one connection. Closed after use, so a stage
        // that never commits takes its table with it.
        let mut conn = pool.acquire().await.map_err(db_err)?;
        conn.close_on_drop();
        sqlx::raw_sql(
            "DROP TABLE IF EXISTS temp.epg_stage;
             CREATE TEMP TABLE epg_stage (channel_id TEXT NOT NULL, start_utc TEXT NOT NULL,
               stop_utc TEXT NOT NULL, title TEXT, description TEXT, sub_title TEXT, season INTEGER,
               episode INTEGER, is_new INTEGER, is_repeat INTEGER, is_live INTEGER, category TEXT,
               series_id TEXT, program_id TEXT, original_air_date TEXT,
               PRIMARY KEY (channel_id, start_utc))",
        )
        .execute(&mut *conn)
        .await
        .map_err(db_err)?;
        Ok(Stage {
            conn,
            first_start: HashMap::new(),
            ids: HashSet::new(),
            placeholders: 0,
            batch: Vec::new(),
        })
    }

    /// A real programme is stored. Filler moves the replacement boundary.
    /// Invalid intervals must do neither, even for a placeholder title.
    pub async fn add(&mut self, row: Programme) -> Result<bool, String> {
        // The parser has normalized both endpoints to UTC.
        if row.stop_utc <= row.start_utc {
            return Ok(false);
        }
        match self.first_start.get(&row.channel_id) {
            Some(first) if *first <= row.start_utc => {}
            _ => {
                self.first_start
                    .insert(row.channel_id.clone(), row.start_utc.clone());
            }
        }
        if is_placeholder_title(row.title.as_deref()) {
            self.placeholders += 1;
            return Ok(false);
        }
        self.ids.insert(row.channel_id.clone());
        self.batch.push(row);
        if self.batch.len() >= STAGE_BATCH {
            self.flush().await?;
        }
        Ok(true)
    }

    async fn flush(&mut self) -> Result<(), String> {
        if self.batch.is_empty() {
            return Ok(());
        }
        let rows = serde_json::to_string(&self.batch).expect("rows serialize");
        self.batch.clear();
        sqlx::query(
            "INSERT OR REPLACE INTO temp.epg_stage (channel_id, start_utc, stop_utc, title, description,
               sub_title, season, episode, is_new, is_repeat, is_live, category, series_id, program_id,
               original_air_date)
             SELECT value->>'channel_id', value->>'start_utc', value->>'stop_utc', value->>'title',
               value->>'description', value->>'sub_title', value->>'season', value->>'episode',
               COALESCE(value->>'is_new', 0), COALESCE(value->>'is_repeat', 0),
               COALESCE(value->>'is_live', 0), value->>'category', value->>'series_id',
               value->>'program_id', value->>'original_air_date' FROM json_each(?1)",
        )
        .bind(rows)
        .execute(&mut *self.conn)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    pub async fn commit(mut self) -> Result<Staged, String> {
        self.flush().await?;
        let firsts: Vec<(&String, &String)> = self.first_start.iter().collect();
        let mut tx = sqlx::Connection::begin(&mut *self.conn)
            .await
            .map_err(db_err)?;
        // Rows that end after the first delivered start, so a stored programme
        // airing then does not overlap the delivered one that replaces it.
        sqlx::query(
            "DELETE FROM epg_programs WHERE rowid IN (SELECT p.rowid FROM json_each(?1) j
               JOIN epg_programs p ON p.channel_id = j.value->>0 AND p.stop_utc > j.value->>1)",
        )
        .bind(serde_json::to_string(&firsts).expect("ids serialize"))
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
        sqlx::raw_sql(
            "INSERT INTO epg_programs (channel_id, start_utc, stop_utc, title, description,
                 sub_title, season, episode, is_new, is_repeat, is_live, category, series_id,
                 program_id, original_air_date)
               SELECT channel_id, start_utc, stop_utc, title, description, sub_title, season,
                 episode, is_new, is_repeat, is_live, category, series_id, program_id,
                 original_air_date FROM temp.epg_stage;
             DROP TABLE temp.epg_stage",
        )
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
        tx.commit().await.map_err(db_err)?;
        Ok(Staged {
            replaced: self.first_start.len(),
            ids: self.ids,
            placeholders: self.placeholders,
        })
    }
}

/// Fetch the provider's XMLTV (creds in the query, so errors never carry the
/// URL) and open it as a feed. The panel is trusted; a redirect it answers
/// with must be public.
async fn provider_feed(cfg: &Config) -> Result<Feed, String> {
    let creds = crate::xtream::Creds::from_config(cfg)?;
    let http = feed_client(&creds.host)?;
    let path = if cfg.iptv_epg_path.starts_with('/') {
        cfg.iptv_epg_path.clone()
    } else {
        format!("/{}", cfg.iptv_epg_path)
    };
    let mut url = emerald_fetch::Url::parse(&format!("{}{path}", creds.host))
        .map_err(|_| "xtream_bad_host".to_string())?;
    url.query_pairs_mut()
        .append_pair("username", &creds.username)
        .append_pair("password", &creds.password);
    let idle = EPG_IDLE_TIMEOUT.max(Duration::from_millis(cfg.iptv_list_timeout_ms));
    let res = tokio::time::timeout(idle, send_guarded(&http, url, "xtream.xmltv"))
        .await
        .map_err(|_| "epg_idle_timeout".to_string())??;
    if !res.status().is_success() {
        return Err(format!("xtream.xmltv_{}", res.status().as_u16()));
    }
    Ok(Feed::new(res, Some(idle)))
}

/// The ISO bounds of what is stored: stop within (now - 24h, now + 7d].
fn window(now: DateTime<Utc>) -> (String, String) {
    (iso(now - STALE), iso(now + HORIZON))
}

/// Stage and commit the provider feed's in-window programmes; returns the
/// commit, its `<channel>` defs and the stored-row count.
async fn ingest_provider(
    pool: &SqlitePool,
    cfg: &Config,
    now: DateTime<Utc>,
) -> Result<(Staged, Vec<ChannelDef>, usize), String> {
    let (cutoff, horizon) = window(now);
    let mut feed = provider_feed(cfg).await?;
    let mut stage = Stage::new(pool).await?;
    let mut defs = Vec::new();
    let mut stored = 0;
    while let Some(batch) = feed.next().await? {
        defs.extend(batch.channels);
        for row in batch.programmes {
            if row.stop_utc < cutoff || row.stop_utc > horizon {
                continue;
            }
            if stage.add(row).await? {
                stored += 1;
            }
        }
    }
    Ok((stage.commit().await?, defs, stored))
}

/// `^(.+?)(?<!south|mid|north)west\.us$`: the East stem of a US West feed id.
/// Southwest/Midwest/Northwest are regional networks, not a coast feed.
fn west_stem(id: &str) -> Option<&str> {
    id.strip_suffix("west.us").filter(|stem| {
        !(stem.is_empty()
            || stem.ends_with("south")
            || stem.ends_with("mid")
            || stem.ends_with("north"))
    })
}

#[derive(Debug, PartialEq)]
pub struct WestFeeds {
    pub channels: u64,
    pub programmes: u64,
    /// West ids that have a schedule, derived or their own.
    pub ids: Vec<String>,
}

/// Give every catalog `"<x>west.us"` guide id the East schedule three hours
/// later when the provider feed did not deliver it (US West feeds replay East
/// on Pacific time all year). 2026-10-14 "US: Showtime" carried Showtime West
/// and the guide had none to compare it against. Copies are `derived = 1` and
/// each run replaces its earlier ones; a West id with a real listing in the
/// copies' window is left alone. Runs after provider ingest, before resolution.
pub async fn derive_west_feed_epg(
    pool: &SqlitePool,
    fed: &HashSet<String>,
) -> Result<WestFeeds, String> {
    let mut tx = pool.begin().await.map_err(db_err)?;
    let ids: Vec<Option<String>> = sqlx::query_scalar(
        "SELECT epg_channel_id AS id FROM channels
         UNION SELECT NULLIF(COALESCE(channels.epg_resolved_id, channels.epg_channel_id), '') FROM channels",
    )
    .fetch_all(&mut *tx)
    .await
    .map_err(db_err)?;
    let mut out = WestFeeds {
        channels: 0,
        programmes: 0,
        ids: Vec::new(),
    };
    type Row = (String, String, Option<String>, Option<String>);
    for id in ids.into_iter().flatten() {
        let Some(stem) = west_stem(&id) else { continue };
        if fed.contains(&id) {
            continue;
        }
        let mut east: Vec<Row> = Vec::new();
        for e in [format!("{stem}.us"), format!("{stem}east.us")] {
            east = sqlx::query_as(
                "SELECT start_utc, stop_utc, title, description FROM epg_programs WHERE channel_id = ?",
            )
            .bind(&e)
            .fetch_all(&mut *tx)
            .await
            .map_err(db_err)?;
            if !east.is_empty() {
                break;
            }
        }
        if east.is_empty() {
            continue;
        }
        let later = |s: &str| {
            DateTime::parse_from_rfc3339(s)
                .map(|d| iso(d.with_timezone(&Utc) + WEST_DELAY))
                .map_err(|_| format!("epg_bad_time:{s}"))
        };
        let mut copies = Vec::with_capacity(east.len());
        for (start, stop, title, description) in east {
            copies.push((later(&start)?, later(&stop)?, title, description));
        }
        let first_copy = copies
            .iter()
            .map(|c| &c.0)
            .min()
            .cloned()
            .unwrap_or_default();
        out.ids.push(id.clone());
        // Copies outlive their East source by three hours at the stale cutoff,
        // so only rows running in the East window count, and only those go.
        let own: Option<i64> = sqlx::query_scalar(
            "SELECT 1 FROM epg_programs WHERE channel_id = ? AND derived = 0 AND stop_utc > ? LIMIT 1",
        )
        .bind(&id)
        .bind(&first_copy)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db_err)?;
        if own.is_some() {
            continue;
        }
        sqlx::query(
            "DELETE FROM epg_programs WHERE channel_id = ? AND derived = 1 AND stop_utc > ?",
        )
        .bind(&id)
        .bind(&first_copy)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
        for (start, stop, title, description) in copies {
            out.programmes += sqlx::query(
                "INSERT INTO epg_programs (channel_id, start_utc, stop_utc, title, description, derived)
                 VALUES (?, ?, ?, ?, ?, 1)",
            )
            .bind(&id)
            .bind(start)
            .bind(stop)
            .bind(title)
            .bind(description)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?
            .rows_affected();
        }
        out.channels += 1;
    }
    tx.commit().await.map_err(db_err)?;
    Ok(out)
}

async fn catalog(
    pool: &SqlitePool,
    sql: &'static str,
) -> Result<Vec<(i64, CatalogChannel)>, String> {
    let rows: Vec<(i64, String, Option<String>)> =
        sqlx::query_as(sql).fetch_all(pool).await.map_err(db_err)?;
    Ok(rows
        .into_iter()
        .map(|(id, name, epg_channel_id)| {
            (
                id,
                CatalogChannel {
                    name,
                    epg_channel_id,
                },
            )
        })
        .collect())
}

const SET_RESOLVED: &str = "UPDATE channels SET epg_resolved_id = j.value->>1
  FROM json_each(?1) j WHERE channels.stream_id = j.value->>0";
const SET_UNRESOLVED: &str = "UPDATE channels SET epg_resolved_id = j.value->>1
  FROM json_each(?1) j WHERE channels.stream_id = j.value->>0
    AND COALESCE(NULLIF(TRIM(channels.epg_resolved_id), ''), '') = ''";

/// Recompute every channel's epg_resolved_id from the feed's alias defs and
/// the ids with programmes (callsign, tvg-id, a same-named stream's tvg-id,
/// then name). A refused provider tag is stored as '' so the guide does not
/// fall back to it.
pub async fn resolve_epg_channels(
    pool: &SqlitePool,
    defs: &[ChannelDef],
    feed_with_epg: HashSet<String>,
) -> Result<(), String> {
    let mut index = build_epg_name_index(defs, feed_with_epg);
    // Antenna channels are matched by `tuner_epg` (guide number and name
    // together), never by the name passes below.
    let channels = catalog(
        pool,
        "SELECT stream_id, name, epg_channel_id FROM channels WHERE source != 'tuner'",
    )
    .await?;
    let plain: Vec<CatalogChannel> = channels.iter().map(|(_, c)| c.clone()).collect();
    index.catalog_tvg = catalog_tvg_index(&plain, &index.feed_with_epg);
    index.last_stop = sqlx::query_as::<_, (String, String)>(
        "SELECT channel_id, MAX(stop_utc) FROM epg_programs GROUP BY channel_id",
    )
    .fetch_all(pool)
    .await
    .map_err(db_err)?
    .into_iter()
    .collect();
    let rows: Vec<(i64, Option<String>)> = channels
        .iter()
        .map(|(id, ch)| (*id, resolve_epg_id(ch, &index)))
        .collect();
    sqlx::query(SET_RESOLVED)
        .bind(serde_json::to_string(&rows).expect("rows serialize"))
        .execute(pool)
        .await
        .map_err(db_err)?;
    Ok(())
}

#[derive(Clone, Debug, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ExternalResult {
    pub url: String,
    pub ok: bool,
    pub channels_matched: u64,
    pub programmes_stored: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ids_replaced: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub placeholders_dropped: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

struct Match {
    stream_id: i64,
    id: String,
    /// Set when the station has several callsign ids, to pick again once
    /// their schedules are known.
    station: Option<CatalogChannel>,
}

const UNRESOLVED: &str = "SELECT stream_id, name, epg_channel_id FROM channels
  WHERE source != 'tuner' AND COALESCE(NULLIF(TRIM(epg_resolved_id), ''), '') = ''";

/// Match the antenna channels that have no guide yet against one feed's
/// channel list (`tuner_epg`): `(stream id, feed id, how)` for each match.
/// `eligible` is the feed ids that may be matched.
async fn match_tuner_channels(
    pool: &SqlitePool,
    defs: &[ChannelDef],
    eligible: &HashSet<String>,
) -> Result<Vec<(i64, String, &'static str)>, String> {
    let index = build_epg_name_index(defs, eligible.clone());
    Ok(crate::tuner_epg::channels(pool)
        .await
        .map_err(db_err)?
        .into_iter()
        .filter(|c| c.epg_id().is_none())
        .filter_map(|c| {
            let (id, by) =
                crate::tuner_epg::match_channel(&c.guide_number, &c.name, defs, eligible, &index)?;
            Some((c.stream_id, id, by))
        })
        .collect())
}

/// The guide ids admins set by hand on antenna channels: always wanted from
/// a feed that has them.
async fn manual_tuner_ids(pool: &SqlitePool) -> Result<Vec<String>, String> {
    Ok(crate::tuner_epg::channels(pool)
        .await
        .map_err(db_err)?
        .into_iter()
        .filter_map(|c| epg_id(c.manual_epg_id.as_deref()))
        .collect())
}

/// Resolve every still-unresolved catalog channel against the external feed's
/// aliases: the tentative matches and the ids worth keeping programmes for.
/// Only channels the provider left unresolved are touched (the provider wins).
async fn resolve_against_external(
    pool: &SqlitePool,
    defs: &[ChannelDef],
) -> Result<(HashSet<String>, Vec<Match>), String> {
    let feed_ids = defs.iter().filter_map(|d| epg_id(Some(&d.id))).collect();
    let index = build_epg_name_index(defs, feed_ids);
    let mut wanted = HashSet::new();
    let mut matches = Vec::new();
    for (stream_id, ch) in catalog(pool, UNRESOLVED).await? {
        let Some(id) = resolve_epg_id(&ch, &index).filter(|id| !id.is_empty()) else {
            continue;
        };
        // Which of a station's ids (wesh-dt, wesh-ld) has programmes is not
        // known until they stream in, so keep them all and pick after.
        let ids = callsign_ids(&ch, &index);
        wanted.insert(id.clone());
        let several = ids.len() > 1;
        wanted.extend(ids);
        matches.push(Match {
            stream_id,
            id,
            station: several.then_some(ch),
        });
    }
    Ok((wanted, matches))
}

/// Ingest one third-party XMLTV feed. Stores programmes only for channels the
/// catalog still needs, which keeps epg_programs at ~8k of its 28k channels.
/// `fed` holds ids an earlier feed delivered this sync (the provider first):
/// their schedules stay as delivered, and this feed's stored ids join it.
/// `west` holds the West ids derive_west_feed_epg covers: already resolved, so
/// name matching never asks for them, but a real West schedule beats the copy.
pub async fn ingest_external_epg(
    pool: &SqlitePool,
    url: &str,
    now: DateTime<Utc>,
    fed: &mut HashSet<String>,
    west: &HashSet<String>,
) -> ExternalResult {
    let failed = |error: String| ExternalResult {
        url: url.to_string(),
        ok: false,
        channels_matched: 0,
        programmes_stored: 0,
        ids_replaced: None,
        placeholders_dropped: None,
        error: Some(error),
    };
    match tokio::time::timeout(EXTERNAL_TIMEOUT, ingest_external(pool, url, now, fed, west)).await {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => failed(e),
        Err(_) => failed("external_epg_timeout".into()),
    }
}

async fn ingest_external(
    pool: &SqlitePool,
    url: &str,
    now: DateTime<Utc>,
    fed: &mut HashSet<String>,
    west: &HashSet<String>,
) -> Result<ExternalResult, String> {
    let (cutoff, horizon) = window(now);
    let parsed = emerald_fetch::Url::parse(url).map_err(|_| "external_epg_bad_url".to_string())?;
    // The URL is operator-configured; the aggregator's 30x is not, so every
    // redirect target is re-checked before it is dialed.
    let res = send_guarded(&feed_client(url)?, parsed, "external_epg").await?;
    if !res.status().is_success() {
        return Err(format!("http_{}", res.status().as_u16()));
    }
    let mut feed = Feed::new(res, None);
    let mut stage = Stage::new(pool).await?;
    let mut defs: Vec<ChannelDef> = Vec::new();
    let mut candidates: Option<(HashSet<String>, Vec<Match>)> = None;
    let mut tuner_matches: Vec<(i64, String, &'static str)> = Vec::new();
    let mut stored = 0;
    while let Some(batch) = feed.next().await? {
        defs.extend(batch.channels);
        if batch.programmes.is_empty() {
            continue;
        }
        // First programmes: the channel section is parsed (standard XMLTV
        // order). Resolve once, and let the parser skip every channel nobody
        // wants (~92% of this feed's programmes).
        if candidates.is_none() {
            let mut c = resolve_against_external(pool, &defs).await?;
            // Antenna channels: their own matcher, and whatever an admin
            // set by hand.
            let ids: HashSet<String> = defs.iter().filter_map(|d| epg_id(Some(&d.id))).collect();
            tuner_matches = match_tuner_channels(pool, &defs, &ids).await?;
            c.0.extend(tuner_matches.iter().map(|m| m.1.clone()));
            c.0.extend(manual_tuner_ids(pool).await?);
            feed.keep_channels(
                c.0.iter()
                    .chain(west)
                    .filter(|id| !fed.contains(*id))
                    .cloned(),
            );
            candidates = Some(c);
        }
        let wanted = &candidates.as_ref().expect("resolved above").0;
        for row in batch.programmes {
            if (!wanted.contains(&row.channel_id) && !west.contains(&row.channel_id))
                || fed.contains(&row.channel_id)
                || row.stop_utc < cutoff
                || row.stop_utc > horizon
            {
                continue;
            }
            if stage.add(row).await? {
                stored += 1;
            }
        }
    }
    let staged = stage.commit().await?;

    // Commit only mappings backed by retained programmes, this feed's or an
    // earlier feed's: an empty, expired or failed source leaves the channel
    // for the next feed. A station with several ids is resolved again against
    // the ids that kept programmes, now that their schedules are known.
    let mut asked = HashSet::new();
    let ids: Vec<String> = defs
        .iter()
        .filter_map(|d| epg_id(Some(&d.id)))
        .filter(|id| (staged.ids.contains(id) || fed.contains(id)) && asked.insert(id.clone()))
        .collect();
    let last_stop: HashMap<String, String> = sqlx::query_as::<_, (String, Option<String>)>(
        "SELECT j.value, (SELECT MAX(stop_utc) FROM epg_programs WHERE channel_id = j.value)
         FROM json_each(?1) j",
    )
    .bind(serde_json::to_string(&ids).expect("ids serialize"))
    .fetch_all(pool)
    .await
    .map_err(db_err)?
    .into_iter()
    .filter_map(|(id, stop)| stop.map(|s| (id, s)))
    .collect();
    let mut kept: EpgNameIndex = build_epg_name_index(&defs, last_stop.keys().cloned().collect());
    kept.last_stop = last_stop;
    let mut rows: Vec<(i64, String)> = Vec::new();
    for m in candidates.map(|c| c.1).unwrap_or_default() {
        let id = m
            .station
            .and_then(|st| resolve_epg_id(&st, &kept))
            .filter(|id| !id.is_empty())
            .unwrap_or(m.id);
        if kept.last_stop.contains_key(&id) || staged.ids.contains(&id) || fed.contains(&id) {
            rows.push((m.stream_id, id));
        }
    }
    let matched = sqlx::query(SET_UNRESOLVED)
        .bind(serde_json::to_string(&rows).expect("rows serialize"))
        .execute(pool)
        .await
        .map_err(db_err)?
        .rows_affected();
    // An antenna match counts once the feed really delivered its schedule.
    let mut tuner_matched = 0;
    for (stream_id, id, by) in tuner_matches {
        if kept.last_stop.contains_key(&id) || staged.ids.contains(&id) || fed.contains(&id) {
            crate::tuner_epg::set_match(pool, stream_id, &id, by, &iso(now))
                .await
                .map_err(db_err)?;
            tuner_matched += 1;
        }
    }
    let matched = matched + tuner_matched;
    fed.extend(staged.ids.iter().cloned());
    Ok(ExternalResult {
        url: url.to_string(),
        ok: true,
        channels_matched: matched,
        programmes_stored: stored,
        ids_replaced: Some(staged.replaced),
        placeholders_dropped: Some(staged.placeholders),
        error: None,
    })
}

/// How often an antenna-only install (no provider account, so no catalog
/// sync to ride on) refreshes its guide, and how long after boot the first
/// refresh waits for the tuners' lineups.
const GUIDE_ONLY_EVERY: Duration = Duration::from_secs(6 * 3600);
const GUIDE_ONLY_FIRST: Duration = Duration::from_millis(if cfg!(test) { 20 } else { 60_000 });

/// The guide refresh for an install with tuners and no provider account:
/// [`refresh`] on its own timer. With a provider account the catalog sync
/// calls `refresh` and this is not spawned. Nothing is fetched while `wanted`
/// says no (no tuner is stored, so the guide would be nobody's).
pub fn spawn_guide_only(
    pool: SqlitePool,
    cfg: std::sync::Arc<Config>,
    wanted: impl Fn() -> bool + Send + 'static,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(GUIDE_ONLY_FIRST).await;
            if !wanted() {
                continue;
            }
            match refresh(&pool, &cfg, Utc::now()).await {
                Ok(_) => tracing::info!("antenna guide refreshed"),
                Err(e) => tracing::error!(error = e, "antenna guide refresh failed"),
            }
            tokio::time::sleep(GUIDE_ONLY_EVERY).await;
        }
    })
}

/// The EPG half of a sync: drop stale rows, ingest the provider feed, derive
/// West feeds, resolve channels, then layer the external feeds. A failed
/// provider feed fails the sync; an external feed never does. Returns the
/// provider programmes stored.
pub async fn refresh(pool: &SqlitePool, cfg: &Config, now: DateTime<Utc>) -> Result<usize, String> {
    let (cutoff, _) = window(now);
    // Old malformed rows can survive the overlap check (stop <= first
    // start) and collide with a corrected (channel, start) on the next import.
    sqlx::query("DELETE FROM epg_programs WHERE stop_utc < ? OR stop_utc <= start_utc")
        .bind(&cutoff)
        .execute(pool)
        .await
        .map_err(db_err)?;
    // No provider account (an antenna-only install): the external feeds are
    // the whole guide. With an account, its feed failing still fails the sync.
    let (provider, defs, stored) = if crate::xtream::Creds::from_config(cfg).is_ok() {
        tokio::time::timeout(EPG_WALL_TIMEOUT, ingest_provider(pool, cfg, now))
            .await
            .map_err(|_| "epg_wall_timeout".to_string())??
    } else {
        let none = Staged {
            ids: HashSet::new(),
            replaced: 0,
            placeholders: 0,
        };
        (none, Vec::new(), 0)
    };
    tracing::info!(
        programmes = stored,
        ids_replaced = provider.replaced,
        placeholders_dropped = provider.placeholders,
        "provider epg"
    );

    // Before resolution, so a catalog tvg "<x>west.us" with no feed of its own
    // has programmes when the resolver checks it (2026-10-15 showtimewest.us
    // was name-matched to showtime2west.us first).
    let west = derive_west_feed_epg(pool, &provider.ids).await?;
    tracing::info!(
        channels = west.channels,
        programmes = west.programmes,
        "west feed epg"
    );

    let mut with_epg = provider.ids.clone();
    with_epg.extend(west.ids.iter().cloned());
    resolve_epg_channels(pool, &defs, with_epg.clone()).await?;
    // Antenna channels start each sync from their manual ids alone and are
    // matched again, the provider's feed first.
    let tuner_before = crate::tuner_epg::reset_matches(pool, &iso(now))
        .await
        .map_err(db_err)?;
    for (stream_id, id, by) in match_tuner_channels(pool, &defs, &with_epg).await? {
        crate::tuner_epg::set_match(pool, stream_id, &id, by, &iso(now))
            .await
            .map_err(db_err)?;
    }

    // Third-party feeds fill what the provider omits; never an id the provider
    // just delivered.
    let mut fed = provider.ids;
    let west: HashSet<String> = west.ids.into_iter().collect();
    for url in &cfg.iptv_external_epg_urls {
        let r = ingest_external_epg(pool, url, now, &mut fed, &west).await;
        if r.ok {
            tracing::info!(result = ?r, "external epg");
        } else {
            tracing::warn!(result = ?r, "external epg failed");
        }
    }
    crate::tuner_epg::restore_matches(pool, &tuner_before, &iso(now))
        .await
        .map_err(db_err)?;
    bump_generation();
    Ok(stored)
}

/// Fuzz entry: the title and id folds run on every guide row.
#[doc(hidden)]
pub fn fuzz_titles(text: &str) {
    let _ = is_placeholder_title(Some(text));
    if let Some(stem) = west_stem(text) {
        assert!(text.starts_with(stem) && !stem.is_empty());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::test_config;
    use crate::testpanel::Panel;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn now() -> DateTime<Utc> {
        "2026-10-15T03:20:00Z".parse().unwrap()
    }
    /// "03:00" is that time on 2026-10-15; a full "YYYY-MM-DDTHH:MM" passes through.
    fn at(t: &str) -> DateTime<Utc> {
        let full = if t.contains('T') {
            t.to_string()
        } else {
            format!("2026-10-15T{t}")
        };
        format!("{full}:00Z").parse().unwrap()
    }

    /// A standard XMLTV doc: every <channel> before every <programme>.
    fn xml(defs: &[(&str, &str)], progs: &[(&str, &str, &str, &str)]) -> String {
        let mut out = String::from("<?xml version=\"1.0\" encoding=\"UTF-8\"?><tv>");
        for (id, name) in defs {
            out += &format!("<channel id=\"{id}\"><display-name>{name}</display-name></channel>");
        }
        for (id, start, stop, title) in progs {
            let t = |s: &str| at(s).format("%Y%m%d%H%M%S +0000").to_string();
            out += &format!(
                "<programme channel=\"{id}\" start=\"{}\" stop=\"{}\"><title>{title}</title></programme>",
                t(start),
                t(stop)
            );
        }
        out + "</tv>"
    }

    async fn db() -> (SqlitePool, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let pool = crate::db::open(dir.path().join("iptv.db").to_str().unwrap())
            .await
            .unwrap();
        (pool, dir)
    }
    async fn channel(p: &SqlitePool, id: i64, name: &str, tvg: Option<&str>) {
        sqlx::query(
            "INSERT INTO channels (stream_id, num, name, epg_channel_id, category_id, fetched_at)
             VALUES (?1, ?1, ?2, ?3, 1, '2026-10-15T00:00:00.000Z')",
        )
        .bind(id)
        .bind(name)
        .bind(tvg)
        .execute(p)
        .await
        .unwrap();
    }
    async fn programme(p: &SqlitePool, id: &str, start: &str, stop: &str, title: &str) {
        sqlx::query(
            "INSERT INTO epg_programs (channel_id, start_utc, stop_utc, title) VALUES (?, ?, ?, ?)",
        )
        .bind(id)
        .bind(iso(at(start)))
        .bind(iso(at(stop)))
        .bind(title)
        .execute(p)
        .await
        .unwrap();
    }
    async fn schedule(p: &SqlitePool, id: &str) -> Vec<(String, String)> {
        sqlx::query_as(
            "SELECT substr(start_utc, 12, 5), title FROM epg_programs WHERE channel_id = ? ORDER BY start_utc",
        )
        .bind(id)
        .fetch_all(p)
        .await
        .unwrap()
    }
    fn rows(r: &[(&str, &str)]) -> Vec<(String, String)> {
        r.iter()
            .map(|(a, b)| (a.to_string(), b.to_string()))
            .collect()
    }
    async fn resolved(p: &SqlitePool, id: i64) -> Option<String> {
        sqlx::query_scalar("SELECT epg_resolved_id FROM channels WHERE stream_id = ?")
            .bind(id)
            .fetch_one(p)
            .await
            .unwrap()
    }
    /// The guide's listing: NULLIF(COALESCE(epg_resolved_id, tvg-id), '').
    async fn listed(p: &SqlitePool, id: i64) -> Option<String> {
        sqlx::query_scalar(
            "SELECT NULLIF(COALESCE(epg_resolved_id, epg_channel_id), '') FROM channels WHERE stream_id = ?",
        )
        .bind(id)
        .fetch_one(p)
        .await
        .unwrap()
    }
    async fn count(p: &SqlitePool, id: &str) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM epg_programs WHERE channel_id = ?")
            .bind(id)
            .fetch_one(p)
            .await
            .unwrap()
    }
    // ---- antenna channels ----------------------------------------------------------

    const T: i64 = crate::tuner::TUNER_ID_BASE;

    async fn tuner_channel(p: &SqlitePool, id: i64, number: &str, name: &str) {
        sqlx::query(
            "INSERT INTO channels (stream_id, num, name, category_id, fetched_at, source, guide_number)
             VALUES (?1, ?1, ?2, 1, '2026-10-15T00:00:00.000Z', 'tuner', ?3)",
        )
        .bind(id)
        .bind(name)
        .bind(number)
        .execute(p)
        .await
        .unwrap();
    }

    /// An over-the-air listing: channels state their numbers, several names each.
    fn ota_feed(channels: &[(&str, &[&str])], progs: &[(&str, &str, &str, &str)]) -> String {
        let mut out = String::from("<tv>");
        for (id, names) in channels {
            out += &format!("<channel id=\"{id}\">");
            for n in *names {
                out += &format!("<display-name>{n}</display-name>");
            }
            out += "</channel>";
        }
        let bare = xml(&[], progs);
        out + bare.split_once("<tv>").unwrap().1
    }

    /// No provider account at all: only tuners and the external feeds.
    fn antenna_cfg(panel: &Panel, external: &[&str]) -> Config {
        let urls: Vec<String> = external.iter().map(|p| panel.url(p)).collect();
        test_config(&[("IPTV_EXTERNAL_EPG_URLS", &urls.join(","))])
    }

    async fn tuner_guide(p: &SqlitePool, id: i64) -> (Option<String>, Option<String>) {
        let g = crate::tuner_epg::channels(p)
            .await
            .unwrap()
            .into_iter()
            .find(|g| g.stream_id == id)
            .unwrap();
        (g.epg_id().map(String::from), g.matched_by)
    }

    #[tokio::test]
    async fn an_antenna_only_install_gets_its_guide_from_the_external_feeds() {
        let (p, _d) = db().await;
        let panel = Panel::start().await;
        tuner_channel(&p, T + 5001, "5.1", "WEWS-HD").await;
        tuner_channel(&p, T + 5002, "5.2", "Grit").await;
        tuner_channel(&p, T + 8001, "8.1", "FOX").await;
        // Another market's station on a number the feed gives to someone else.
        tuner_channel(&p, T + 9001, "9.1", "KSTP-HD").await;
        let feed = |extra: &str| {
            ota_feed(
                &[
                    ("I5.1.wews", &["5.1 WEWS-HD", "5.1", "ABC"]),
                    ("I5.2.wews", &["5.2 GRIT", "5.2"]),
                    ("I8.1.wjw", &["8.1 WJW", "WJW FOX 8"]),
                    ("I9.1.kxyz", &["9.1 KXYZ", "9.1"]),
                    ("I99.1.none", &["99.1 NOBODY"]),
                ],
                &[
                    ("I5.1.wews", "04:00", "05:00", "News"),
                    ("I5.1.wews", "05:00", "06:00", extra),
                    ("I5.2.wews", "04:00", "06:00", "Western"),
                    ("I8.1.wjw", "04:00", "05:00", "Fox Show"),
                    ("I9.1.kxyz", "04:00", "05:00", "Elsewhere"),
                    ("I99.1.none", "04:00", "05:00", "Unwanted"),
                ],
            )
        };
        panel.set_feed("/ota.xml", feed("Late Show"));
        let before = generation();
        // No provider feed is asked for, and its absence is not an error.
        assert_eq!(
            refresh(&p, &antenna_cfg(&panel, &["/ota.xml"]), now()).await,
            Ok(0)
        );
        assert_eq!(panel.feed_hits(), ["/ota.xml"]);
        assert!(generation() > before, "the rule expander is told");

        assert_eq!(resolved(&p, T + 5001).await.as_deref(), Some("i5.1.wews"));
        assert_eq!(
            tuner_guide(&p, T + 5001).await,
            (Some("i5.1.wews".into()), Some("number+callsign".into()))
        );
        assert_eq!(
            tuner_guide(&p, T + 5002).await.1.as_deref(),
            Some("number+name")
        );
        assert_eq!(
            tuner_guide(&p, T + 8001).await.1.as_deref(),
            Some("number+affiliation")
        );
        assert_eq!(
            schedule(&p, "i5.1.wews").await,
            rows(&[("04:00", "News"), ("05:00", "Late Show")])
        );
        assert_eq!(
            schedule(&p, "i8.1.wjw").await,
            rows(&[("04:00", "Fox Show")])
        );
        // Not matched: reported as such, never put on 9.1's listing, and
        // nothing is stored for channels nobody is on.
        assert_eq!(resolved(&p, T + 9001).await, None);
        assert_eq!(tuner_guide(&p, T + 9001).await, (None, None));
        assert!(schedule(&p, "i9.1.kxyz").await.is_empty());
        assert!(schedule(&p, "i99.1.none").await.is_empty());

        // Set by hand: in force at once, and the next sync brings its schedule.
        assert!(
            crate::tuner_epg::set_manual(&p, T + 9001, Some("i9.1.kxyz"), "t")
                .await
                .unwrap()
        );
        assert_eq!(resolved(&p, T + 9001).await.as_deref(), Some("i9.1.kxyz"));
        panel.set_feed("/ota.xml", feed("Later Show"));
        refresh(&p, &antenna_cfg(&panel, &["/ota.xml"]), now())
            .await
            .unwrap();
        assert_eq!(
            schedule(&p, "i9.1.kxyz").await,
            rows(&[("04:00", "Elsewhere")])
        );
        assert_eq!(resolved(&p, T + 9001).await.as_deref(), Some("i9.1.kxyz"));
        // The others were matched again, with the feed's new schedule.
        assert_eq!(resolved(&p, T + 5001).await.as_deref(), Some("i5.1.wews"));
        assert_eq!(schedule(&p, "i5.1.wews").await[1].1, "Later Show");
        // A manual id wins over what the sync would match.
        crate::tuner_epg::set_manual(&p, T + 5002, Some("I8.1.WJW"), "t")
            .await
            .unwrap();
        refresh(&p, &antenna_cfg(&panel, &["/ota.xml"]), now())
            .await
            .unwrap();
        assert_eq!(resolved(&p, T + 5002).await.as_deref(), Some("i8.1.wjw"));
        // Cleared: back to the automatic match.
        crate::tuner_epg::set_manual(&p, T + 5002, None, "t")
            .await
            .unwrap();
        crate::tuner_epg::set_manual(&p, T + 9001, None, "t")
            .await
            .unwrap();
        assert_eq!(resolved(&p, T + 9001).await, None);
        refresh(&p, &antenna_cfg(&panel, &["/ota.xml"]), now())
            .await
            .unwrap();
        assert_eq!(resolved(&p, T + 5002).await.as_deref(), Some("i5.2.wews"));
        // Not a tuner channel: nothing to set.
        assert!(
            !crate::tuner_epg::set_manual(&p, 42, Some("x"), "t")
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn a_feed_that_is_down_for_one_sync_does_not_blank_the_antenna_guide() {
        let (p, _d) = db().await;
        let panel = Panel::start().await;
        tuner_channel(&p, T + 5001, "5.1", "WEWS-HD").await;
        panel.set_feed(
            "/ota.xml",
            ota_feed(
                &[("I5.1.wews", &["5.1 WEWS-HD"])],
                &[("I5.1.wews", "04:00", "05:00", "News")],
            ),
        );
        let cfg = antenna_cfg(&panel, &["/ota.xml"]);
        refresh(&p, &cfg, now()).await.unwrap();
        assert_eq!(resolved(&p, T + 5001).await.as_deref(), Some("i5.1.wews"));
        panel.set_feed_status("/ota.xml", 503);
        // An external feed never fails the sync, and the match is kept while
        // its programmes are still to come.
        assert_eq!(refresh(&p, &cfg, now()).await, Ok(0));
        assert_eq!(resolved(&p, T + 5001).await.as_deref(), Some("i5.1.wews"));
        assert_eq!(schedule(&p, "i5.1.wews").await, rows(&[("04:00", "News")]));
        // Once the schedule has run out there is nothing left to show.
        let later = at("2026-10-16T12:00");
        assert_eq!(refresh(&p, &cfg, later).await, Ok(0));
        assert_eq!(resolved(&p, T + 5001).await, None);
    }

    #[tokio::test]
    async fn antenna_channels_match_a_callsign_keyed_feed_and_never_by_name_alone() {
        let (p, _d) = db().await;
        let panel = Panel::start().await;
        tuner_channel(&p, T + 5001, "5.1", "WEWS-HD").await;
        tuner_channel(&p, T + 5002, "5.2", "WEWS-DT2").await;
        tuner_channel(&p, T + 5003, "5.3", "Laff").await;
        // An Xtream channel beside them still resolves by name as before.
        channel(&p, 7, "US: Laff", None).await;
        panel.set_feed(
            "/keyed.xml",
            ota_feed(
                &[
                    ("WEWS-DT.us", &["WEWS-DT"]),
                    ("WEWS-DT2.us", &["WEWS-DT2"]),
                    ("Laff.us", &["Laff"]),
                ],
                &[
                    ("WEWS-DT.us", "04:00", "05:00", "Main"),
                    ("WEWS-DT2.us", "04:00", "05:00", "Sub"),
                    ("Laff.us", "04:00", "05:00", "National Laff"),
                ],
            ),
        );
        refresh(&p, &antenna_cfg(&panel, &["/keyed.xml"]), now())
            .await
            .unwrap();
        assert_eq!(resolved(&p, T + 5001).await.as_deref(), Some("wews-dt.us"));
        assert_eq!(resolved(&p, T + 5002).await.as_deref(), Some("wews-dt2.us"));
        assert_eq!(
            tuner_guide(&p, T + 5001).await.1.as_deref(),
            Some("callsign")
        );
        // "Laff" on 5.3 is not given the national Laff.us listing on its name
        // alone; the Xtream channel of that name is.
        assert_eq!(resolved(&p, T + 5003).await, None);
        assert_eq!(resolved(&p, 7).await.as_deref(), Some("laff.us"));
    }

    fn cfg(panel: &Panel, external: &[&str]) -> Config {
        let urls: Vec<String> = external.iter().map(|p| panel.url(p)).collect();
        let urls = if urls.is_empty() {
            ",".to_string()
        } else {
            urls.join(",")
        };
        test_config(&[
            ("XTREAM_HOST", &panel.base),
            ("XTREAM_USERNAME", "u"),
            ("XTREAM_PASSWORD", "p"),
            ("IPTV_EXTERNAL_EPG_URLS", &urls),
        ])
    }
    /// One provider sync's EPG half against `feed`.
    async fn provider(p: &SqlitePool, panel: &Panel, feed: String) -> Result<usize, String> {
        panel.set_feed("/xmltv.php", feed);
        refresh(p, &cfg(panel, &[]), now()).await
    }
    async fn external(p: &SqlitePool, panel: &Panel, feed: String) -> ExternalResult {
        external_fed(p, panel, feed, &mut HashSet::new()).await
    }
    async fn external_fed(
        p: &SqlitePool,
        panel: &Panel,
        feed: String,
        fed: &mut HashSet<String>,
    ) -> ExternalResult {
        panel.set_feed("/ext.xml", feed);
        ingest_external_epg(p, &panel.url("/ext.xml"), now(), fed, &HashSet::new()).await
    }

    #[test]
    fn placeholder_titles_fold_case_and_punctuation() {
        assert!(is_placeholder_title(Some("No Match Today")));
        assert!(is_placeholder_title(Some("  SIGN-OFF! ")));
        assert!(!is_placeholder_title(Some("Unknown")));
        assert!(!is_placeholder_title(None));
    }

    #[tokio::test]
    async fn recovery_invalid_programme_times_cannot_replace_a_good_schedule() {
        let (p, _dir) = db().await;
        let panel = Panel::start().await;
        programme(&p, "news.us", "10:30", "11:00", "Keep this").await;
        let incoming = xml(
            &[],
            &[
                ("news.us", "10:35", "10:10", "Backwards"),
                ("news.us", "10:50", "10:50", "Off air"),
                ("other.us", "10:00", "11:00", "Valid"),
            ],
        );
        assert_eq!(provider(&p, &panel, incoming).await.unwrap(), 1);
        assert_eq!(
            schedule(&p, "news.us").await,
            rows(&[("10:30", "Keep this")])
        );
        assert_eq!(schedule(&p, "other.us").await, rows(&[("10:00", "Valid")]));
    }

    #[tokio::test]
    async fn recovery_a_corrected_guide_row_survives_an_old_backwards_entry_with_the_same_key() {
        let (p, _dir) = db().await;
        let panel = Panel::start().await;
        programme(&p, "news.us", "10:35", "10:10", "Old").await;
        let incoming = xml(
            &[],
            &[
                ("news.us", "10:35", "11:10", "Corrected"),
                ("sports.us", "11:00", "12:00", "Other station"),
            ],
        );
        assert_eq!(provider(&p, &panel, incoming).await.unwrap(), 2);
        assert_eq!(
            schedule(&p, "news.us").await,
            rows(&[("10:35", "Corrected")])
        );
        assert_eq!(
            schedule(&p, "sports.us").await,
            rows(&[("11:00", "Other station")])
        );
    }

    #[tokio::test]
    async fn replaces_a_rescheduled_lineup_instead_of_interleaving_it() {
        let (p, _d) = db().await;
        let panel = Panel::start().await;
        channel(
            &p,
            200163548,
            "US: Cinemax Classics",
            Some("cinemaxclassics.us"),
        )
        .await;
        provider(
            &p,
            &panel,
            xml(
                &[],
                &[
                    (
                        "cinemaxclassics.us",
                        "02:39",
                        "04:01",
                        "Godzilla vs. Megalon",
                    ),
                    (
                        "cinemaxclassics.us",
                        "04:01",
                        "05:23",
                        "Godzilla Raids Again",
                    ),
                    ("showtime.us", "02:15", "04:15", "Patriot Games"),
                ],
            ),
        )
        .await
        .unwrap();
        provider(
            &p,
            &panel,
            xml(
                &[],
                &[
                    ("cinemaxclassics.us", "01:56", "03:32", "Just Friends"),
                    ("cinemaxclassics.us", "03:32", "04:58", "Son of Godzilla"),
                    ("cinemaxclassics.us", "04:58", "06:45", "The Usual Suspects"),
                ],
            ),
        )
        .await
        .unwrap();
        assert_eq!(
            schedule(&p, "cinemaxclassics.us").await,
            rows(&[
                ("01:56", "Just Friends"),
                ("03:32", "Son of Godzilla"),
                ("04:58", "The Usual Suspects")
            ])
        );
        // An id this sync did not deliver keeps its schedule.
        assert_eq!(
            schedule(&p, "showtime.us").await,
            rows(&[("02:15", "Patriot Games")])
        );
    }

    #[tokio::test]
    async fn a_failed_fetch_leaves_every_schedule_as_it_was() {
        let (p, _d) = db().await;
        let panel = Panel::start().await;
        channel(
            &p,
            200163548,
            "US: Cinemax Classics",
            Some("cinemaxclassics.us"),
        )
        .await;
        provider(
            &p,
            &panel,
            xml(
                &[],
                &[("cinemaxclassics.us", "01:56", "03:32", "Just Friends")],
            ),
        )
        .await
        .unwrap();
        // Past one parser batch (8 MB), so many write batches are staged before
        // the feed turns out malformed.
        let mut body = String::from("<tv>");
        let start = at("02:00");
        for i in 0..60_000 {
            let s = start + chrono::TimeDelta::minutes(i);
            let f = |d: DateTime<Utc>| d.format("%Y%m%d%H%M%S +0000").to_string();
            body += &format!(
                "<programme channel=\"cinemaxclassics.us\" start=\"{}\" stop=\"{}\"><title>Partial</title></programme>\n",
                f(s),
                f(s + chrono::TimeDelta::minutes(1))
            );
        }
        body += "<programme channel=\"x\" start=\"20261015000000 +0000\" stop=\"20261015010000 +0000\"><title>A & B</title></programme></tv>";
        let err = provider(&p, &panel, body).await.unwrap_err();
        assert!(err.starts_with("xmltv_parse"), "{err}");
        assert_eq!(
            schedule(&p, "cinemaxclassics.us").await,
            rows(&[("01:56", "Just Friends")])
        );
    }

    #[tokio::test]
    async fn stores_no_filler_so_an_id_with_only_filler_has_no_epg() {
        let (p, _d) = db().await;
        let panel = Panel::start().await;
        channel(&p, 200168129, "US: FOX 13 Memphis (WHBQ)", Some("fox.us")).await;
        programme(&p, "fox.us", "00:00", "04:00", "No Match Today").await;
        let stored = provider(
            &p,
            &panel,
            xml(
                &[],
                &[
                    ("fox.us", "00:00", "04:00", "No Match Today"),
                    ("fox.us", "02:00", "10:00", "SIGN OFF"),
                    ("outdoorchannel.us", "02:05", "06:05", "Channel Off Air"),
                    ("outdoorchannel.us", "03:00", "03:30", "Guns &amp; Ammo TV"),
                ],
            ),
        )
        .await
        .unwrap();
        assert_eq!(stored, 1);
        assert!(schedule(&p, "fox.us").await.is_empty());
        // A callsign station never falls back to the bare network id.
        assert_eq!(listed(&p, 200168129).await, None);
        assert_eq!(
            schedule(&p, "outdoorchannel.us").await,
            rows(&[("03:00", "Guns & Ammo TV")])
        );
    }

    #[tokio::test]
    async fn drops_a_stored_programme_still_airing_when_the_lineup_starts_later() {
        let (p, _d) = db().await;
        let panel = Panel::start().await;
        channel(&p, 1, "US: X", Some("x.us")).await;
        provider(
            &p,
            &panel,
            xml(&[], &[("x.us", "03:00", "05:00", "Old movie")]),
        )
        .await
        .unwrap();
        provider(
            &p,
            &panel,
            xml(&[], &[("x.us", "03:30", "05:30", "Rescheduled movie")]),
        )
        .await
        .unwrap();
        assert_eq!(
            schedule(&p, "x.us").await,
            rows(&[("03:30", "Rescheduled movie")])
        );
    }

    #[tokio::test]
    async fn lists_showtime_west_on_showtimewest_with_west_times() {
        let (p, _d) = db().await;
        let panel = Panel::start().await;
        channel(&p, 5866, "US Showtime West (S)", Some("showtimewest.us")).await;
        channel(&p, 400124927, "US: SHOWTIME WEST", None).await;
        channel(&p, 200163566, "US: Showtime", Some("showtime.us")).await;
        sqlx::query(
            "UPDATE channels SET epg_resolved_id = 'showtime2west.us' WHERE stream_id = 5866",
        )
        .execute(&p)
        .await
        .unwrap();
        provider(
            &p,
            &panel,
            xml(
                &[
                    ("showtime.us", "Showtime"),
                    ("showtime2west.us", "Showtime 2 West"),
                    ("showtimewest.us", "Showtime West"),
                ],
                &[
                    ("showtime.us", "00:00", "02:15", "V for Vendetta"),
                    ("showtime.us", "02:15", "04:15", "Patriot Games"),
                    ("showtime2west.us", "03:00", "05:00", "The Return"),
                ],
            ),
        )
        .await
        .unwrap();
        assert_eq!(listed(&p, 5866).await.as_deref(), Some("showtimewest.us"));
        assert_eq!(
            listed(&p, 400124927).await.as_deref(),
            Some("showtimewest.us")
        );
        assert_eq!(
            schedule(&p, "showtimewest.us").await,
            rows(&[("03:00", "V for Vendetta"), ("05:15", "Patriot Games")])
        );
    }

    async fn west_db() -> (SqlitePool, tempfile::TempDir) {
        let (p, d) = db().await;
        for (id, tvg) in [
            (200163566, "showtime.us"),
            (5866, "showtimewest.us"),
            (7, "hgtvwest.us"),
        ] {
            channel(&p, id, &id.to_string(), Some(tvg)).await;
        }
        programme(&p, "showtime.us", "00:00", "02:15", "V for Vendetta").await;
        programme(&p, "showtime.us", "02:15", "04:15", "Patriot Games").await;
        (p, d)
    }
    fn no_fed() -> HashSet<String> {
        HashSet::new()
    }

    #[tokio::test]
    async fn a_west_feed_with_no_guide_gets_the_east_schedule_three_hours_later() {
        let (p, _d) = west_db().await;
        let w = derive_west_feed_epg(&p, &no_fed()).await.unwrap();
        assert_eq!((w.channels, w.programmes), (1, 2));
        assert_eq!(
            schedule(&p, "showtimewest.us").await,
            rows(&[("03:00", "V for Vendetta"), ("05:15", "Patriot Games")])
        );
        // Idempotent, and it follows a later East change on the next sync.
        sqlx::query("UPDATE epg_programs SET title = 'Sleeping Dogs' WHERE channel_id = 'showtime.us' AND title = 'Patriot Games'")
            .execute(&p)
            .await
            .unwrap();
        assert_eq!(
            derive_west_feed_epg(&p, &no_fed()).await.unwrap().channels,
            1
        );
        assert_eq!(
            schedule(&p, "showtimewest.us").await,
            rows(&[("03:00", "V for Vendetta"), ("05:15", "Sleeping Dogs")])
        );
    }

    #[tokio::test]
    async fn west_copies_keep_going_after_the_east_source_ages_out() {
        let (p, _d) = west_db().await;
        derive_west_feed_epg(&p, &no_fed()).await.unwrap();
        sqlx::query("DELETE FROM epg_programs WHERE channel_id = 'showtime.us' AND title = 'V for Vendetta'")
            .execute(&p)
            .await
            .unwrap();
        assert_eq!(
            derive_west_feed_epg(&p, &no_fed()).await.unwrap().channels,
            1
        );
        assert_eq!(schedule(&p, "showtimewest.us").await.len(), 2);
    }

    #[tokio::test]
    async fn west_copies_are_replaced_when_an_east_programme_moves() {
        let (p, _d) = west_db().await;
        derive_west_feed_epg(&p, &no_fed()).await.unwrap();
        sqlx::query("UPDATE epg_programs SET start_utc = '2026-10-15T02:30:00.000Z' WHERE channel_id = 'showtime.us' AND title = 'Patriot Games'")
            .execute(&p)
            .await
            .unwrap();
        derive_west_feed_epg(&p, &no_fed()).await.unwrap();
        assert_eq!(
            schedule(&p, "showtimewest.us").await,
            rows(&[("03:00", "V for Vendetta"), ("05:30", "Patriot Games")])
        );
    }

    #[tokio::test]
    async fn a_west_feed_with_its_own_listings_or_a_provider_feed_is_left_alone() {
        let (p, _d) = west_db().await;
        programme(&p, "showtimewest.us", "03:30", "05:00", "Real West Listing").await;
        assert_eq!(
            derive_west_feed_epg(&p, &no_fed()).await.unwrap(),
            WestFeeds {
                channels: 0,
                programmes: 0,
                ids: vec!["showtimewest.us".into()]
            }
        );
        let fed = HashSet::from(["showtimewest.us".to_string()]);
        assert_eq!(
            derive_west_feed_epg(&p, &fed).await.unwrap(),
            WestFeeds {
                channels: 0,
                programmes: 0,
                ids: vec![]
            }
        );
        assert_eq!(
            schedule(&p, "showtimewest.us").await,
            rows(&[("03:30", "Real West Listing")])
        );
    }

    #[test]
    fn west_stems_skip_regional_networks() {
        assert_eq!(west_stem("showtimewest.us"), Some("showtime"));
        assert_eq!(west_stem("fsmidwest.us"), None);
        assert_eq!(west_stem("west.us"), None);
        assert_eq!(west_stem("hbowest.ca"), None);
    }

    fn defs(d: &[(&str, &[&str])]) -> Vec<ChannelDef> {
        d.iter()
            .map(|(id, names)| ChannelDef {
                id: id.to_string(),
                names: names.iter().map(|n| n.to_string()).collect(),
            })
            .collect()
    }
    fn set(ids: &[&str]) -> HashSet<String> {
        ids.iter().map(|s| s.to_string()).collect()
    }

    #[tokio::test]
    async fn resolution_prefers_the_callsign_id_whose_schedule_runs_latest() {
        let (p, _d) = db().await;
        channel(
            &p,
            200168354,
            "US: NBC 11 Minneapolis (KARE)",
            Some("dubai.ae"),
        )
        .await;
        programme(
            &p,
            "nbckare11minneapolis.us",
            "2026-10-14T01:00",
            "2026-10-14T02:00",
            "KARE 11 News at 10",
        )
        .await;
        programme(
            &p,
            "nbckare.us",
            "2026-10-16T11:00",
            "2026-10-16T12:00",
            "KARE 11 News at 10",
        )
        .await;
        let d = defs(&[
            ("nbckare.us", &[]),
            ("nbckare11minneapolis.us", &[]),
            ("dubai.ae", &[]),
        ]);
        resolve_epg_channels(
            &p,
            &d,
            set(&["nbckare.us", "nbckare11minneapolis.us", "dubai.ae"]),
        )
        .await
        .unwrap();
        assert_eq!(resolved(&p, 200168354).await.as_deref(), Some("nbckare.us"));
    }

    #[tokio::test]
    async fn resolution_takes_a_refused_provider_tag_off_the_guide() {
        let (p, _d) = db().await;
        channel(
            &p,
            200168495,
            "US: MY 38 Boston (WSBK)",
            Some("aljazeera.arabic.net"),
        )
        .await;
        channel(
            &p,
            200168388,
            "US: FOX 13 Seattle (KCPQ)",
            Some("aljazeera.arabic.net"),
        )
        .await;
        channel(&p, 200168199, "US: ABC 3 Mobile (WEAR)", Some("dubai.ae")).await;
        channel(&p, 7, "US: Al Jazeera Arabic", Some("aljazeera.arabic.net")).await;
        programme(
            &p,
            "aljazeera.arabic.net",
            "01:00",
            "02:00",
            "Al Jazeera News",
        )
        .await;
        let d = defs(&[("aljazeera.arabic.net", &["Al Jazeera Arabic"])]);
        resolve_epg_channels(&p, &d, set(&["aljazeera.arabic.net"]))
            .await
            .unwrap();
        for id in [200168495, 200168388, 200168199] {
            assert_eq!(resolved(&p, id).await.as_deref(), Some(""));
            assert_eq!(listed(&p, id).await, None);
        }
        assert_eq!(listed(&p, 7).await.as_deref(), Some("aljazeera.arabic.net"));
    }

    #[tokio::test]
    async fn resolution_gives_a_dead_tvg_id_the_one_its_us_twins_carry() {
        let (p, _d) = db().await;
        channel(&p, 36206, "US CMT (A)", Some("cmt.us")).await;
        channel(&p, 67730, "US CMT (East) (H)", Some("cmt.us")).await;
        channel(&p, 30800, "US CMT (S)", Some("cmt.east.us")).await;
        channel(&p, 1, "UK: CMT", Some("cmt.uk")).await;
        let d = defs(&[("cmt.us", &[]), ("cmt.uk", &[]), ("cmt.hd.us2", &["CMT"])]);
        resolve_epg_channels(&p, &d, set(&["cmt.us", "cmt.uk", "cmt.hd.us2"]))
            .await
            .unwrap();
        assert_eq!(resolved(&p, 30800).await.as_deref(), Some("cmt.us"));
        assert_eq!(resolved(&p, 1).await.as_deref(), Some("cmt.uk"));
    }

    #[tokio::test]
    async fn external_resolves_by_name_and_stores_the_in_window_programme() {
        let (p, _d) = db().await;
        let panel = Panel::start().await;
        channel(&p, 100, "US: ESPN", None).await;
        let r = external(
            &p,
            &panel,
            xml(
                &[("espn.us", "ESPN")],
                &[("espn.us", "03:20", "04:20", "Game")],
            ),
        )
        .await;
        assert!(r.ok, "{r:?}");
        assert_eq!((r.channels_matched, r.programmes_stored), (1, 1));
        assert_eq!(resolved(&p, 100).await.as_deref(), Some("espn.us"));
        assert_eq!(count(&p, "espn.us").await, 1);
        assert_eq!(panel.feed_hits(), vec!["/ext.xml"]);
    }

    #[tokio::test]
    async fn external_does_not_honor_a_junk_tvg_id_it_happens_to_define() {
        let (p, _d) = db().await;
        let panel = Panel::start().await;
        channel(&p, 200168199, "US: ABC 3 Mobile (WEAR)", Some("dubai.ae")).await;
        channel(&p, 7, "US: Al Jazeera", Some("aljazeera.english.net")).await;
        external(
            &p,
            &panel,
            xml(
                &[
                    ("dubai.ae", "Dubai TV"),
                    ("aljazeera.english.net", "Al Jazeera English"),
                ],
                &[
                    ("dubai.ae", "03:20", "04:20", "Shark Tank :Season 4"),
                    ("aljazeera.english.net", "03:20", "04:20", "News"),
                ],
            ),
        )
        .await;
        assert_eq!(resolved(&p, 200168199).await, None);
        assert_eq!(count(&p, "dubai.ae").await, 0);
        assert_eq!(
            resolved(&p, 7).await.as_deref(),
            Some("aljazeera.english.net")
        );
    }

    #[tokio::test]
    async fn external_lists_a_station_under_whichever_of_its_ids_has_programmes() {
        let (p, _d) = db().await;
        let panel = Panel::start().await;
        channel(
            &p,
            1,
            "US: NBC 2 Orlando (WESH)",
            Some("wesh-ld.us_locals1"),
        )
        .await;
        channel(&p, 2, "US NBC 2 (WESH) Orlando (H)", None).await;
        channel(&p, 3, "US: FOX 7 Miami (WSVN)", None).await;
        external(
            &p,
            &panel,
            xml(
                &[
                    ("wesh-dt.us_locals1", "WESH-DT"),
                    ("wesh-ld.us_locals1", "WESH-LD"),
                    ("wsvn-dt.us_locals1", "WSVN-DT"),
                    ("wsvn-dt2.us_locals1", "WSVN-DT2"),
                ],
                &[
                    ("wesh-ld.us_locals1", "03:20", "04:20", "WESH 2 News"),
                    ("wsvn-dt.us_locals1", "03:20", "04:20", "7 News"),
                    ("wsvn-dt2.us_locals1", "03:20", "05:20", "Cozi"),
                ],
            ),
        )
        .await;
        assert_eq!(resolved(&p, 1).await.as_deref(), Some("wesh-ld.us_locals1"));
        assert_eq!(resolved(&p, 2).await.as_deref(), Some("wesh-ld.us_locals1"));
        assert_eq!(resolved(&p, 3).await.as_deref(), Some("wsvn-dt.us_locals1"));
    }

    #[tokio::test]
    async fn external_lists_a_station_under_the_id_whose_schedule_runs_latest() {
        let (p, _d) = db().await;
        let panel = Panel::start().await;
        channel(&p, 1, "US: NBC 11 Minneapolis (KARE)", None).await;
        let kare = [
            ("nbckare.us", "NBC KARE"),
            ("nbckare11minneapolis.us", "NBC KARE 11 Minneapolis"),
        ];
        external(
            &p,
            &panel,
            xml(
                &kare,
                &[
                    ("nbckare.us", "03:20", "2026-10-18T03:20", "KARE 11 News"),
                    ("nbckare11minneapolis.us", "03:20", "04:20", "KARE 11 News"),
                ],
            ),
        )
        .await;
        assert_eq!(resolved(&p, 1).await.as_deref(), Some("nbckare.us"));
    }

    #[tokio::test]
    async fn external_counts_a_schedule_an_earlier_feed_stored_when_ranking() {
        let (p, _d) = db().await;
        let panel = Panel::start().await;
        channel(&p, 1, "US: NBC 11 Minneapolis (KARE)", None).await;
        programme(
            &p,
            "nbckare.us",
            "03:20",
            "2026-10-18T03:20",
            "KARE 11 News",
        )
        .await;
        let kare = [
            ("nbckare.us", "NBC KARE"),
            ("nbckare11minneapolis.us", "NBC KARE 11 Minneapolis"),
        ];
        let mut fed = set(&["nbckare.us"]);
        external_fed(
            &p,
            &panel,
            xml(
                &kare,
                &[("nbckare11minneapolis.us", "03:20", "04:20", "KARE 11 News")],
            ),
            &mut fed,
        )
        .await;
        assert_eq!(resolved(&p, 1).await.as_deref(), Some("nbckare.us"));
        assert!(
            fed.contains("nbckare11minneapolis.us"),
            "stored ids join fed"
        );
    }

    #[tokio::test]
    async fn external_stores_nothing_for_unmatched_stale_or_far_programmes() {
        let (p, _d) = db().await;
        let panel = Panel::start().await;
        channel(&p, 100, "US: ESPN", None).await;
        for progs in [
            [("unmatched.zz", "03:20", "04:20", "Show")],
            [("espn.us", "2026-10-13T03:00", "2026-10-13T04:00", "Stale")],
            [(
                "espn.us",
                "2026-11-14T03:00",
                "2026-11-14T04:00",
                "Beyond the horizon",
            )],
        ] {
            let r = external(&p, &panel, xml(&[("espn.us", "ESPN")], &progs)).await;
            assert!(r.ok);
            assert_eq!(
                (r.channels_matched, r.programmes_stored),
                (0, 0),
                "{progs:?}"
            );
        }
        assert_eq!(resolved(&p, 100).await, None);
        assert_eq!(
            count(&p, "espn.us").await + count(&p, "unmatched.zz").await,
            0
        );
    }

    #[tokio::test]
    async fn external_leaves_an_already_resolved_channel_alone() {
        let (p, _d) = db().await;
        let panel = Panel::start().await;
        channel(&p, 100, "US: ESPN", None).await;
        sqlx::query("UPDATE channels SET epg_resolved_id = 'provider.id' WHERE stream_id = 100")
            .execute(&p)
            .await
            .unwrap();
        let r = external(
            &p,
            &panel,
            xml(
                &[("espn.us", "ESPN")],
                &[("espn.us", "03:20", "04:20", "Game")],
            ),
        )
        .await;
        assert_eq!((r.channels_matched, r.programmes_stored), (0, 0));
        assert_eq!(resolved(&p, 100).await.as_deref(), Some("provider.id"));
        assert_eq!(count(&p, "espn.us").await, 0);
    }

    #[tokio::test]
    async fn external_errors_come_back_as_a_failed_result() {
        let (p, _d) = db().await;
        let panel = Panel::start().await;
        panel.set_feed_status("/ext.xml", 503);
        let r =
            ingest_external_epg(&p, &panel.url("/ext.xml"), now(), &mut no_fed(), &no_fed()).await;
        assert_eq!(
            r,
            ExternalResult {
                url: panel.url("/ext.xml"),
                ok: false,
                channels_matched: 0,
                programmes_stored: 0,
                ids_replaced: None,
                placeholders_dropped: None,
                error: Some("http_503".into()),
            }
        );
        assert_eq!(
            serde_json::to_value(&r).unwrap(),
            serde_json::json!({"url": panel.url("/ext.xml"), "ok": false, "channelsMatched": 0, "programmesStored": 0, "error": "http_503"})
        );
        // Nothing listens on port 1.
        let r =
            ingest_external_epg(&p, "http://127.0.0.1:1/x", now(), &mut no_fed(), &no_fed()).await;
        assert!(
            !r.ok
                && r.error
                    .as_deref()
                    .unwrap()
                    .starts_with("external_epg_failed"),
            "{r:?}"
        );
    }

    #[tokio::test]
    async fn external_refuses_a_redirect_into_metadata_or_loopback() {
        let (p, _d) = db().await;
        let panel = Panel::start().await;
        channel(&p, 100, "US: ESPN", None).await;
        for target in [
            "http://169.254.169.254/latest/meta-data/iam/security-credentials/",
            "http://localhost:8000/admin",
        ] {
            panel.set_feed_redirect("/ext.xml", target);
            let r =
                ingest_external_epg(&p, &panel.url("/ext.xml"), now(), &mut no_fed(), &no_fed())
                    .await;
            let err = r.error.unwrap();
            assert!(err.starts_with("external_epg_blocked"), "{err}");
            assert_eq!(r.programmes_stored, 0);
        }
        assert!(
            panel.feed_hits().iter().all(|h| h == "/ext.xml"),
            "only the trusted origin was dialed"
        );
        assert_eq!(resolved(&p, 100).await, None);
    }

    #[tokio::test]
    async fn an_empty_source_leaves_the_channel_for_a_working_fallback() {
        let (p, _d) = db().await;
        let panel = Panel::start().await;
        channel(&p, 100, "US: ESPN", None).await;
        let r = external(&p, &panel, xml(&[("espn.us", "ESPN")], &[])).await;
        assert!(r.ok);
        assert_eq!((r.channels_matched, r.programmes_stored), (0, 0));
        assert_eq!(resolved(&p, 100).await, None);
        let r = external(
            &p,
            &panel,
            xml(
                &[("fallback.espn", "ESPN")],
                &[("fallback.espn", "03:20", "04:20", "Game")],
            ),
        )
        .await;
        assert_eq!(r.programmes_stored, 1);
        assert_eq!(resolved(&p, 100).await.as_deref(), Some("fallback.espn"));
    }

    #[tokio::test]
    async fn persisted_external_schedules_are_not_coverage_from_the_current_provider_feed() {
        let (p, _d) = db().await;
        let panel = Panel::start().await;
        channel(&p, 100, "US: ESPN", Some("espn.us")).await;
        external(
            &p,
            &panel,
            xml(
                &[("espn.us", "ESPN")],
                &[("espn.us", "03:20", "04:20", "Original")],
            ),
        )
        .await;
        resolve_epg_channels(&p, &[], HashSet::new()).await.unwrap();
        let r = external(
            &p,
            &panel,
            xml(
                &[("espn.us", "ESPN")],
                &[("espn.us", "04:20", "05:20", "Updated")],
            ),
        )
        .await;
        assert_eq!(r.programmes_stored, 1);
        assert_eq!(
            schedule(&p, "espn.us").await,
            rows(&[("03:20", "Original"), ("04:20", "Updated")])
        );
    }

    #[tokio::test]
    async fn refresh_ingests_each_external_url_once_in_order() {
        let (p, _d) = db().await;
        let panel = Panel::start().await;
        channel(&p, 100, "US: ESPN", None).await;
        channel(&p, 200, "US: CNN", None).await;
        panel.set_feed(
            "/a.xml",
            xml(
                &[("espn.us", "ESPN")],
                &[("espn.us", "03:20", "04:20", "Game")],
            ),
        );
        panel.set_feed(
            "/b.xml",
            xml(
                &[("cnn.us", "CNN")],
                &[("cnn.us", "03:20", "04:20", "News")],
            ),
        );
        refresh(&p, &cfg(&panel, &["/a.xml", "/b.xml"]), now())
            .await
            .unwrap();
        assert_eq!(panel.feed_hits(), vec!["/xmltv.php", "/a.xml", "/b.xml"]);
        assert_eq!(
            (count(&p, "espn.us").await, count(&p, "cnn.us").await),
            (1, 1)
        );
    }

    /// An install with neither a provider nor a tuner downloads nothing.
    #[tokio::test]
    async fn the_antenna_guide_is_fetched_only_while_there_is_a_tuner() {
        let (p, _d) = db().await;
        let panel = Panel::start().await;
        let tuner = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let there = tuner.clone();
        let cfg = std::sync::Arc::new(cfg(&panel, &["/a.xml"]));
        let task = spawn_guide_only(p, cfg, move || {
            there.load(std::sync::atomic::Ordering::Relaxed)
        });
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(panel.feed_hits().is_empty());
        tuner.store(true, std::sync::atomic::Ordering::Relaxed);
        for _ in 0..200 {
            if !panel.feed_hits().is_empty() {
                task.abort();
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("never fetched");
    }

    #[tokio::test]
    async fn the_provider_feed_refuses_a_redirect_into_metadata_or_an_internal_host() {
        let (p, _d) = db().await;
        let panel = Panel::start().await;
        for target in [
            "http://169.254.169.254/latest/meta-data/",
            "http://recommender:8000/x",
        ] {
            panel.set_feed_redirect("/xmltv.php", target);
            let err = refresh(&p, &cfg(&panel, &[]), now()).await.unwrap_err();
            assert!(err.starts_with("xtream.xmltv_blocked"), "{err}");
            assert!(!err.contains("password"), "no creds in errors: {err}");
        }
        panel.set_feed_status("/xmltv.php", 401);
        assert_eq!(
            refresh(&p, &cfg(&panel, &[]), now()).await.unwrap_err(),
            "xtream.xmltv_401"
        );
        assert_eq!(count(&p, "leak.1").await, 0);
    }

    /// A raw HTTP server: sends `head` and `body`, then stalls or hangs up.
    async fn raw_server(head: String, body: Vec<u8>, stall: bool) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/feed.xml", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut req = [0u8; 4096];
            let _ = sock.read(&mut req).await;
            sock.write_all(head.as_bytes()).await.unwrap();
            sock.write_all(&body).await.unwrap();
            if stall {
                tokio::time::sleep(Duration::from_secs(60)).await;
            }
        });
        url
    }
    async fn open(url: &str, idle: Option<Duration>) -> Feed {
        {
            let http = feed_client(url).unwrap();
            let url = emerald_fetch::Url::parse(url).unwrap();
            Feed::new(send_guarded(&http, url, "test").await.unwrap(), idle)
        }
    }
    async fn drain(feed: &mut Feed) -> Result<(), String> {
        while feed.next().await?.is_some() {}
        Ok(())
    }
    fn gz(xml: &str) -> Vec<u8> {
        let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        std::io::Write::write_all(&mut e, xml.as_bytes()).unwrap();
        e.finish().unwrap()
    }
    fn many(n: usize) -> String {
        let p = "<programme channel=\"a.us\" start=\"20261016000000 +0000\" stop=\"20261016010000 +0000\"><title>T</title></programme>";
        format!("<?xml version=\"1.0\"?><tv>{}</tv>", p.repeat(n))
    }

    #[tokio::test]
    async fn a_stalled_feed_hits_the_idle_timeout() {
        let body = gz(&many(5000));
        let url = raw_server(
            "HTTP/1.1 200 OK\r\ncontent-length: 999999\r\n\r\n".into(),
            body[..1024].to_vec(),
            true,
        )
        .await;
        let mut feed = open(&url, Some(Duration::from_millis(200))).await;
        assert_eq!(drain(&mut feed).await.unwrap_err(), "epg_idle_timeout");
    }

    #[tokio::test]
    async fn a_connection_reset_mid_gzip_or_a_truncated_gzip_fails_the_feed() {
        let body = gz(&many(5000));
        let half = body[..body.len() / 2].to_vec();
        let url = raw_server(
            format!("HTTP/1.1 200 OK\r\ncontent-length: {}\r\n\r\n", body.len()),
            half.clone(),
            false,
        )
        .await;
        assert!(drain(&mut open(&url, None).await).await.is_err());
        let url = raw_server(
            format!("HTTP/1.1 200 OK\r\ncontent-length: {}\r\n\r\n", half.len()),
            half,
            false,
        )
        .await;
        let err = drain(&mut open(&url, None).await).await.unwrap_err();
        assert!(err.starts_with("xmltv_gunzip"), "{err}");
    }

    #[tokio::test]
    async fn keep_channels_drops_other_channels_once_the_first_programmes_arrive() {
        // Larger than one parser batch (8 MB).
        let mut body = String::from("<tv>");
        for i in 0..120_000 {
            let id = if i % 2 == 1 { "b.us" } else { "a.us" };
            body += &format!(
                "<programme channel=\"{id}\" start=\"20261016000000 +0000\" stop=\"20261016010000 +0000\"><title>Show {i}</title></programme>\n"
            );
        }
        body += "</tv>";
        let panel = Panel::start().await;
        panel.set_feed("/big.xml", body);
        let mut feed = open(&panel.url("/big.xml"), None).await;
        let (mut a, mut b, mut asked) = (0, 0, 0);
        while let Some(batch) = feed.next().await.unwrap() {
            if asked == 0 && !batch.programmes.is_empty() {
                asked += 1;
                feed.keep_channels(["a.us".to_string()]);
            }
            for r in batch.programmes {
                if r.channel_id == "a.us" {
                    a += 1
                } else {
                    b += 1
                }
            }
        }
        assert_eq!((asked, a), (1, 60_000));
        // Only the batch parsed before keep_channels still carries b.us rows.
        assert!(b > 0 && b < 60_000, "{b}");
    }
}
