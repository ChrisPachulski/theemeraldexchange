//! Series rules: "record every (new) episode of this", and the expander that
//! turns the guide into recordings.
//!
//! The guide is rebuilt on every sync (rows are deleted and re-inserted) and
//! may show only the next few hours, so nothing here refers to a guide row by
//! key. A recording made by a rule carries the episode's identity by value,
//! and every run of [`expand`] starts from what the guide shows now:
//!
//! 1. Recordings already made by a rule are matched to the guide again. One
//!    whose programme moved follows it; one whose programme is gone from a
//!    guide that still covers its slot is removed.
//! 2. Each rule's airings are grouped into episodes. An episode nobody has
//!    recorded, scheduled or cancelled gets a recording on its earliest
//!    airing.
//! 3. The planner runs over everything pending with each episode's other
//!    airings as alternates, and a recording that lost its slot moves to a
//!    repeat that fits.
//! 4. Finished episodes go to the rule's history (so a repeat is not recorded
//!    again once the recording is deleted) and keep-last-N prunes.
//!
//! Running it twice changes nothing the second time.

use std::collections::{HashMap, HashSet};

use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use chrono::{DateTime, Utc};
use futures_util::StreamExt;
use serde::Serialize;
use serde_json::{Value, json};
use sqlx::SqlitePool;

use super::plan::{self, Outcome};
use super::{
    DEFAULT_EXTEND_SECS, DEFAULT_PAD_START_SECS, DEFAULT_PAD_STOP_SECS, MAX_EXTEND_SECS,
    MAX_PAD_SECS, NewRecording, Recorder, Recording, dto, js_string, ms_i, opt_int, plan_items,
    recorder, remove_files, reschedule, source_group,
};
use crate::api::{ApiResult, AppState, Claims, bad, db, error, js_date, json_ok, require_admin};
use crate::catalog::EFFECTIVE_EPG;
use crate::xtream::iso;

pub const MAX_PRIORITY: i64 = 100;
/// One programme on many duplicate channels (HD/SD/backup feeds of the same
/// guide id): this many are kept as alternates.
const MAX_CHANNELS_PER_AIRING: usize = 3;
/// A programme found again within this much of where it was has moved; any
/// further and it is another showing.
const MOVE_WINDOW_MS: i64 = 6 * 3600 * 1000;
/// An airing with less than this left is not worth starting.
const MIN_REMAINING_MS: i64 = 60 * 1000;
/// How many other showings of an episode a conflict lists.
const MAX_OTHER_AIRINGS: usize = 12;
/// A completed recording missing more than this share of its programme does
/// not count as recorded: a repeat is taken.
const GOOD_ENOUGH: f64 = 0.9;

// ---- guide rows and episode identity -----------------------------------------------

/// A guide row with the episode metadata the XMLTV parser keeps.
#[derive(Clone, Debug, Default, PartialEq, Serialize, sqlx::FromRow)]
pub struct GuideRow {
    pub channel_id: String,
    pub start_utc: String,
    pub stop_utc: String,
    pub title: Option<String>,
    pub sub_title: Option<String>,
    pub season: Option<i64>,
    pub episode: Option<i64>,
    pub is_new: bool,
    pub is_repeat: bool,
    pub is_live: bool,
    pub category: Option<String>,
    pub series_id: Option<String>,
    pub program_id: Option<String>,
    pub original_air_date: Option<String>,
}

const GUIDE_COLUMNS: &str = "channel_id, start_utc, stop_utc, title, sub_title, season, episode, \
     is_new, is_repeat, is_live, category, series_id, program_id, original_air_date";

const SPORTS: [&str; 16] = [
    "sport",
    "football",
    "soccer",
    "basketball",
    "baseball",
    "hockey",
    "golf",
    "tennis",
    "racing",
    "boxing",
    "wrestling",
    "rugby",
    "cricket",
    "nfl",
    "nba",
    "mlb",
];

impl GuideRow {
    /// A programme that tends to run past its slot: flagged live, or sports.
    pub fn runs_over(&self) -> bool {
        self.is_live
            || self.category.as_deref().is_some_and(|c| {
                let c = c.to_lowercase();
                SPORTS.iter().any(|w| c.contains(w))
            })
    }

    /// A first showing, as far as the feed says: flagged new, or not flagged
    /// a repeat and (when it gives an original air date) first aired within
    /// a day of this showing. A feed that says nothing either way counts as
    /// new, since recording a repeat beats missing an episode; the episode
    /// dedupe keeps it to once.
    pub fn looks_new(&self) -> bool {
        if self.is_new {
            return true;
        }
        if self.is_repeat {
            return false;
        }
        match (&self.original_air_date, js_date(&self.start_utc)) {
            (Some(d), Some(start)) => chrono::NaiveDate::parse_from_str(d, "%Y%m%d")
                .is_ok_and(|d| (start.date_naive() - d).num_days().abs() <= 1),
            _ => true,
        }
    }
}

/// Decorations guides put around a title, dropped before matching.
const DECORATIONS: [&str; 10] = [
    "\u{1d3a}\u{1d49}\u{02b7}",         // superscript "New"
    "\u{1d38}\u{1da6}\u{1d5b}\u{1d49}", // superscript "Live"
    "(new)",
    "[new]",
    "(live)",
    "[live]",
    "(repeat)",
    "[repeat]",
    "(r)",
    "(hd)",
];

/// The key two spellings of one title share: lowercase, decorations and a
/// leading "New:" / "Live:" dropped, every run of non-alphanumerics one space.
pub fn normalize_title(title: &str) -> String {
    let mut t = title.to_lowercase();
    for d in DECORATIONS {
        t = t.replace(d, " ");
    }
    let mut t = t.trim();
    for prefix in ["new:", "live:", "new -", "live -"] {
        if let Some(rest) = t.strip_prefix(prefix) {
            t = rest.trim();
        }
    }
    let mut out = String::with_capacity(t.len());
    for c in t.chars() {
        if c.is_alphanumeric() {
            out.push(c);
        } else if !out.ends_with(' ') && !out.is_empty() {
            out.push(' ');
        }
    }
    out.truncate(out.trim_end().len());
    out
}

/// What makes an airing "this episode", by value.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Episode {
    pub series_id: Option<String>,
    pub title_norm: String,
    pub program_id: Option<String>,
    pub season: Option<i64>,
    pub episode: Option<i64>,
    /// Normalised sub-title.
    pub sub_title: Option<String>,
    pub original_air_date: Option<String>,
    /// Empty for a history entry.
    pub start_utc: String,
}

