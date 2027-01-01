//! Import a household's own Plex watch state and collections into media.db.
//!
//! [`source`] reads a copy of Plex's database, [`matching`] decides which
//! Emerald title each Plex title is, and this module works out and writes the
//! changes. The command lines (`emerald --import-plex`, `eex-gateway
//! import-plex`) live in the gateway crate, which also knows the members.
//!
//! The rules:
//!   - The later play wins. A row here that is as new as Plex's, or newer,
//!     stays, and a watched title never turns back into a half-played one.
//!   - What was carried over once is remembered (`plex_import_seen`), so a
//!     second run changes nothing, and does not bring back what a member has
//!     marked unwatched, or taken out of a collection, since.
//!   - A section (one member's history; the collections) is one transaction.
//!
//! The server may be running: media.db is in WAL mode and each write waits its
//! turn.

pub mod jellyfin;
pub mod matching;
pub mod source;
#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use chrono::{DateTime, SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use sqlx::{Connection, SqliteConnection};

use matching::{Evidence, Kind, Label, Matcher, Miss};
use source::{EPISODE, MOVIE, PlexLibrary, SHOW};

/// How far back Plex's own Continue Watching looks, and `GET /watch/next-up`
/// here. A title left half-played before that would hide its show from Up Next.
pub const RESUME_DAYS: i64 = 112;

/// Not matched, by reason.
pub type Misses = BTreeMap<Miss, BTreeSet<Label>>;

/// One Emerald title's state according to Plex.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Play {
    /// Last viewed; None when Plex kept no date.
    at: Option<i64>,
    /// When Plex added the title: the date an undated play gets.
    added: Option<i64>,
    done: bool,
    position_secs: i64,
}

/// One Plex account's history, matched.
#[derive(Debug, Default)]
pub struct History {
    /// Movies and episodes watched or started in Plex.
    pub titles: usize,
    pub by_id: usize,
    pub by_file: usize,
    pub by_number: usize,
    pub by_title: usize,
    /// Finished before and part-way through again: arrive as watched.
    pub rewatching: usize,
    /// Played more than once: the count has no place in Emerald.
    pub repeated: usize,
    pub undated: usize,
    pub misses: Misses,
    plays: HashMap<(Kind, i64), Play>,
}

impl History {
    pub fn found(&self) -> usize {
        self.by_id + self.by_file + self.by_number + self.by_title
    }
}

/// Plex accounts with any history: (id, name, movies and episodes).
pub fn accounts(plex: &PlexLibrary) -> Vec<(i64, String, usize)> {
    let mut kinds: HashMap<&str, bool> = HashMap::new();
    for item in plex.items.values() {
        *kinds.entry(&item.guid).or_default() |= item.kind == MOVIE || item.kind == EPISODE;
    }
    let mut titles: BTreeMap<i64, HashSet<&str>> = BTreeMap::new();
    for s in &plex.settings {
        if kinds.get(s.guid.as_str()).copied().unwrap_or(true) {
            titles.entry(s.account).or_default().insert(&s.guid);
        }
    }
    titles
        .into_iter()
        .map(|(id, t)| {
            let name = plex.accounts.get(&id).cloned().unwrap_or_default();
            (id, name, t.len())
        })
        .collect()
}