fn non_empty(s: Option<&String>) -> Option<String> {
    s.map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

impl Episode {
    pub fn of(row: &GuideRow) -> Episode {
        Episode {
            series_id: non_empty(row.series_id.as_ref()),
            title_norm: normalize_title(row.title.as_deref().unwrap_or("")),
            program_id: non_empty(row.program_id.as_ref()),
            season: row.season,
            episode: row.episode,
            sub_title: row
                .sub_title
                .as_deref()
                .map(normalize_title)
                .filter(|s| !s.is_empty()),
            original_air_date: non_empty(row.original_air_date.as_ref()),
            start_utc: row.start_utc.clone(),
        }
    }

    pub fn of_recording(r: &Recording) -> Episode {
        Episode {
            series_id: non_empty(r.series_key.as_ref()),
            title_norm: normalize_title(&r.title),
            program_id: non_empty(r.program_id.as_ref()),
            season: r.season,
            episode: r.episode,
            sub_title: r
                .sub_title
                .as_deref()
                .map(normalize_title)
                .filter(|s| !s.is_empty()),
            original_air_date: non_empty(r.original_air_date.as_ref()),
            start_utc: r.start_utc.clone(),
        }
    }

    /// The programme id when it names one episode: a dd_progid "EP" id with
    /// an episode number, or a movie. "SH" (and "EP....0000") name the show.
    fn episode_pid(&self) -> Option<&str> {
        self.program_id
            .as_deref()
            .filter(|p| (p.starts_with("EP") && !p.ends_with("0000")) || p.starts_with("MV"))
    }

    /// True when anything but the air time tells this episode from another.
    pub fn has_identity(&self) -> bool {
        self.episode_pid().is_some()
            || self.episode.is_some()
            || self.sub_title.is_some()
            || self.original_air_date.is_some()
    }

    /// The feed's series id when both have one, else the normalised title.
    pub fn same_series(&self, o: &Episode) -> bool {
        match (&self.series_id, &o.series_id) {
            (Some(a), Some(b)) => a == b,
            _ => !self.title_norm.is_empty() && self.title_norm == o.title_norm,
        }
    }

    /// The same episode: same series, and the same showing time (a simulcast
    /// on another channel), else the first of these both carry: programme id,
    /// season/episode, sub-title, original air date. Two airings with none of
    /// those in common are different episodes: with nothing to tell a repeat
    /// by, each showing is recorded.
    pub fn same(&self, o: &Episode) -> bool {
        if !self.same_series(o) {
            return false;
        }
        if !self.start_utc.is_empty() && self.start_utc == o.start_utc {
            return true;
        }
        self.compare(o).unwrap_or(false)
    }

    /// Whether two airings are the same episode going by what they say of
    /// themselves, air time aside: the first of programme id, season/episode,
    /// sub-title and original air date that both carry. None when they have
    /// none of those in common (nothing to tell by).
    pub fn compare(&self, o: &Episode) -> Option<bool> {
        if let (Some(a), Some(b)) = (self.episode_pid(), o.episode_pid()) {
            return Some(a == b);
        }
        if let (Some(a), Some(b)) = (self.episode, o.episode) {
            return Some(a == b && self.season == o.season);
        }
        if let (Some(a), Some(b)) = (&self.sub_title, &o.sub_title) {
            return Some(a == b);
        }
        if let (Some(a), Some(b)) = (&self.original_air_date, &o.original_air_date) {
            return Some(a == b);
        }
        None
    }

    /// A stable name for the episode (the recording's `program_key`).
    pub fn key(&self) -> String {
        let series = self.series_id.as_deref().unwrap_or(&self.title_norm);
        if let Some(p) = self.episode_pid() {
            return format!("p:{p}");
        }
        if let Some(e) = self.episode {
            let season = self.season.map(|s| s.to_string()).unwrap_or_default();
            return format!("e:{series}:s{season}e{e}");
        }
        if let Some(s) = &self.sub_title {
            return format!("s:{series}:{s}");
        }
        if let Some(d) = &self.original_air_date {
            return format!("d:{series}:{d}");
        }
        format!("a:{series}:{}", self.start_utc)
    }
}

// ---- rules ---------------------------------------------------------------------------

#[derive(Clone, Debug, Default, PartialEq, Serialize, sqlx::FromRow)]
pub struct Rule {
    pub id: String,
    pub title: String,
    #[serde(skip)]
    pub title_norm: String,
    pub series_id: Option<String>,
    /// The channel it records from; with `any_channel`, the preferred one.
    pub channel_stream_id: Option<i64>,
    pub channel_name: Option<String>,
    pub any_channel: bool,
    pub new_only: bool,
    pub keep_last: Option<i64>,
    pub priority: i64,
    pub pad_start_secs: i64,
    pub pad_stop_secs: i64,
    /// auto (sports and live programmes) | always | never
    pub extend_mode: String,
    pub extend_secs: i64,
    pub enabled: bool,
    pub created_at: String,
    pub updated_at: String,
}

impl Rule {
    fn matches(&self, row: &GuideRow, title_norm: &str) -> bool {
        match (&self.series_id, &row.series_id) {
            (Some(a), Some(b)) => a == b,
            _ => !title_norm.is_empty() && self.title_norm == title_norm,
        }
    }

    fn extend_for(&self, row: &GuideRow) -> i64 {
        match self.extend_mode.as_str() {
            "always" => self.extend_secs,
            "never" => 0,
            _ if row.runs_over() => self.extend_secs,
            _ => 0,
        }
    }
}

fn truthy(v: &Value) -> Option<bool> {
    match v {
        Value::Bool(b) => Some(*b),
        Value::Number(n) => n.as_i64().filter(|n| (0..=1).contains(n)).map(|n| n == 1),
        _ => None,
    }
}

/// A rule from a JSON body. With `base` (an update) absent fields keep their
/// value; without, they take the defaults. Err is the stable error code.
pub fn parse_rule(body: &Value, base: Option<&Rule>) -> Result<Rule, &'static str> {
    let mut r = base.cloned().unwrap_or_else(|| Rule {
        pad_start_secs: DEFAULT_PAD_START_SECS,
        pad_stop_secs: DEFAULT_PAD_STOP_SECS,
        extend_mode: "auto".into(),
        extend_secs: DEFAULT_EXTEND_SECS,
        enabled: true,
        ..Rule::default()
    });
    let has = |k: &str| body.get(k).is_some_and(|v| !v.is_null());
    if has("title") {
        r.title = js_string(body.get("title")).trim().to_string();
    }
    if body.get("series_id").is_some() {
        r.series_id =
            Some(js_string(body.get("series_id")).trim().to_string()).filter(|s| !s.is_empty());
    }
    if body.get("channel_stream_id").is_some() {
        r.channel_stream_id = opt_int(body, "channel_stream_id").map_err(|()| "invalid_channel")?;
        if r.channel_stream_id.is_some_and(|c| c <= 0) {
            return Err("invalid_channel");
        }
        if !has("channel_name") {
            r.channel_name = None;
        }
    }
    if has("channel_name") {
        r.channel_name = Some(js_string(body.get("channel_name"))).filter(|s| !s.is_empty());
    }
    for (key, slot) in [
        ("any_channel", &mut r.any_channel),
        ("new_only", &mut r.new_only),
        ("enabled", &mut r.enabled),
    ] {
        if has(key) {
            *slot = truthy(&body[key]).ok_or("invalid_flag")?;
        }
    }
    if body.get("keep_last").is_some() {
        r.keep_last = opt_int(body, "keep_last").map_err(|()| "invalid_keep_last")?;
        if r.keep_last.is_some_and(|k| !(1..=10_000).contains(&k)) {
            return Err("invalid_keep_last");
        }
    }
    if let Some(p) = opt_int(body, "priority").map_err(|()| "invalid_priority")? {
        r.priority = p;
    }
    for (key, slot, max) in [
        ("pad_start_secs", &mut r.pad_start_secs, MAX_PAD_SECS),
        ("pad_stop_secs", &mut r.pad_stop_secs, MAX_PAD_SECS),
        ("extend_secs", &mut r.extend_secs, MAX_EXTEND_SECS),
    ] {
        if let Some(n) = opt_int(body, key).map_err(|()| "invalid_padding")? {
            *slot = n;
        }
        if !(0..=max).contains(slot) {
            return Err("invalid_padding");
        }
    }
    if has("extend_mode") {
        r.extend_mode = js_string(body.get("extend_mode"));
    }
    if !matches!(r.extend_mode.as_str(), "auto" | "always" | "never") {
        return Err("invalid_extend_mode");
    }
    if !(-MAX_PRIORITY..=MAX_PRIORITY).contains(&r.priority) {
        return Err("invalid_priority");
    }
    // A new rule on a provider channel gets no padding and no live-event
    // extension it was not sent: each extra minute there holds one of the
    // account's connections. A rule on a tuner channel keeps the defaults.
    let antenna = r.channel_stream_id.is_some_and(crate::tuner::is_tuner_id);
    if base.is_none() && !antenna {
        if !has("pad_start_secs") {
            r.pad_start_secs = 0;
        }
        if !has("pad_stop_secs") {
            r.pad_stop_secs = 0;
        }
        if !has("extend_mode") {
            r.extend_mode = "never".into();
        }
    }
    r.title_norm = normalize_title(&r.title);
    if r.title_norm.is_empty() {
        return Err("missing_title");
    }
    if r.channel_stream_id.is_none() && !r.any_channel {
        return Err("missing_channel");
    }
    Ok(r)
}

/// Named columns, for the reason given at `dvr::COLUMNS`.
const RULE_COLUMNS: &str = "id, title, title_norm, series_id, channel_stream_id, channel_name, \
     any_channel, new_only, keep_last, priority, pad_start_secs, pad_stop_secs, extend_mode, \
     extend_secs, enabled, created_at, updated_at";

fn select_rules(tail: &str) -> sqlx::AssertSqlSafe<String> {
    sqlx::AssertSqlSafe(format!("SELECT {RULE_COLUMNS} FROM dvr_rules {tail}"))
}

pub async fn list_rules(pool: &SqlitePool) -> sqlx::Result<Vec<Rule>> {
    sqlx::query_as(select_rules("ORDER BY priority DESC, created_at, id"))
        .fetch_all(pool)
        .await
}

pub async fn get_rule(pool: &SqlitePool, id: &str) -> sqlx::Result<Option<Rule>> {
    sqlx::query_as(select_rules("WHERE id = ?"))
        .bind(id)
        .fetch_optional(pool)
        .await
}

/// Insert (a new id) or rewrite `rule`.
pub async fn save_rule(pool: &SqlitePool, rule: &Rule, now: DateTime<Utc>) -> sqlx::Result<Rule> {
    let id = if rule.id.is_empty() {
        ulid::Ulid::generate().to_string()
    } else {
        rule.id.clone()
    };
    let now = iso(now);
    sqlx::query(
        "INSERT INTO dvr_rules (id, title, title_norm, series_id, channel_stream_id, channel_name,
            any_channel, new_only, keep_last, priority, pad_start_secs, pad_stop_secs, extend_mode,
            extend_secs, enabled, created_at, updated_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
         ON CONFLICT(id) DO UPDATE SET title = excluded.title, title_norm = excluded.title_norm,
            series_id = excluded.series_id, channel_stream_id = excluded.channel_stream_id,
            channel_name = excluded.channel_name, any_channel = excluded.any_channel,
            new_only = excluded.new_only, keep_last = excluded.keep_last,
            priority = excluded.priority, pad_start_secs = excluded.pad_start_secs,
            pad_stop_secs = excluded.pad_stop_secs, extend_mode = excluded.extend_mode,
            extend_secs = excluded.extend_secs, enabled = excluded.enabled,
            updated_at = excluded.updated_at",
    )
    .bind(&id)
    .bind(&rule.title)
    .bind(&rule.title_norm)
    .bind(&rule.series_id)
    .bind(rule.channel_stream_id)
    .bind(&rule.channel_name)
    .bind(rule.any_channel)
    .bind(rule.new_only)
    .bind(rule.keep_last)
    .bind(rule.priority)
    .bind(rule.pad_start_secs)
    .bind(rule.pad_stop_secs)
    .bind(&rule.extend_mode)
    .bind(rule.extend_secs)
    .bind(rule.enabled)
    .bind(&now)
    .bind(&now)
    .execute(pool)
    .await?;
    sqlx::query_as(select_rules("WHERE id = ?"))
        .bind(&id)
        .fetch_one(pool)
        .await
}

/// Delete a rule, the recordings it scheduled that have not started, and its
/// history. What it already recorded (or is recording) stays, unlinked.
pub async fn delete_rule(pool: &SqlitePool, id: &str) -> sqlx::Result<Option<u64>> {
    let mut tx = pool.begin().await?;
    let gone = sqlx::query("DELETE FROM dvr_rules WHERE id = ?")
        .bind(id)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    if gone == 0 {
        return Ok(None);
    }
    let removed = sqlx::query(
        "DELETE FROM dvr_recordings WHERE rule_id = ? AND status IN ('scheduled','cancelled')",
    )
    .bind(id)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    sqlx::query("UPDATE dvr_recordings SET rule_id = NULL WHERE rule_id = ?")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM dvr_rule_history WHERE rule_id = ?")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(Some(removed))
}

// ---- the guide, as rules see it ------------------------------------------------------

/// The guide id a channel's programmes are listed under.
async fn epg_id_of(pool: &SqlitePool, stream_id: i64) -> sqlx::Result<Option<(String, String)>> {
    let sql = format!("SELECT {EFFECTIVE_EPG}, name FROM channels WHERE stream_id = ?");
    let row: Option<(Option<String>, String)> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(stream_id)
        .fetch_optional(pool)
        .await?;
    Ok(row.and_then(|(epg, name)| Some((epg?, name))))
}

/// The guide row that starts at `start_utc` on a channel, if the guide has it.
pub async fn programme_at(
    pool: &SqlitePool,
    stream_id: i64,
    start_utc: &str,
) -> sqlx::Result<Option<GuideRow>> {
    let (Some((epg, _)), Some(start)) = (epg_id_of(pool, stream_id).await?, js_date(start_utc))
    else {
        return Ok(None);
    };
    let sql =
        format!("SELECT {GUIDE_COLUMNS} FROM epg_programs WHERE channel_id = ? AND start_utc = ?");
    sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(epg)
        .bind(iso(start))
        .fetch_optional(pool)
        .await
}

/// One showing a rule could record: a guide row on a catalog channel.
#[derive(Clone, Debug)]
pub struct Candidate {
    pub row: GuideRow,
    pub ep: Episode,
    pub channel_stream_id: i64,
    pub channel_name: String,
    pub start: i64,
    pub stop: i64,
}

impl Candidate {
    fn airing(&self) -> plan::Airing {
        plan::Airing {
            channel: self.channel_stream_id,
            group: source_group(self.channel_stream_id),
            start: self.start,
            stop: self.stop,
        }
    }
}

/// Every showing still to come (or on now) that each rule matches, in time
/// order, the rule's own channel first among simultaneous ones. One pass over
/// the guide for all rules.
pub async fn candidates(
    pool: &SqlitePool,
    rules: &[&Rule],
    now: DateTime<Utc>,
) -> sqlx::Result<HashMap<String, Vec<Candidate>>> {
    let mut out: HashMap<String, Vec<Candidate>> = HashMap::new();
    if rules.is_empty() {
        return Ok(out);
    }
    let sql = format!(
        "SELECT {GUIDE_COLUMNS} FROM epg_programs
          WHERE stop_utc > ? AND title IS NOT NULL ORDER BY start_utc, channel_id"
    );
    let mut matched: Vec<(usize, GuideRow)> = Vec::new();
    {
        // Streamed: the guide is hundreds of thousands of rows, a rule's
        // share a handful.
        let mut rows = sqlx::query_as::<_, GuideRow>(sqlx::AssertSqlSafe(sql))
            .bind(iso(now))
            .fetch(pool);
        while let Some(row) = rows.next().await {
            let row = row?;
            let norm = normalize_title(row.title.as_deref().unwrap_or(""));
            for (i, rule) in rules.iter().enumerate() {
                if rule.matches(&row, &norm) {
                    matched.push((i, row.clone()));
                }
            }
        }
    }
    if matched.is_empty() {
        return Ok(out);
    }
    // The catalog channels that carry each matched guide id.
    let ids: HashSet<&str> = matched.iter().map(|(_, r)| r.channel_id.as_str()).collect();
    let sql = format!(
        "SELECT stream_id, name, {EFFECTIVE_EPG} AS epg FROM channels
          WHERE {EFFECTIVE_EPG} IN (SELECT value FROM json_each(?)) ORDER BY stream_id"
    );
    let channels: Vec<(i64, String, String)> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(serde_json::to_string(&ids).expect("ids serialize"))
        .fetch_all(pool)
        .await?;
    let mut carriers: HashMap<&str, Vec<(i64, &str)>> = HashMap::new();
    for (stream_id, name, epg) in &channels {
        carriers
            .entry(epg.as_str())
            .or_default()
            .push((*stream_id, name.as_str()));
    }
    for (i, row) in matched {
        let rule = rules[i];
        let (Some(start), Some(stop)) = (ms_i(&row.start_utc), ms_i(&row.stop_utc)) else {
            continue;
        };
        let mut on: Vec<(i64, &str)> = carriers
            .get(row.channel_id.as_str())
            .cloned()
            .unwrap_or_default();
        if rule.any_channel {
            on.sort_by_key(|(id, _)| (Some(*id) != rule.channel_stream_id, *id));
            on.truncate(MAX_CHANNELS_PER_AIRING);
        } else {
            on.retain(|(id, _)| Some(*id) == rule.channel_stream_id);
        }
        let ep = Episode::of(&row);
        for (channel_stream_id, name) in on {
            out.entry(rule.id.clone()).or_default().push(Candidate {
                row: row.clone(),
                ep: ep.clone(),
                channel_stream_id,
                channel_name: name.to_string(),
                start,
                stop,
            });
        }
    }
    Ok(out)
}