/// Match everything `account` has watched or started.
pub fn history(plex: &PlexLibrary, matcher: &Matcher, account: i64) -> History {
    let mut by_guid: HashMap<&str, Vec<&source::Item>> = HashMap::new();
    for item in plex.items.values() {
        by_guid.entry(&item.guid).or_default().push(item);
    }
    // One title can have several rows; together they are one state.
    let mut states: BTreeMap<&str, (i64, i64, Option<i64>)> = BTreeMap::new();
    for s in plex.settings.iter().filter(|s| s.account == account) {
        let state = states.entry(&s.guid).or_default();
        if s.at >= state.2 {
            state.1 = s.offset_ms;
        }
        state.0 = state.0.max(s.views);
        state.2 = state.2.max(s.at);
    }

    let mut h = History::default();
    for (guid, (views, offset_ms, at)) in states {
        let mut targets: Vec<(Kind, Vec<i64>, Evidence)> = Vec::new();
        let mut miss: Option<(Miss, Label)> = None;
        let mut added = None;
        if let Some(items) = by_guid.get(guid) {
            let playable: Vec<_> = items
                .iter()
                .filter(|i| i.kind == MOVIE || i.kind == EPISODE)
                .collect();
            if playable.is_empty() {
                continue;
            }
            // The same title in two Plex libraries shares one state.
            for item in playable {
                added = added.or(item.added);
                let found = if item.kind == MOVIE {
                    matcher
                        .movie(item)
                        .map(|(id, e)| (Kind::Movie, vec![id], e))
                } else {
                    matcher
                        .episode(item)
                        .map(|(ids, e)| (Kind::Episode, ids, e))
                };
                match found {
                    Ok(t) => targets.push(t),
                    Err(m) => miss = miss.or_else(|| Some((m, matcher.describe(item)))),
                }
            }
        } else {
            let view = plex.views.get(&(account, guid.to_string()));
            match matcher.gone(guid, view) {
                Some((_, Ok(t))) => targets.push(t),
                Some((label, Err(m))) => miss = Some((m, label)),
                None => continue,
            }
        }
        h.titles += 1;
        let Some((_, _, evidence)) = targets.first() else {
            if let Some((m, label)) = miss {
                h.misses.entry(m).or_default().insert(label);
            }
            continue;
        };
        match evidence {
            Evidence::Id => h.by_id += 1,
            Evidence::File => h.by_file += 1,
            Evidence::Number => h.by_number += 1,
            Evidence::Title => h.by_title += 1,
        }
        let done = views > 0;
        h.rewatching += usize::from(done && offset_ms > 0);
        h.repeated += usize::from(views > 1);
        h.undated += usize::from(at.is_none());
        for (kind, mut ids, _) in targets {
            // A double episode is resumed at its first half's entry.
            if !done {
                ids.truncate(1);
            }
            for id in ids {
                let play = Play {
                    at,
                    added,
                    done,
                    position_secs: if done { 0 } else { offset_ms / 1000 },
                };
                h.plays
                    .entry((kind, id))
                    .and_modify(|have| merge(have, &play))
                    .or_insert(play);
            }
        }
    }
    h
}

/// Two Plex titles that are one here: watched if either was, the later date.
fn merge(have: &mut Play, new: &Play) {
    if new.at > have.at && !new.done {
        have.position_secs = new.position_secs;
    }
    have.at = have.at.max(new.at);
    have.done |= new.done;
    if have.done {
        have.position_secs = 0;
    }
}

/// One member's matched history on its way to media-core, for a process that
/// may read media.db and not write it. The ids are media.db's own.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Handover {
    pub sub: String,
    pub old_positions: bool,
    plays: Vec<(Kind, i64, Play)>,
}

impl Handover {
    pub fn new(sub: &str, history: &History, old_positions: bool) -> Handover {
        let plays = history.plays.iter();
        Handover {
            sub: sub.to_string(),
            old_positions,
            plays: plays.map(|((k, id), p)| (*k, *id, p.clone())).collect(),
        }
    }

    /// [`apply_watch`] on this side: the same rules, in one transaction.
    pub async fn apply(self, conn: &mut SqliteConnection) -> Result<WatchChanges, sqlx::Error> {
        let plays = self.plays.into_iter();
        let history = History {
            plays: plays.map(|(k, id, p)| ((k, id), p)).collect(),
            ..History::default()
        };
        let durations = matching::Library::load(conn).await?.durations;
        let opts = Options {
            now: Utc::now(),
            old_positions: self.old_positions,
        };
        apply_watch(conn, &self.sub, &history, &durations, &opts).await
    }
}

/// What one member's import changes.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WatchChanges {
    pub watched: usize,
    pub resume: usize,
    /// The same or something newer is already here.
    pub kept: usize,
    /// Carried over by an earlier run.
    pub already: usize,
    /// Half-played longer ago than [`RESUME_DAYS`].
    pub old_positions: usize,
}

impl WatchChanges {
    pub fn writes(&self) -> usize {
        self.watched + self.resume
    }
}

struct WatchRow {
    kind: Kind,
    id: i64,
    position_secs: i64,
    completed: bool,
    watched_at: String,
}