/// True when the guide lists anything on `channel_id` during the window: the
/// slot is covered, so a programme missing from it was really taken off (as
/// opposed to a guide that has rolled past it or has no data for the channel).
async fn guide_covers(
    pool: &SqlitePool,
    channel_id: &str,
    start_utc: &str,
    stop_utc: &str,
) -> sqlx::Result<bool> {
    let hit: Option<i64> = sqlx::query_scalar(
        "SELECT 1 FROM epg_programs WHERE channel_id = ? AND start_utc < ? AND stop_utc > ? LIMIT 1",
    )
    .bind(channel_id)
    .bind(stop_utc)
    .bind(start_utc)
    .fetch_optional(pool)
    .await?;
    Ok(hit.is_some())
}

/// Airings grouped into episodes, each in time order.
pub fn clusters(cands: &[Candidate]) -> Vec<Vec<Candidate>> {
    let mut out: Vec<Vec<Candidate>> = Vec::new();
    for c in cands {
        match out
            .iter_mut()
            .find(|cl| cl.iter().any(|m| m.ep.same(&c.ep)))
        {
            Some(cl) => cl.push(c.clone()),
            None => out.push(vec![c.clone()]),
        }
    }
    out
}

/// An episode somebody already has, wants or turned down.
struct Known {
    /// The recording's id; None for a history entry.
    id: Option<String>,
    ep: Episode,
    /// A recording's status, or "history".
    status: String,
    rule_id: Option<String>,
    /// Completed with (nearly) all of the programme.
    good: bool,
}

impl Known {
    fn of(r: &Recording) -> Known {
        let length = r
            .hard()
            .map_or(0.0, |(a, b)| (b - a).max(1) as f64 / 1000.0);
        Known {
            id: Some(r.id.clone()),
            ep: Episode::of_recording(r),
            status: r.status.clone(),
            rule_id: r.rule_id.clone(),
            good: !r.partial || r.gap_secs.unwrap_or(0.0) <= (1.0 - GOOD_ENOUGH) * length,
        }
    }

    /// Recorded, about to be, or cancelled by hand (a rule's cancelled
    /// recording says "not this episode").
    fn settles(&self) -> bool {
        match self.status.as_str() {
            "scheduled" | "recording" | "history" => true,
            "completed" => self.good,
            "cancelled" => self.rule_id.is_some(),
            _ => false,
        }
    }
}

async fn known(pool: &SqlitePool) -> sqlx::Result<Vec<Known>> {
    let mut out: Vec<Known> = super::list(pool).await?.iter().map(Known::of).collect();
    type Row = (
        String,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<i64>,
        Option<i64>,
        Option<String>,
        Option<String>,
    );
    let history: Vec<Row> = sqlx::query_as(
        "SELECT rule_id, series_key, title_norm, program_id, season, episode, sub_title,
                original_air_date FROM dvr_rule_history",
    )
    .fetch_all(pool)
    .await?;
    for (rule_id, series_id, title_norm, program_id, season, episode, sub_title, date) in history {
        out.push(Known {
            id: None,
            ep: Episode {
                series_id,
                title_norm: title_norm.unwrap_or_default(),
                program_id,
                season,
                episode,
                sub_title,
                original_air_date: date,
                start_utc: String::new(),
            },
            status: "history".into(),
            rule_id: Some(rule_id),
            good: true,
        });
    }
    Ok(out)
}

/// The airings of each episode a rule should record now: not settled by
/// anything known, new enough for a new-only rule (or one this rule already
/// tried and lost), and with time left. First is the one to schedule.
fn wanted(rule: &Rule, cands: &[Candidate], known: &[Known], now_ms: i64) -> Vec<Vec<Candidate>> {
    clusters(cands)
        .into_iter()
        .filter(|cl| {
            let is = |k: &Known| cl.iter().any(|c| k.ep.same(&c.ep));
            if known.iter().any(|k| k.settles() && is(k)) {
                return false;
            }
            let retry = || {
                known.iter().any(|k| {
                    matches!(k.status.as_str(), "failed" | "missed")
                        && k.rule_id.as_deref() == Some(rule.id.as_str())
                        && is(k)
                })
            };
            !rule.new_only || cl.iter().any(|c| c.row.looks_new()) || retry()
        })
        .map(|cl| {
            cl.into_iter()
                .filter(|c| c.stop > now_ms + MIN_REMAINING_MS)
                .collect::<Vec<_>>()
        })
        .filter(|cl| !cl.is_empty())
        .collect()
}

/// Whether a new-only rule wants the episode airing as `c`: some showing of
/// it in the guide looks new, or the rule already tried it and lost.
fn still_new(rule: &Rule, c: &Candidate, cands: &[Candidate], known: &[Known]) -> bool {
    cands.iter().any(|o| o.ep.same(&c.ep) && o.row.looks_new())
        || known.iter().any(|k| {
            matches!(k.status.as_str(), "failed" | "missed")
                && k.rule_id.as_deref() == Some(rule.id.as_str())
                && k.ep.same(&c.ep)
        })
}

fn new_recording(rule: &Rule, c: &Candidate) -> NewRecording {
    NewRecording {
        channel_stream_id: c.channel_stream_id as f64,
        channel_name: c.channel_name.clone(),
        title: c.row.title.clone().unwrap_or_else(|| rule.title.clone()),
        start_utc: c.row.start_utc.clone(),
        stop_utc: c.row.stop_utc.clone(),
        pad_start_secs: Some(rule.pad_start_secs),
        pad_stop_secs: Some(rule.pad_stop_secs),
        extend_secs: Some(rule.extend_for(&c.row)),
        priority: rule.priority,
        rule_id: Some(rule.id.clone()),
        programme: Some(c.row.clone()),
    }
}

// ---- the expander ----------------------------------------------------------------------

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize)]
pub struct ExpandReport {
    /// Recordings scheduled.
    pub created: usize,
    /// Recordings moved to another airing because of a conflict.
    pub moved: usize,
    /// Recordings whose times followed the guide.
    pub updated: usize,
    /// Scheduled recordings whose programme left the guide (or whose rule did).
    pub removed: usize,
    /// Old recordings deleted by keep-last-N.
    pub pruned: usize,
}

impl ExpandReport {
    pub fn changed(&self) -> bool {
        *self != ExpandReport::default()
    }
}