/// The work of one section, ready to write.
struct WatchPlan {
    rows: Vec<WatchRow>,
    seen: Vec<(Kind, i64, i64)>,
    sum: WatchChanges,
}

pub struct Options {
    pub now: DateTime<Utc>,
    /// Carry positions of any age.
    pub old_positions: bool,
}

fn iso(at: DateTime<Utc>) -> String {
    at.format("%Y-%m-%dT%H:%M:%S+00:00").to_string()
}

async fn seen(
    conn: &mut SqliteConnection,
    scope: &str,
) -> Result<HashMap<(String, i64), i64>, sqlx::Error> {
    let rows: Vec<(String, i64, i64)> = sqlx::query_as(
        "SELECT media_kind, media_id, seen_at FROM plex_import_seen WHERE scope = ?",
    )
    .bind(scope)
    .fetch_all(conn)
    .await?;
    Ok(rows.into_iter().map(|(k, id, at)| ((k, id), at)).collect())
}

/// Ids that exist now; the scanner may have dropped one since the matching.
async fn ids(conn: &mut SqliteConnection, table: &str) -> Result<HashSet<i64>, sqlx::Error> {
    // `table` is one of three literals below, never input.
    let ids: Vec<i64> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT id FROM {table}")))
        .fetch_all(conn)
        .await?;
    Ok(ids.into_iter().collect())
}

async fn plan_watch(
    conn: &mut SqliteConnection,
    sub: &str,
    history: &History,
    opts: &Options,
) -> Result<WatchPlan, sqlx::Error> {
    let seen = seen(conn, &format!("watch:{sub}")).await?;
    let movies = ids(conn, "movies").await?;
    let episodes = ids(conn, "episodes").await?;
    let rows: Vec<(String, i64, String, i64)> = sqlx::query_as(
        "SELECT media_kind, media_id, watched_at, completed FROM media_watch_state WHERE sub = ?",
    )
    .bind(sub)
    .fetch_all(conn)
    .await?;
    let here: HashMap<(String, i64), (Option<i64>, bool)> = rows
        .into_iter()
        .map(|(kind, id, at, done)| {
            let at = DateTime::parse_from_rfc3339(&at)
                .ok()
                .map(|t| t.timestamp());
            ((kind, id), (at, done != 0))
        })
        .collect();

    let mut plan = WatchPlan {
        rows: Vec::new(),
        seen: Vec::new(),
        sum: WatchChanges::default(),
    };
    let now = opts.now.timestamp();
    let mut plays: Vec<(&(Kind, i64), &Play)> = history.plays.iter().collect();
    plays.sort_by_key(|(key, _)| **key);
    for (&(kind, id), play) in plays {
        let exists = if kind == Kind::Movie {
            &movies
        } else {
            &episodes
        };
        if !exists.contains(&id) {
            continue;
        }
        let key = (kind.as_str().to_string(), id);
        let at = play.at.unwrap_or(0);
        if seen.get(&key).is_some_and(|s| *s >= at) {
            plan.sum.already += 1;
            continue;
        }
        if !play.done && !opts.old_positions && at < now - RESUME_DAYS * 86_400 {
            plan.sum.old_positions += 1;
            continue;
        }
        plan.seen.push((kind, id, at));
        if let Some((have_at, have_done)) = here.get(&key) {
            // An unreadable date here counts as newer.
            let newer = play.at.is_some() && have_at.is_some_and(|h| at > h);
            if !newer || (*have_done && !play.done) {
                plan.sum.kept += 1;
                continue;
            }
        }
        if play.done {
            plan.sum.watched += 1;
        } else {
            plan.sum.resume += 1;
        }
        // A clock that ran ahead must not outrank every later play here.
        let stamp = play.at.or(play.added).unwrap_or(0).min(now);
        plan.rows.push(WatchRow {
            kind,
            id,
            position_secs: play.position_secs,
            completed: play.done,
            watched_at: iso(DateTime::from_timestamp(stamp, 0).unwrap_or(opts.now)),
        });
    }
    Ok(plan)
}

/// What [`apply_watch`] would do now. Writes nothing.
pub async fn preview_watch(
    conn: &mut SqliteConnection,
    sub: &str,
    history: &History,
    opts: &Options,
) -> Result<WatchChanges, sqlx::Error> {
    Ok(plan_watch(conn, sub, history, opts).await?.sum)
}