/// Point a pending recording at (another) airing.
async fn retime(
    pool: &SqlitePool,
    rec: &Recording,
    c: &Candidate,
    recording: bool,
    now: DateTime<Utc>,
) -> sqlx::Result<bool> {
    // In progress: only the end can still follow the guide, and not into the
    // past.
    if recording {
        if c.row.stop_utc == rec.stop_utc || c.stop <= now.timestamp_millis() {
            return Ok(false);
        }
        sqlx::query("UPDATE dvr_recordings SET stop_utc = ?, updated_at = ? WHERE id = ?")
            .bind(&c.row.stop_utc)
            .bind(iso(now))
            .bind(&rec.id)
            .execute(pool)
            .await?;
        return Ok(true);
    }
    if c.row.start_utc == rec.start_utc
        && c.row.stop_utc == rec.stop_utc
        && c.channel_stream_id == rec.channel_stream_id
    {
        return Ok(false);
    }
    sqlx::query(
        "UPDATE dvr_recordings SET channel_stream_id = ?, channel_name = ?, epg_channel_id = ?,
            start_utc = ?, stop_utc = ?, updated_at = ? WHERE id = ? AND status = 'scheduled'",
    )
    .bind(c.channel_stream_id)
    .bind(&c.channel_name)
    .bind(&c.row.channel_id)
    .bind(&c.row.start_utc)
    .bind(&c.row.stop_utc)
    .bind(iso(now))
    .bind(&rec.id)
    .execute(pool)
    .await?;
    Ok(true)
}

/// Where `rec` is in `cands`: the airing at its own start on its channel, else
/// (the programme moved) the nearest airing of the same episode on that
/// channel.
///
/// `twins` are the stream ids of the same channel on other tuner devices. A
/// recording the planner moved to another device is still the rule's
/// recording of that airing: it is found through the rule's own channel and
/// stays on the channel it was moved to (the candidate comes back rewritten
/// to it), instead of being deleted and scheduled again at every pass.
fn find(rec: &Recording, cands: &[Candidate], twins: &[i64]) -> Option<Candidate> {
    let on = |channels: &[i64]| -> Option<Candidate> {
        let mine = cands
            .iter()
            .filter(|c| channels.contains(&c.channel_stream_id));
        if let Some(c) = mine.clone().find(|c| c.row.start_utc == rec.start_utc) {
            return Some(c.clone());
        }
        let ep = Episode::of_recording(rec);
        let start = rec.hard()?.0;
        mine.filter(|c| ep.has_identity() && c.ep.has_identity() && c.ep.same(&ep))
            .filter(|c| (c.start - start).abs() <= MOVE_WINDOW_MS)
            .min_by_key(|c| (c.start - start).abs())
            .cloned()
    };
    on(&[rec.channel_stream_id]).or_else(|| {
        let mut c = on(twins)?;
        c.channel_stream_id = rec.channel_stream_id;
        c.channel_name = rec.channel_name.clone();
        Some(c)
    })
}

/// The guide now lists another episode in the recording's slot: give the
/// recording that episode's identity, so that what gets recorded is what is
/// remembered as recorded.
async fn reidentify(
    pool: &SqlitePool,
    rec: &Recording,
    c: &Candidate,
    now: DateTime<Utc>,
) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE dvr_recordings SET title = COALESCE(?, title), program_key = ?, series_key = ?,
            program_id = ?, sub_title = ?, season = ?, episode = ?, original_air_date = ?,
            is_live = ?, updated_at = ?
          WHERE id = ? AND status IN ('scheduled','recording')",
    )
    .bind(&c.row.title)
    .bind(c.ep.key())
    .bind(&c.row.series_id)
    .bind(&c.row.program_id)
    .bind(&c.row.sub_title)
    .bind(c.row.season)
    .bind(c.row.episode)
    .bind(&c.row.original_air_date)
    .bind(c.row.is_live)
    .bind(iso(now))
    .bind(&rec.id)
    .execute(pool)
    .await?;
    Ok(())
}

/// True when `c` is in the recording's own slot and says it is another
/// episode than the recording was scheduled for.
fn another_episode(rec: &Recording, c: &Candidate) -> bool {
    c.row.start_utc == rec.start_utc && Episode::of_recording(rec).compare(&c.ep) == Some(false)
}

/// One-off recordings picked from the guide follow it too: a programme whose
/// end (or, before it starts, whose slot) moved.
async fn follow_guide(
    pool: &SqlitePool,
    rec: &Recording,
    now: DateTime<Utc>,
) -> sqlx::Result<bool> {
    let (Some(channel_id), Some((start, stop))) = (&rec.epg_channel_id, rec.hard()) else {
        return Ok(false);
    };
    let sql = format!(
        "SELECT {GUIDE_COLUMNS} FROM epg_programs
          WHERE channel_id = ? AND start_utc < ? AND stop_utc > ? ORDER BY start_utc"
    );
    let rows: Vec<GuideRow> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(channel_id)
        .bind(iso(super::from_ms(stop + MOVE_WINDOW_MS)))
        .bind(iso(super::from_ms(start - MOVE_WINDOW_MS)))
        .fetch_all(pool)
        .await?;
    let cands: Vec<Candidate> = rows
        .into_iter()
        .filter_map(|row| {
            Some(Candidate {
                ep: Episode::of(&row),
                channel_stream_id: rec.channel_stream_id,
                channel_name: rec.channel_name.clone(),
                start: ms_i(&row.start_utc)?,
                stop: ms_i(&row.stop_utc)?,
                row,
            })
        })
        .filter(|c| c.ep.same_series(&Episode::of_recording(rec)))
        .collect();
    match find(rec, &cands, &[]) {
        Some(c) if another_episode(rec, &c) => {
            reidentify(pool, rec, &c, now).await?;
            retime(pool, rec, &c, rec.status == "recording", now).await?;
            Ok(true)
        }
        Some(c) => retime(pool, rec, &c, rec.status == "recording", now).await,
        None => Ok(false),
    }
}

async fn remember(pool: &SqlitePool, rec: &Recording, now: DateTime<Utc>) -> sqlx::Result<()> {
    let (Some(rule_id), ep) = (&rec.rule_id, Episode::of_recording(rec)) else {
        return Ok(());
    };
    sqlx::query(
        "INSERT OR IGNORE INTO dvr_rule_history (rule_id, program_key, series_key, title_norm,
            program_id, sub_title, season, episode, original_air_date, recorded_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(rule_id)
    .bind(rec.program_key.clone().unwrap_or_else(|| ep.key()))
    .bind(&ep.series_id)
    .bind(&ep.title_norm)
    .bind(&ep.program_id)
    .bind(&ep.sub_title)
    .bind(ep.season)
    .bind(ep.episode)
    .bind(&ep.original_air_date)
    .bind(iso(now))
    .execute(pool)
    .await?;
    Ok(())
}

static EXPANDING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Bring the schedule in line with the rules and the guide as they are now.
/// See the module doc. Cheap when there are no rules and nothing follows the
/// guide.
pub async fn expand<R: Recorder>(
    pool: &SqlitePool,
    recorder: &R,
    now: DateTime<Utc>,
) -> sqlx::Result<ExpandReport> {
    // One pass at a time. It runs from the scheduler and from every request
    // that changes the schedule; two passes at once would both find the same
    // episode unscheduled and schedule it twice.
    let _one_at_a_time = EXPANDING.lock().await;
    let mut report = ExpandReport::default();
    recorder.refresh().await;
    let rules = list_rules(pool).await?;
    let linked: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM dvr_recordings WHERE rule_id IS NOT NULL
            OR (epg_channel_id IS NOT NULL AND status IN ('scheduled','recording'))",
    )
    .fetch_one(pool)
    .await?;
    if rules.is_empty() && linked == 0 {
        return Ok(report);
    }
    let now_ms = now.timestamp_millis();
    let enabled: Vec<&Rule> = rules.iter().filter(|r| r.enabled).collect();
    let cands = candidates(pool, &enabled, now).await?;
    let none: Vec<Candidate> = Vec::new();
    let of = |rule_id: &str| cands.get(rule_id).unwrap_or(&none);

    // 1. What is already scheduled follows the guide.
    let tried = known(pool).await?;
    for rec in super::pending(pool).await? {
        let recording = rec.status == "recording";
        let Some(rule_id) = &rec.rule_id else {
            report.updated += usize::from(follow_guide(pool, &rec, now).await?);
            continue;
        };
        if !enabled.iter().any(|r| &r.id == rule_id) {
            // The rule is gone or off: what has not started goes with it.
            if !recording {
                sqlx::query("DELETE FROM dvr_recordings WHERE id = ? AND status = 'scheduled'")
                    .bind(&rec.id)
                    .execute(pool)
                    .await?;
                report.removed += 1;
            }
            continue;
        }
        let twins: Vec<i64> = recorder
            .elsewhere(rec.channel_stream_id)
            .await
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        let found = find(&rec, of(rule_id), &twins);
        match found.as_ref() {
            // The slot now holds another episode. One that is already
            // recorded or scheduled elsewhere is not recorded again; any
            // other becomes what this recording is of.
            Some(c) if another_episode(&rec, c) => {
                let settled = tried.iter().any(|k| {
                    k.id.as_deref() != Some(rec.id.as_str()) && k.settles() && k.ep.same(&c.ep)
                });
                let stale = enabled.iter().any(|r| {
                    &r.id == rule_id && r.new_only && !still_new(r, c, of(rule_id), &tried)
                });
                if (settled || stale) && !recording {
                    sqlx::query("DELETE FROM dvr_recordings WHERE id = ? AND status = 'scheduled'")
                        .bind(&rec.id)
                        .execute(pool)
                        .await?;
                    report.removed += 1;
                } else {
                    reidentify(pool, &rec, c, now).await?;
                    retime(pool, &rec, c, recording, now).await?;
                    report.updated += 1;
                }
            }
            // A rule that now records new episodes only lets go of the
            // repeats it had scheduled (it was changed from "all"), except a
            // repeat that is its second chance at an episode it lost.
            Some(c)
                if !recording
                    && enabled.iter().any(|r| {
                        &r.id == rule_id && r.new_only && !still_new(r, c, of(rule_id), &tried)
                    }) =>
            {
                sqlx::query("DELETE FROM dvr_recordings WHERE id = ? AND status = 'scheduled'")
                    .bind(&rec.id)
                    .execute(pool)
                    .await?;
                report.removed += 1;
            }
            Some(c) => report.updated += usize::from(retime(pool, &rec, c, recording, now).await?),
            None => {
                let covered = match &rec.epg_channel_id {
                    Some(id) => guide_covers(pool, id, &rec.start_utc, &rec.stop_utc).await?,
                    None => false,
                };
                if covered && !recording {
                    sqlx::query("DELETE FROM dvr_recordings WHERE id = ? AND status = 'scheduled'")
                        .bind(&rec.id)
                        .execute(pool)
                        .await?;
                    report.removed += 1;
                }
            }
        }
    }

    // 2. Episodes nobody has yet.
    let mut have = known(pool).await?;
    for rule in &enabled {
        for cl in wanted(rule, of(&rule.id), &have, now_ms) {
            let rec = super::schedule(pool, &new_recording(rule, &cl[0]), now).await?;
            have.push(Known::of(&rec));
            report.created += 1;
        }
    }

    // 3. Conflicts: a rule's recording that lost its slot takes a repeat.
    let rows = super::pending(pool).await?;
    let taken: HashSet<(i64, &str)> = rows
        .iter()
        .map(|r| (r.channel_stream_id, r.start_utc.as_str()))
        .collect();
    let mut repeats: HashMap<String, Vec<Candidate>> = HashMap::new();
    for rec in rows.iter().filter(|r| r.status == "scheduled") {
        let Some(rule_id) = &rec.rule_id else {
            continue;
        };
        let ep = Episode::of_recording(rec);
        let others: Vec<Candidate> = of(rule_id)
            .iter()
            .filter(|c| c.ep.same(&ep) || c.ep.key() == ep.key())
            .filter(|c| c.stop > now_ms + MIN_REMAINING_MS)
            .filter(|c| !taken.contains(&(c.channel_stream_id, c.row.start_utc.as_str())))
            // The same showing on another channel of the same tuners frees
            // nothing: not an alternative.
            .filter(|c| {
                c.row.start_utc != rec.start_utc
                    || source_group(c.channel_stream_id) != source_group(rec.channel_stream_id)
            })
            .cloned()
            .collect();
        if !others.is_empty() {
            repeats.insert(rec.id.clone(), others);
        }
    }
    // The same channel on another tuner device comes first among the
    // alternatives: same showing, other tuners.
    let other = super::elsewhere(recorder, &rows).await;
    let mut alternates: HashMap<String, Vec<plan::Airing>> = HashMap::new();
    for rec in &rows {
        let mut list: Vec<plan::Airing> = other
            .get(&rec.id)
            .into_iter()
            .flatten()
            .map(|(a, _, _)| a.clone())
            .collect();
        list.extend(
            repeats
                .get(&rec.id)
                .into_iter()
                .flatten()
                .map(Candidate::airing),
        );
        if !list.is_empty() {
            alternates.insert(rec.id.clone(), list);
        }
    }
    let decided = plan::assign(&plan_items(&rows, &alternates), &|g: &str| {
        recorder.capacity(g)
    });
    for rec in &rows {
        let Some(Outcome::Record(p)) = decided.get(&rec.id) else {
            continue;
        };
        if p.airing == 0 {
            continue;
        }
        let devices = other.get(&rec.id).map_or(&[][..], |v| v);
        if let Some((_, id, name)) = devices.get(p.airing - 1) {
            super::rechannel(pool, &mut rec.clone(), *id, name, now).await?;
            report.moved += 1;
        } else if let Some(c) = repeats
            .get(&rec.id)
            .and_then(|cs| cs.get(p.airing - 1 - devices.len()))
            && retime(pool, rec, c, false, now).await?
        {
            report.moved += 1;
        }
    }

    // 4. History, then keep-last-N. Only finished, unprotected recordings are
    // ever deleted.
    let done: Vec<Recording> = sqlx::query_as(super::select(
        "WHERE rule_id IS NOT NULL AND status = 'completed' ORDER BY start_utc DESC, id DESC",
    ))
    .fetch_all(pool)
    .await?;
    // Only a recording with (nearly) all of its programme counts as the
    // episode recorded. A fragment is not remembered, so the repeat is taken.
    for rec in done.iter().filter(|r| Known::of(r).good) {
        remember(pool, rec, now).await?;
    }
    for rule in &rules {
        let Some(keep) = rule.keep_last.filter(|k| *k > 0) else {
            continue;
        };
        // "Keep the last N" counts good recordings. A fragment neither takes
        // a place among the N nor pushes a good episode out; it goes once N
        // good ones newer than it exist.
        let mut good = 0i64;
        let mut old: Vec<&Recording> = Vec::new();
        for r in done
            .iter()
            .filter(|r| r.rule_id.as_deref() == Some(rule.id.as_str()) && !r.protected)
        {
            if Known::of(r).good {
                good += 1;
                if good > keep {
                    old.push(r);
                }
            } else if good >= keep {
                old.push(r);
            }
        }
        for rec in old {
            let gone = sqlx::query(
                "DELETE FROM dvr_recordings WHERE id = ? AND status = 'completed' AND protected = 0",
            )
            .bind(&rec.id)
            .execute(pool)
            .await?
            .rows_affected();
            if gone > 0 {
                if let Some(dir) = recorder.dvr_dir() {
                    remove_files(&dir, rec).await;
                }
                report.pruned += 1;
            }
        }
    }
    if report.changed() {
        tracing::info!(?report, "dvr rules expanded");
    }
    Ok(report)
}