/// Write one member's history: all of it, or on any error none.
pub async fn apply_watch(
    conn: &mut SqliteConnection,
    sub: &str,
    history: &History,
    durations: &HashMap<(Kind, i64), i64>,
    opts: &Options,
) -> Result<WatchChanges, sqlx::Error> {
    let mut tx = conn.begin_with("BEGIN IMMEDIATE").await?;
    let plan = plan_watch(&mut tx, sub, history, opts).await?;
    for row in &plan.rows {
        let length = durations.get(&(row.kind, row.id)).copied();
        let position = length.map_or(row.position_secs, |l| row.position_secs.min(l));
        sqlx::query(
            "INSERT INTO media_watch_state \
             (sub, media_kind, media_id, position_secs, duration_secs, watched_at, completed) \
             VALUES (?, ?, ?, ?, ?, ?, ?) \
             ON CONFLICT(sub, media_kind, media_id) DO UPDATE SET \
             position_secs = excluded.position_secs, \
             duration_secs = COALESCE(media_watch_state.duration_secs, excluded.duration_secs), \
             watched_at = excluded.watched_at, completed = excluded.completed",
        )
        .bind(sub)
        .bind(row.kind.as_str())
        .bind(row.id)
        .bind(position)
        .bind(length)
        .bind(&row.watched_at)
        .bind(i64::from(row.completed))
        .execute(&mut *tx)
        .await?;
    }
    note(&mut tx, &format!("watch:{sub}"), &plan.seen).await?;
    tx.commit().await?;
    Ok(plan.sum)
}

async fn note(
    conn: &mut SqliteConnection,
    scope: &str,
    seen: &[(Kind, i64, i64)],
) -> Result<(), sqlx::Error> {
    for (kind, id, at) in seen {
        sqlx::query(
            "INSERT INTO plex_import_seen (scope, media_kind, media_id, seen_at) \
             VALUES (?, ?, ?, ?) \
             ON CONFLICT(scope, media_kind, media_id) DO UPDATE SET seen_at = excluded.seen_at",
        )
        .bind(scope)
        .bind(kind.as_str())
        .bind(id)
        .bind(at)
        .execute(&mut *conn)
        .await?;
    }
    Ok(())
}

/// One Plex collection, matched.
#[derive(Debug)]
pub struct Matched {
    pub name: String,
    /// Titles it holds in Plex. A smart collection holds a rule and no title.
    pub titles: usize,
    pub misses: Misses,
    members: Vec<(Kind, i64)>,
}

impl Matched {
    pub fn found(&self) -> usize {
        self.titles - self.misses.values().map(BTreeSet::len).sum::<usize>()
    }
}