/// What a rule would record from the guide as it is now, without saving
/// anything: one entry per episode with the airing it would take.
pub async fn preview<R: Recorder>(
    pool: &SqlitePool,
    recorder: &R,
    rule: &Rule,
    now: DateTime<Utc>,
) -> sqlx::Result<Vec<Value>> {
    let rule = Rule {
        id: if rule.id.is_empty() {
            "preview".into()
        } else {
            rule.id.clone()
        },
        ..rule.clone()
    };
    let cands = candidates(pool, &[&rule], now).await?;
    let have = known(pool).await?;
    let none = Vec::new();
    let episodes = wanted(
        &rule,
        cands.get(&rule.id).unwrap_or(&none),
        &have,
        now.timestamp_millis(),
    );
    // Planned beside everything already pending, as the expander would.
    let rows = super::pending(pool).await?;
    let mut items = plan_items(&rows, &HashMap::new());
    for (n, cl) in episodes.iter().enumerate() {
        items.push(plan::Item {
            id: format!("preview:{n:04}"),
            priority: rule.priority,
            active: false,
            pad_start: rule.pad_start_secs * 1000,
            pad_stop: (rule.pad_stop_secs + rule.extend_for(&cl[0].row)) * 1000,
            airings: cl.iter().map(Candidate::airing).collect(),
        });
    }
    let decided = plan::assign(&items, &|g: &str| recorder.capacity(g));
    let titles: HashMap<&str, &str> = rows
        .iter()
        .map(|r| (r.id.as_str(), r.title.as_str()))
        .collect();
    Ok(episodes
        .iter()
        .enumerate()
        .map(|(n, cl)| {
            let outcome = &decided[&format!("preview:{n:04}")];
            let c = &cl[outcome.placed().map_or(0, |p| p.airing)];
            let conflict = match outcome {
                Outcome::Lose { lost_to, reason } => json!({
                    "lost_to": lost_to,
                    "lost_to_title": lost_to.as_deref().and_then(|i| titles.get(i)),
                    "reason": reason,
                }),
                Outcome::Record(_) => Value::Null,
            };
            json!({
                "channel_stream_id": c.channel_stream_id,
                "channel_name": c.channel_name,
                "title": c.row.title,
                "sub_title": c.row.sub_title,
                "season": c.row.season,
                "episode": c.row.episode,
                "start_utc": c.row.start_utc,
                "stop_utc": c.row.stop_utc,
                "is_new": c.row.is_new,
                "is_repeat": c.row.is_repeat,
                "is_live": c.row.is_live,
                "program_key": c.ep.key(),
                "extend_secs": rule.extend_for(&c.row),
                "airings": cl.len(),
                "would_record": outcome.placed().is_some(),
                "moved_to_repeat": outcome.placed().is_some_and(|p| p.airing > 0),
                "conflict": conflict,
            })
        })
        .collect())
}

// ---- routes ----------------------------------------------------------------------------

fn not_found() -> crate::api::ApiError {
    error(StatusCode::NOT_FOUND, "not_found")
}

/// The refusal for a caller who may not change the schedule: not an admin,
/// or past the mutate bucket the recording routes share.
fn denied(s: &AppState, claims: &Claims) -> Option<axum::response::Response> {
    if let Err(e) = require_admin(s, claims) {
        return Some(e.into_response());
    }
    s.dvr_limit.check(&crate::api::limit_key(claims)).err()
}

fn json_body(body: &Bytes) -> Result<Value, crate::api::ApiError> {
    serde_json::from_slice(body).map_err(|_| bad("invalid_json"))
}

/// A rule with how much it has scheduled and recorded.
async fn rule_dto(pool: &SqlitePool, rule: &Rule) -> sqlx::Result<Value> {
    let (scheduled, recorded): (i64, i64) = sqlx::query_as(
        "SELECT COALESCE(SUM(status IN ('scheduled','recording')), 0),
                COALESCE(SUM(status = 'completed'), 0)
           FROM dvr_recordings WHERE rule_id = ?",
    )
    .bind(&rule.id)
    .fetch_one(pool)
    .await?;
    let mut v = serde_json::to_value(rule).expect("rule serializes");
    v["scheduled"] = scheduled.into();
    v["recorded"] = recorded.into();
    Ok(v)
}

/// The rule's channel must exist; its name is filled in when not given.
async fn with_channel(pool: &SqlitePool, mut rule: Rule) -> Result<Rule, crate::api::ApiError> {
    if let Some(id) = rule.channel_stream_id {
        let name: Option<String> =
            sqlx::query_scalar("SELECT name FROM channels WHERE stream_id = ?")
                .bind(id)
                .fetch_optional(pool)
                .await
                .map_err(db)?;
        match (name, &rule.channel_name) {
            (Some(n), None) => rule.channel_name = Some(n),
            (None, None) => return Err(bad("unknown_channel")),
            _ => {}
        }
    }
    Ok(rule)
}

/// An enabled rule for the same series on the same channel scope.
async fn duplicate_of(pool: &SqlitePool, rule: &Rule) -> sqlx::Result<Option<String>> {
    Ok(list_rules(pool)
        .await?
        .into_iter()
        .find(|r| {
            r.id != rule.id
                && r.any_channel == rule.any_channel
                && (rule.any_channel || r.channel_stream_id == rule.channel_stream_id)
                && match (&r.series_id, &rule.series_id) {
                    (Some(a), Some(b)) => a == b,
                    _ => r.title_norm == rule.title_norm,
                }
        })
        .map(|r| r.id))
}

async fn create(s: &AppState, rule: Rule) -> ApiResult {
    let rule = with_channel(&s.pool, rule).await?;
    if let Some(existing) = duplicate_of(&s.pool, &rule).await.map_err(db)? {
        return Ok((
            StatusCode::CONFLICT,
            axum::Json(json!({ "error": "rule_exists", "rule_id": existing })),
        )
            .into_response());
    }
    let rule = save_rule(&s.pool, &rule, Utc::now()).await.map_err(db)?;
    reschedule(s).await;
    let recordings = upcoming(s, &rule.id).await.map_err(db)?;
    let rule = rule_dto(&s.pool, &rule).await.map_err(db)?;
    Ok((
        StatusCode::CREATED,
        axum::Json(json!({ "rule": rule, "recordings": recordings })),
    )
        .into_response())
}

async fn upcoming(s: &AppState, rule_id: &str) -> sqlx::Result<Vec<Value>> {
    let rows: Vec<Recording> = sqlx::query_as(super::select(
        "WHERE rule_id = ? AND status IN ('scheduled','recording') ORDER BY start_utc, id",
    ))
    .bind(rule_id)
    .fetch_all(&s.pool)
    .await?;
    let (decided, titles) = super::decisions(s).await?;
    Ok(rows
        .iter()
        .map(|r| dto(r, decided.get(&r.id), &titles))
        .collect())
}

pub(crate) async fn list_route(State(s): State<AppState>) -> ApiResult {
    let mut rules = Vec::new();
    for r in list_rules(&s.pool).await.map_err(db)? {
        rules.push(rule_dto(&s.pool, &r).await.map_err(db)?);
    }
    Ok(json_ok(&json!({ "rules": rules })))
}

pub(crate) async fn get_route(State(s): State<AppState>, Path(id): Path<String>) -> ApiResult {
    let rule = get_rule(&s.pool, &id)
        .await
        .map_err(db)?
        .ok_or_else(not_found)?;
    let rule = rule_dto(&s.pool, &rule).await.map_err(db)?;
    Ok(json_ok(&json!({ "rule": rule })))
}

/// Create a series rule (admin) and schedule what the guide shows of it.
pub(crate) async fn create_route(
    State(s): State<AppState>,
    claims: Claims,
    body: Bytes,
) -> ApiResult {
    if let Some(r) = denied(&s, &claims) {
        return Ok(r);
    }
    let rule = parse_rule(&json_body(&body)?, None).map_err(bad)?;
    create(&s, rule).await
}