pub fn collections(plex: &PlexLibrary, matcher: &Matcher) -> Vec<Matched> {
    plex.collections
        .iter()
        .map(|c| {
            let mut m = Matched {
                name: c.name.clone(),
                titles: 0,
                misses: Misses::new(),
                members: Vec::new(),
            };
            let mut have = HashSet::new();
            let mut labels = HashSet::new();
            for id in &c.items {
                let item = &plex.items[id];
                let found = match item.kind {
                    MOVIE => matcher.movie(item).map(|(id, _)| (Kind::Movie, id)),
                    SHOW => matcher.show(*id).map(|(id, _)| (Kind::Show, id)),
                    _ => Err(Miss::NotCollectable),
                };
                match found {
                    Ok(member) => {
                        m.titles += 1;
                        if have.insert(member) {
                            m.members.push(member);
                        }
                    }
                    Err(miss) => {
                        let label = matcher.describe(item);
                        if labels.insert(label.clone()) {
                            m.titles += 1;
                            m.misses.entry(miss).or_default().insert(label);
                        }
                    }
                }
            }
            m
        })
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CollectionChange {
    pub name: String,
    pub made: bool,
    pub added: usize,
    /// Imported before, and since deleted or renamed here: left alone.
    pub gone_here: bool,
}

struct CollectionPlan {
    id: Option<i64>,
    add: Vec<(Kind, i64)>,
    seen: Vec<(Kind, i64, i64)>,
    change: CollectionChange,
}

fn scope_of(name: &str) -> String {
    format!("collection:{}", name.to_lowercase())
}

async fn plan_collections(
    conn: &mut SqliteConnection,
    matched: &[Matched],
) -> Result<Vec<CollectionPlan>, sqlx::Error> {
    let movies = ids(conn, "movies").await?;
    let shows = ids(conn, "shows").await?;
    let mut plans = Vec::new();
    for m in matched {
        let seen = seen(conn, &scope_of(&m.name)).await?;
        let id: Option<i64> =
            sqlx::query_scalar("SELECT id FROM collections WHERE name = ? COLLATE NOCASE")
                .bind(&m.name)
                .fetch_optional(&mut *conn)
                .await?;
        let mut change = CollectionChange {
            name: m.name.clone(),
            made: false,
            added: 0,
            gone_here: id.is_none() && !seen.is_empty(),
        };
        let have: Vec<(String, i64)> = sqlx::query_as(
            "SELECT media_kind, media_id FROM collection_items WHERE collection_id = ?",
        )
        .bind(id)
        .fetch_all(&mut *conn)
        .await?;
        let have: HashSet<(String, i64)> = have.into_iter().collect();
        let (mut add, mut fresh) = (Vec::new(), Vec::new());
        for &(kind, title) in m.members.iter().filter(|_| !change.gone_here) {
            let exists = if kind == Kind::Movie { &movies } else { &shows };
            let key = (kind.as_str().to_string(), title);
            if !exists.contains(&title) || seen.contains_key(&key) {
                continue;
            }
            fresh.push((kind, title, 0));
            if !have.contains(&key) {
                add.push((kind, title));
            }
        }
        change.made = id.is_none() && !add.is_empty();
        change.added = add.len();
        plans.push(CollectionPlan {
            id,
            add,
            seen: fresh,
            change,
        });
    }
    Ok(plans)
}

/// What [`apply_collections`] would do now. Writes nothing.
pub async fn preview_collections(
    conn: &mut SqliteConnection,
    matched: &[Matched],
) -> Result<Vec<CollectionChange>, sqlx::Error> {
    let plans = plan_collections(conn, matched).await?;
    Ok(plans.into_iter().map(|p| p.change).collect())
}

/// Make the missing collections (as `owner`'s) and add the missing titles to
/// those that exist, whoever made them. All of it, or on any error none.
pub async fn apply_collections(
    conn: &mut SqliteConnection,
    owner: &str,
    matched: &[Matched],
    now: DateTime<Utc>,
) -> Result<Vec<CollectionChange>, sqlx::Error> {
    let mut tx = conn.begin_with("BEGIN IMMEDIATE").await?;
    let plans = plan_collections(&mut tx, matched).await?;
    // A collection is shown in the order its titles were added, so each one
    // gets its own microsecond.
    let mut clock = now;
    let mut tick = || {
        clock += chrono::Duration::microseconds(1);
        clock.to_rfc3339_opts(SecondsFormat::Micros, false)
    };
    for plan in &plans {
        if !plan.add.is_empty() {
            let id = match plan.id {
                Some(id) => id,
                None => {
                    let at = tick();
                    sqlx::query(
                        "INSERT INTO collections (sub, name, created_at, updated_at) \
                         VALUES (?1, ?2, ?3, ?3)",
                    )
                    .bind(owner)
                    .bind(&plan.change.name)
                    .bind(at)
                    .execute(&mut *tx)
                    .await?
                    .last_insert_rowid()
                }
            };
            for (kind, title) in &plan.add {
                sqlx::query(
                    "INSERT INTO collection_items (collection_id, media_kind, media_id, added_at) \
                     VALUES (?, ?, ?, ?)",
                )
                .bind(id)
                .bind(kind.as_str())
                .bind(title)
                .bind(tick())
                .execute(&mut *tx)
                .await?;
            }
            sqlx::query("UPDATE collections SET updated_at = ? WHERE id = ?")
                .bind(tick())
                .bind(id)
                .execute(&mut *tx)
                .await?;
        }
        note(&mut tx, &scope_of(&plan.change.name), &plan.seen).await?;
    }
    tx.commit().await?;
    Ok(plans.into_iter().map(|p| p.change).collect())
}