/// "Record series" from a guide entry: the programme that starts at
/// `start_utc` on `channel_stream_id` names the series (its feed series id
/// when it has one) and the rule's channel. Other fields as in a rule.
pub(crate) async fn from_programme_route(
    State(s): State<AppState>,
    claims: Claims,
    body: Bytes,
) -> ApiResult {
    if let Some(r) = denied(&s, &claims) {
        return Ok(r);
    }
    let body = json_body(&body)?;
    let channel = opt_int(&body, "channel_stream_id")
        .ok()
        .flatten()
        .filter(|c| *c > 0)
        .ok_or_else(|| bad("invalid_channel"))?;
    let start = js_string(body.get("start_utc"));
    if js_date(&start).is_none() {
        return Err(bad("invalid_time"));
    }
    let row = programme_at(&s.pool, channel, &start)
        .await
        .map_err(db)?
        .ok_or_else(|| error(StatusCode::NOT_FOUND, "programme_not_found"))?;
    let mut seed = body.clone();
    seed["title"] = json!(row.title);
    seed["series_id"] = json!(row.series_id);
    create(&s, parse_rule(&seed, None).map_err(bad)?).await
}

/// Which airings a rule would record, without saving anything.
///
/// The body is a rule as in create. With `start_utc` (and
/// `channel_stream_id`) it is seeded from that guide entry exactly as
/// "record series" would be (its title and its feed series id), so the
/// preview matches what the saved rule will. With `id` it is that saved rule
/// with the body's changes on top, and the answer also lists what the rule
/// already has scheduled (`scheduled: true`, with the recording's id).
/// Admin; rate limited on its own, apart from changes.
pub(crate) async fn preview_route(
    State(s): State<AppState>,
    claims: Claims,
    body: Bytes,
) -> ApiResult {
    require_admin(&s, &claims)?;
    let dvr = recorder(&s)?;
    if let Err(r) = dvr.preview_limit().check(&crate::api::limit_key(&claims)) {
        return Ok(r);
    }
    let mut body = json_body(&body)?;
    let base = match body.get("id").and_then(Value::as_str) {
        Some(id) => Some(
            get_rule(&s.pool, id)
                .await
                .map_err(db)?
                .ok_or_else(not_found)?,
        ),
        None => None,
    };
    if body.get("start_utc").is_some_and(|v| !v.is_null()) {
        let channel = opt_int(&body, "channel_stream_id")
            .ok()
            .flatten()
            .filter(|c| *c > 0)
            .ok_or_else(|| bad("invalid_channel"))?;
        let start = js_string(body.get("start_utc"));
        if js_date(&start).is_none() {
            return Err(bad("invalid_time"));
        }
        let row = programme_at(&s.pool, channel, &start)
            .await
            .map_err(db)?
            .ok_or_else(|| error(StatusCode::NOT_FOUND, "programme_not_found"))?;
        body["title"] = json!(row.title);
        body["series_id"] = json!(row.series_id);
    }
    let rule = parse_rule(&body, base.as_ref()).map_err(bad)?;
    let rule = with_channel(&s.pool, rule).await?;
    let mut airings = preview(&s.pool, dvr, &rule, Utc::now()).await.map_err(db)?;
    for a in &mut airings {
        a["scheduled"] = json!(false);
    }
    if let Some(base) = &base {
        for r in upcoming(&s, &base.id).await.map_err(db)? {
            airings.push(json!({
                "scheduled": true,
                "recording_id": r["id"],
                "status": r["status"],
                "channel_stream_id": r["channel_stream_id"],
                "channel_name": r["channel_name"],
                "title": r["title"],
                "sub_title": r["sub_title"],
                "season": r["season"],
                "episode": r["episode"],
                "start_utc": r["start_utc"],
                "stop_utc": r["stop_utc"],
                "is_live": r["is_live"],
                "program_key": r["program_key"],
                "extend_secs": r["extend_secs"],
                "would_record": r["conflict"].is_null(),
                "conflict": r["conflict"],
            }));
        }
        airings.sort_by(|a, b| {
            a["start_utc"]
                .as_str()
                .unwrap_or("")
                .cmp(b["start_utc"].as_str().unwrap_or(""))
        });
    }
    Ok(json_ok(&json!({ "airings": airings })))
}

/// For each recording, the other showings of its episode in the guide now,
/// matched the way rules dedupe (`Episode::same`), soonest first: where a
/// conflicted recording could be made instead. Its own showing is left out.
/// One pass over the guide for all of them.
pub(crate) async fn other_airings(
    pool: &SqlitePool,
    recs: &[&Recording],
    now: DateTime<Utc>,
) -> sqlx::Result<HashMap<String, Vec<Value>>> {
    // Each recording, seen as a rule for its own series on any channel.
    let probes: Vec<Rule> = recs
        .iter()
        .map(|rec| Rule {
            id: rec.id.clone(),
            title: rec.title.clone(),
            title_norm: normalize_title(&rec.title),
            series_id: rec.series_key.clone(),
            channel_stream_id: Some(rec.channel_stream_id),
            any_channel: true,
            ..Rule::default()
        })
        .collect();
    let cands = candidates(pool, &probes.iter().collect::<Vec<_>>(), now).await?;
    let mut out = HashMap::new();
    for rec in recs {
        let ep = Episode::of_recording(rec);
        let airings: Vec<Value> = cands
            .get(&rec.id)
            .into_iter()
            .flatten()
            .filter(|c| c.ep.same(&ep))
            .filter(|c| {
                !(c.channel_stream_id == rec.channel_stream_id && c.row.start_utc == rec.start_utc)
            })
            .filter(|c| c.stop > now.timestamp_millis() + MIN_REMAINING_MS)
            .take(MAX_OTHER_AIRINGS)
            .map(|c| {
                json!({
                    "channel_stream_id": c.channel_stream_id,
                    "channel_name": c.channel_name,
                    "start_utc": c.row.start_utc,
                    "stop_utc": c.row.stop_utc,
                    "title": c.row.title,
                    "sub_title": c.row.sub_title,
                    "season": c.row.season,
                    "episode": c.row.episode,
                    "is_new": c.row.is_new,
                    "is_repeat": c.row.is_repeat,
                })
            })
            .collect();
        out.insert(rec.id.clone(), airings);
    }
    Ok(out)
}

pub(crate) async fn patch_route(
    State(s): State<AppState>,
    claims: Claims,
    Path(id): Path<String>,
    body: Bytes,
) -> ApiResult {
    if let Some(r) = denied(&s, &claims) {
        return Ok(r);
    }
    let old = get_rule(&s.pool, &id)
        .await
        .map_err(db)?
        .ok_or_else(not_found)?;
    let rule = parse_rule(&json_body(&body)?, Some(&old)).map_err(bad)?;
    let rule = with_channel(&s.pool, rule).await?;
    let rule = save_rule(&s.pool, &rule, Utc::now()).await.map_err(db)?;
    // What it has scheduled and not started takes the new padding and priority.
    sqlx::query(
        "UPDATE dvr_recordings SET pad_start_secs = ?, pad_stop_secs = ?, priority = ?
          WHERE rule_id = ? AND status = 'scheduled'",
    )
    .bind(rule.pad_start_secs)
    .bind(rule.pad_stop_secs)
    .bind(rule.priority)
    .bind(&rule.id)
    .execute(&s.pool)
    .await
    .map_err(db)?;
    reschedule(&s).await;
    let rule = rule_dto(&s.pool, &rule).await.map_err(db)?;
    Ok(json_ok(&json!({ "rule": rule })))
}

pub(crate) async fn delete_route(
    State(s): State<AppState>,
    claims: Claims,
    Path(id): Path<String>,
) -> ApiResult {
    if let Some(r) = denied(&s, &claims) {
        return Ok(r);
    }
    let removed = delete_rule(&s.pool, &id)
        .await
        .map_err(db)?
        .ok_or_else(not_found)?;
    reschedule(&s).await;
    Ok(json_ok(&json!({ "status": "deleted", "removed": removed })))
}

/// What the rule has scheduled (and is recording), soonest first.
pub(crate) async fn upcoming_route(State(s): State<AppState>, Path(id): Path<String>) -> ApiResult {
    get_rule(&s.pool, &id)
        .await
        .map_err(db)?
        .ok_or_else(not_found)?;
    let recordings = upcoming(&s, &id).await.map_err(db)?;
    Ok(json_ok(&json!({ "recordings": recordings })))
}
