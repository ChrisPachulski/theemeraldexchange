//! Catalog sync (`syncOnce` in iptvSync.ts; the EPG half is `epg::refresh`).
//!
//! One run fetches categories and the three catalog lists, expands only
//! changed or missing episodes, then writes in ONE transaction: upsert, delete what this
//! run did not see (by `fetched_at`), soft-delete orphaned title links, re-link
//! and prune categories. Rows go in as one JSON array per table through
//! `json_each`, so the write lock is held for SQL time only, not per-row
//! round-trips.

use std::sync::Arc;

use chrono::{DateTime, Utc};
use serde::Serialize;
use sqlx::SqlitePool;
use tokio::sync::watch;

use crate::config::Config;
use crate::xtream::{self, Client, Creds, Kind, iso};

mod episodes;

#[derive(Clone, Debug, PartialEq)]
pub struct SyncStats {
    pub channels: usize,
    pub vod: usize,
    pub series: usize,
    pub episodes: usize,
    pub epg: usize,
    pub categories: usize,
    pub duration_ms: i64,
    pub started_at: String,
    pub finished_at: String,
}

#[derive(Clone, Debug, PartialEq)]
pub enum SyncResult {
    Busy { busy: bool },
    Done(SyncStats),
}

pub struct CatalogSync {
    pub pool: SqlitePool,
    config: Arc<Config>,
    running: watch::Sender<bool>,
}

struct Release<'a>(&'a watch::Sender<bool>);
impl Drop for Release<'_> {
    fn drop(&mut self) {
        self.0.send_replace(false);
    }
}

impl CatalogSync {
    pub fn new(pool: SqlitePool, config: Arc<Config>) -> Arc<Self> {
        Arc::new(CatalogSync {
            pool,
            config,
            running: watch::Sender::new(false),
        })
    }

    /// A catalog refresh has priority over the overnight picture sweep.
    /// Subscribe before checking the state so a refresh that begins during
    /// a capture also interrupts it, even if the refresh ends quickly.
    pub(crate) async fn while_idle<T>(&self, work: impl Future<Output = T>) -> Option<T> {
        let mut running = self.running.subscribe();
        if *running.borrow() {
            return None;
        }
        tokio::select! {
            biased;
            _ = running.changed() => None,
            result = work => Some(result),
        }
    }

    fn begin(&self) -> Option<Release<'_>> {
        let acquired = self.running.send_if_modified(|running| {
            if *running {
                return false;
            }
            *running = true;
            true
        });
        acquired.then(|| Release(&self.running))
    }

    /// Single-flight: a call while another run is in progress returns `Busy`.
    /// Records `last_sync` = `ok` or `error:<message>` either way.
    pub async fn sync_once(&self) -> Result<SyncResult, String> {
        self.sync_at(Utc::now()).await
    }

    /// A stopped container may have committed titles while still staging
    /// the guide. Resume that stage without repeating thousands of requests.
    /// A recorded failure is a completed attempt, never a retry-on-boot loop.
    pub(crate) async fn on_start(&self) -> Result<(), String> {
        let now = Utc::now();
        let last = get_state(&self.pool, "last_sync").await.map_err(db_err)?;
        let last_ts = last.as_ref().map(|(_, ts)| ts.as_str());
        let phase = get_state(&self.pool, "sync_phase")
            .await
            .map_err(db_err)?
            .filter(|(_, ts)| last_ts.is_none_or(|t| ts.as_str() > t));
        let mut resume_guide = phase.as_ref().is_some_and(|(step, ts)| {
            step == "guide" && !crate::scheduler::needs_bootstrap(Some(ts), now)
        });
        if !resume_guide && (phase.is_some() || crate::scheduler::needs_bootstrap(last_ts, now)) {
            self.sync_once().await?;
            return Ok(());
        }
        // Older binaries had no phase row. All three lists were committed
        // in one transaction and share the run's fetched_at.
        let mut legacy = None;
        if !resume_guide
            && let Some(ts) = last_ts
            && let Ok(completed) = DateTime::parse_from_rfc3339(ts)
        {
            resume_guide = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM channels \
                 WHERE source = 'xtream' AND julianday(fetched_at) > julianday(?) AND julianday(fetched_at) <= julianday(?))",
            )
            .bind(ts)
            .bind(iso(now))
            .fetch_one(&self.pool)
            .await
            .map_err(db_err)?;
            legacy = Some(completed.timestamp());
        }
        if !resume_guide {
            return Ok(());
        }
        let Some(_release) = self.begin() else {
            return Ok(());
        };
        if let Some(since) = legacy {
            episodes::retain_unverified(&self.pool, since, &iso(now)).await?;
        }
        tracing::info!("resuming interrupted guide refresh");
        let result = crate::epg::refresh(&self.pool, &self.config, now).await;
        let programmes = self.finish(result, Utc::now()).await?;
        tracing::info!(programmes, "interrupted guide refresh completed");
        Ok(())
    }

    /// `sync_once` with the clock started at `started`; later times are
    /// `started` plus elapsed, so a test can pin the EPG window.
    pub(crate) async fn sync_at(&self, started: DateTime<Utc>) -> Result<SyncResult, String> {
        let Some(_release) = self.begin() else {
            return Ok(SyncResult::Busy { busy: true });
        };
        let t0 = std::time::Instant::now();
        let now = || started + chrono::TimeDelta::from_std(t0.elapsed()).unwrap_or_default();
        put_state(&self.pool, "sync_phase", "catalog", &iso(started))
            .await
            .map_err(db_err)?;
        let outcome = self.run(started, now).await;
        let finished = now();
        let mut stats = self.finish(outcome, finished).await?;
        stats.started_at = iso(started);
        stats.finished_at = iso(finished);
        stats.duration_ms = (finished - started).num_milliseconds();
        Ok(SyncResult::Done(stats))
    }

    async fn finish<T>(
        &self,
        outcome: Result<T, String>,
        finished: DateTime<Utc>,
    ) -> Result<T, String> {
        let value = match &outcome {
            Ok(_) => "ok".to_owned(),
            Err(e) => format!("error:{e}"),
        };
        let mut tx = self.pool.begin().await.map_err(db_err)?;
        sqlx::query(UPSERT_STATE)
            .bind("last_sync")
            .bind(value)
            .bind(iso(finished))
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
        sqlx::query("DELETE FROM iptv_sync_state WHERE key='sync_phase'")
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
        tx.commit().await.map_err(db_err)?;
        outcome
    }

    async fn run(
        &self,
        started: DateTime<Utc>,
        now: impl Fn() -> DateTime<Utc>,
    ) -> Result<SyncStats, String> {
        let fetched_at = &iso(started);
        let mut x = Client::new(
            Creds::from_config(&self.config)?,
            self.config.iptv_list_timeout_ms,
        )?;

        // Read once, before any fetch. Confirm empty lists only where the
        // reconcile would actually prune a previously populated catalog.
        x.populated_lists = sqlx::query_scalar(
            "SELECT 'get_live_streams' WHERE EXISTS (SELECT 1 FROM channels WHERE source = 'xtream') \
             UNION ALL SELECT 'get_vod_streams' WHERE EXISTS (SELECT 1 FROM vod) \
             UNION ALL SELECT 'get_series' WHERE EXISTS (SELECT 1 FROM series) \
             UNION ALL SELECT 'get_' || kind || '_categories' FROM categories \
               WHERE category_id < 9000000000000 GROUP BY kind",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;
        let (live_cats, vod_cats, series_cats) = tokio::try_join!(
            x.categories(Kind::Live),
            x.categories(Kind::Vod),
            x.categories(Kind::Series)
        )?;
        let (live, vod, mut series) = tokio::try_join!(
            x.live_streams(fetched_at),
            x.vod_streams(fetched_at),
            x.series_list(fetched_at)
        )?;

        // An all-empty answer is a broken panel, not an empty catalog: reconciling
        // it would wipe everything.
        if [
            live_cats.len(),
            vod_cats.len(),
            series_cats.len(),
            live.len(),
            vod.len(),
            series.len(),
        ]
        .iter()
        .all(|n| *n == 0)
        {
            return Err("xtream_empty_response".into());
        }

        let (episodes, retry) =
            episodes::expand(&self.pool, &x, &mut series, || now().timestamp()).await?;

        let mut tx = self.pool.begin().await.map_err(db_err)?;
        sqlx::query(UPSERT_STATE)
            .bind(episodes::KEY)
            .bind(retry)
            .bind(fetched_at)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
        for (kind, cats) in [
            (Kind::Live, &live_cats),
            (Kind::Vod, &vod_cats),
            (Kind::Series, &series_cats),
        ] {
            let rows: Vec<_> = cats
                .iter()
                .map(|c| serde_json::json!({"category_id": c.category_id, "name": c.name, "parent_id": c.parent_id}))
                .collect();
            exec(
                &mut tx,
                UPSERT_CATEGORIES,
                &[json(&rows), kind.as_str().into()],
            )
            .await?;
        }
        exec(
            &mut tx,
            UPSERT_CHANNELS,
            &[json(&live.iter().map(channel_json).collect::<Vec<_>>())],
        )
        .await?;
        exec(
            &mut tx,
            UPSERT_VOD,
            &[json(&vod.iter().map(vod_json).collect::<Vec<_>>())],
        )
        .await?;
        exec(
            &mut tx,
            UPSERT_SERIES,
            &[json(&series.iter().map(series_json).collect::<Vec<_>>())],
        )
        .await?;
        exec(
            &mut tx,
            UPSERT_EPISODES,
            &[json(&episodes.iter().map(episode_json).collect::<Vec<_>>())],
        )
        .await?;

        // Reconcile: what this run did not see is gone. Episodes of a de-listed
        // series go with it (ON DELETE CASCADE). Title links are soft-deleted;
        // the nightly sweep hard-deletes them after 14 days.
        // Tuner channels are not the provider's to de-list (tuner::store).
        for (table, own) in [
            ("channels", " AND source = 'xtream'"),
            ("vod", ""),
            ("series", ""),
        ] {
            exec(
                &mut tx,
                &format!("DELETE FROM {table} WHERE fetched_at != ?1{own}"),
                &[fetched_at.into()],
            )
            .await?;
        }
        // Only borrow artwork from the current catalog, never a stale row
        // or a URL guessed from the event's changing slot or channel number.
        exec(&mut tx, include_str!("nhl_event_icons.sql"), &[]).await?;
        exec(&mut tx, SOFT_DELETE_LINKS, &[]).await?;
        for (kind, cats) in [
            (Kind::Live, &live_cats),
            (Kind::Vod, &vod_cats),
            (Kind::Series, &series_cats),
        ] {
            let ids: Vec<i64> = cats.iter().map(|c| c.category_id).collect();
            exec(
                &mut tx,
                PRUNE_CATEGORIES,
                &[kind.as_str().into(), json(&ids)],
            )
            .await?;
        }
        // Re-listed titles get their link back (removed_at cleared).
        exec(&mut tx, LINK_TITLES, &[]).await?;
        sqlx::query(UPSERT_STATE)
            .bind("sync_phase")
            .bind("guide")
            .bind(fetched_at)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
        tx.commit().await.map_err(db_err)?;

        let epg = crate::epg::refresh(&self.pool, &self.config, now()).await?;

        // Planner stats for the guide's channel/time lookups; never fails the sync.
        if let Err(e) = sqlx::query("PRAGMA optimize").execute(&self.pool).await {
            tracing::warn!("pragma optimize failed: {e}");
        }

        Ok(SyncStats {
            channels: live.len(),
            vod: vod.len(),
            series: series.len(),
            episodes: episodes.len(),
            epg,
            categories: live_cats.len() + vod_cats.len() + series_cats.len(),
            duration_ms: 0,
            started_at: String::new(),
            finished_at: String::new(),
        })
    }
}

pub async fn get_state(
    pool: &SqlitePool,
    key: &str,
) -> Result<Option<(String, String)>, sqlx::Error> {
    sqlx::query_as("SELECT value, ts FROM iptv_sync_state WHERE key = ?")
        .bind(key)
        .fetch_optional(pool)
        .await
}

const UPSERT_STATE: &str = "INSERT INTO iptv_sync_state (key, value, ts) VALUES (?1, ?2, ?3) \
         ON CONFLICT(key) DO UPDATE SET value=excluded.value, ts=excluded.ts";

pub async fn put_state(
    pool: &SqlitePool,
    key: &str,
    value: &str,
    ts: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(UPSERT_STATE)
        .bind(key)
        .bind(value)
        .bind(ts)
        .execute(pool)
        .await
        .map(|_| ())
}

fn db_err(e: sqlx::Error) -> String {
    format!("db: {e}")
}

fn json<T: Serialize>(v: &T) -> String {
    serde_json::to_string(v).expect("rows serialize")
}

async fn exec(tx: &mut sqlx::SqliteConnection, sql: &str, args: &[String]) -> Result<(), String> {
    // `sql` is one of this module's constants or a table name from a fixed list.
    let mut q = sqlx::query(sqlx::AssertSqlSafe(sql));
    for a in args {
        q = q.bind(a);
    }
    q.execute(tx).await.map(|_| ()).map_err(db_err)
}

fn channel_json(r: &xtream::ChannelRow) -> serde_json::Value {
    serde_json::json!({
        "stream_id": r.stream_id, "num": r.num, "name": r.name, "stream_icon": r.stream_icon,
        "epg_channel_id": r.epg_channel_id, "category_id": r.category_id, "is_adult": r.is_adult,
        "tv_archive": r.tv_archive, "tv_archive_duration": r.tv_archive_duration,
        "added_ts": r.added_ts, "fetched_at": r.fetched_at,
    })
}
fn vod_json(r: &xtream::VodRow) -> serde_json::Value {
    serde_json::json!({
        "stream_id": r.stream_id, "name": r.name, "stream_icon": r.stream_icon, "rating": r.rating,
        "category_id": r.category_id, "container_extension": r.container_extension, "added_ts": r.added_ts,
        "tmdb_id": r.tmdb_id, "year": r.year, "plot": r.plot, "director": r.director,
        "cast_csv": r.cast_csv, "fetched_at": r.fetched_at,
    })
}
fn series_json(r: &xtream::SeriesRow) -> serde_json::Value {
    serde_json::json!({
        "series_id": r.series_id, "name": r.name, "cover": r.cover, "plot": r.plot, "rating": r.rating,
        "category_id": r.category_id, "tmdb_id": r.tmdb_id, "last_modified": r.last_modified,
        "fetched_at": r.fetched_at,
    })
}
fn episode_json(r: &xtream::EpisodeRow) -> serde_json::Value {
    serde_json::json!({
        "episode_id": r.episode_id, "series_id": r.series_id, "season": r.season,
        "episode_num": r.episode_num, "title": r.title, "container_extension": r.container_extension,
        "added_ts": r.added_ts, "plot": r.plot, "duration_secs": r.duration_secs,
    })
}

// `WHERE true` keeps SQLite from reading the upsert's ON as a join constraint.
// Ids from 9000000000000 up are the tuner source's (tuner::TUNER_ID_BASE): a
// provider row there is dropped rather than allowed to overwrite a tuner's,
// and the reconcile below never prunes them.
const UPSERT_CATEGORIES: &str = "
INSERT INTO categories (category_id, kind, name, parent_id)
SELECT value->>'category_id', ?2, value->>'name', value->>'parent_id' FROM json_each(?1)
WHERE CAST(value->>'category_id' AS INTEGER) < 9000000000000
ON CONFLICT(kind, category_id) DO UPDATE SET name=excluded.name, parent_id=excluded.parent_id";

const UPSERT_CHANNELS: &str = "
INSERT INTO channels (stream_id, num, name, stream_icon, epg_channel_id, category_id,
  is_adult, tv_archive, tv_archive_duration, added_ts, fetched_at)
SELECT value->>'stream_id', value->>'num', value->>'name', value->>'stream_icon', value->>'epg_channel_id',
  value->>'category_id', value->>'is_adult', value->>'tv_archive', value->>'tv_archive_duration',
  value->>'added_ts', value->>'fetched_at'
FROM json_each(?1) WHERE CAST(value->>'stream_id' AS INTEGER) < 9000000000000
ON CONFLICT(stream_id) DO UPDATE SET
  num=excluded.num, name=excluded.name, stream_icon=excluded.stream_icon,
  epg_channel_id=excluded.epg_channel_id, category_id=excluded.category_id,
  is_adult=excluded.is_adult, tv_archive=excluded.tv_archive,
  tv_archive_duration=excluded.tv_archive_duration, added_ts=excluded.added_ts,
  fetched_at=excluded.fetched_at
WHERE channels.source = 'xtream'";

const UPSERT_VOD: &str = "
INSERT INTO vod (stream_id, name, stream_icon, rating, category_id, container_extension,
  added_ts, tmdb_id, year, plot, director, cast_csv, fetched_at)
SELECT value->>'stream_id', value->>'name', value->>'stream_icon', value->>'rating', value->>'category_id',
  value->>'container_extension', value->>'added_ts', value->>'tmdb_id', value->>'year', value->>'plot',
  value->>'director', value->>'cast_csv', value->>'fetched_at'
FROM json_each(?1) WHERE true
ON CONFLICT(stream_id) DO UPDATE SET
  name=excluded.name, stream_icon=excluded.stream_icon, rating=excluded.rating,
  category_id=excluded.category_id, container_extension=excluded.container_extension,
  added_ts=excluded.added_ts, tmdb_id=excluded.tmdb_id, year=excluded.year,
  plot=excluded.plot, director=excluded.director, cast_csv=excluded.cast_csv,
  fetched_at=excluded.fetched_at";

const UPSERT_SERIES: &str = "
INSERT INTO series (series_id, name, cover, plot, rating, category_id, tmdb_id, last_modified, fetched_at)
SELECT value->>'series_id', value->>'name', value->>'cover', value->>'plot', value->>'rating',
  value->>'category_id', value->>'tmdb_id', value->>'last_modified', value->>'fetched_at'
FROM json_each(?1) WHERE true
ON CONFLICT(series_id) DO UPDATE SET
  name=excluded.name, cover=excluded.cover, plot=excluded.plot, rating=excluded.rating,
  category_id=excluded.category_id, tmdb_id=excluded.tmdb_id,
  last_modified=excluded.last_modified, fetched_at=excluded.fetched_at";

const UPSERT_EPISODES: &str = "
INSERT INTO series_episodes (episode_id, series_id, season, episode_num, title,
  container_extension, added_ts, plot, duration_secs)
SELECT value->>'episode_id', value->>'series_id', value->>'season', value->>'episode_num', value->>'title',
  value->>'container_extension', value->>'added_ts', value->>'plot', value->>'duration_secs'
FROM json_each(?1) WHERE true
ON CONFLICT(episode_id) DO UPDATE SET
  series_id=excluded.series_id, season=excluded.season, episode_num=excluded.episode_num,
  title=excluded.title, container_extension=excluded.container_extension,
  added_ts=excluded.added_ts, plot=excluded.plot, duration_secs=excluded.duration_secs";

const SOFT_DELETE_LINKS: &str = "
UPDATE iptv_title_link SET removed_at = datetime('now')
WHERE removed_at IS NULL AND (
  (iptv_kind = 'vod' AND iptv_id NOT IN (SELECT stream_id FROM vod)) OR
  (iptv_kind = 'series' AND iptv_id NOT IN (SELECT series_id FROM series)))";

const PRUNE_CATEGORIES: &str = "DELETE FROM categories WHERE kind = ?1 AND category_id < 9000000000000 \
     AND category_id NOT IN (SELECT value FROM json_each(?2))";

const LINK_TITLES: &str = "
INSERT INTO iptv_title_link (iptv_kind, iptv_id, tmdb_kind, tmdb_id)
SELECT 'vod', stream_id, 'movie', tmdb_id FROM vod WHERE tmdb_id IS NOT NULL
UNION ALL
SELECT 'series', series_id, 'tv', tmdb_id FROM series WHERE tmdb_id IS NOT NULL
ON CONFLICT(iptv_kind, iptv_id) DO UPDATE
  SET tmdb_id = excluded.tmdb_id, tmdb_kind = excluded.tmdb_kind, removed_at = NULL";

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testpanel::{Panel, Scenario, json_fixture};
    use serde_json::json;

    /// The iptvSync.test.ts fixture catalog.
    fn fixture(panel: &Panel) {
        panel.set(
            "get_live_categories",
            json!([{"category_id": 1, "category_name": "News", "parent_id": 0}]),
        );
        panel.set(
            "get_vod_categories",
            json!([{"category_id": 2, "category_name": "Action", "parent_id": 0}]),
        );
        panel.set(
            "get_series_categories",
            json!([{"category_id": 3, "category_name": "Drama", "parent_id": 0}]),
        );
        panel.set(
            "get_live_streams",
            json!([{"stream_id": 10, "num": 1, "name": "C", "epg_channel_id": "c.1",
            "category_id": 1, "is_adult": 0, "tv_archive": 1, "tv_archive_duration": 7}]),
        );
        panel.set(
            "get_vod_streams",
            json!([{"stream_id": 20, "name": "M", "rating": 7, "category_id": 2,
            "container_extension": "mp4", "tmdb_id": 603, "year": 1999}]),
        );
        panel.set(
            "get_series",
            json!([{"series_id": 30, "name": "S", "category_id": 3, "tmdb_id": 1399}]),
        );
        panel.set(
            "get_series_info",
            json!({"episodes": {"1": [{"id": "101", "episode_num": 1, "title": "Pilot",
            "container_extension": "mp4", "info": {"duration_secs": 1200}}]}}),
        );
    }

    async fn setup() -> (Panel, Arc<CatalogSync>, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let pool = crate::db::open(dir.path().join("iptv.db").to_str().unwrap())
            .await
            .unwrap();
        let panel = Panel::start().await;
        fixture(&panel);
        let sync = CatalogSync::new(pool, Arc::new(panel.config()));
        (panel, sync, dir)
    }

    async fn count(pool: &SqlitePool, sql: &str) -> i64 {
        sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
            .fetch_one(pool)
            .await
            .unwrap()
    }

    fn done(r: SyncResult) -> SyncStats {
        match r {
            SyncResult::Done(s) => s,
            SyncResult::Busy { .. } => panic!("expected a completed sync"),
        }
    }

    #[tokio::test]
    async fn hockey_slots_do_not_inherit_the_shared_football_placeholder() {
        use crate::catalog::{self, ListOpts};

        let (panel, sync, _dir) = setup().await;
        let offline = "https://art.example/offline.png";
        let hockey = "https://art.example/nhl.png";
        let specific = "https://art.example/nhl13.png";
        let other = "https://other.example/offline.png";
        let mut rows = json!([
            {"stream_id":11, "num":51, "name":"NHL 11: Visitors @ Toronto Maple Leafs | Home Stream", "stream_icon":offline},
            {"stream_id":12, "num":52, "name":"NHL 12: Visitors @ Toronto Maple Leafs | Away Stream", "stream_icon":offline},
            {"stream_id":13, "num":53, "name":"NHL 13: Toronto Maple Leafs [National Feed]", "stream_icon":specific},
            {"stream_id":14, "num":54, "name":"NFL 11: Home Stream", "stream_icon":offline},
            {"stream_id":15, "num":55, "name":"NHL 04: Other source", "stream_icon":other},
            {"stream_id":16, "num":56, "name":"NHL 05: No art"},
            {"stream_id":17, "num":57, "name":"US (TV) NHL", "stream_icon":hockey}
        ]);
        panel.set("get_live_streams", rows.clone());
        done(sync.sync_once().await.unwrap());
        let search = ListOpts {
            q: Some("Toronto Maple Leafs".into()),
            ..Default::default()
        };
        let page = catalog::list_live(&sync.pool, &search).await.unwrap();
        assert_eq!(page.total, 3);
        assert_eq!(page.items[0].stream_icon.as_deref(), Some(hockey));
        assert_eq!(page.items[1].stream_icon.as_deref(), Some(hockey));
        assert_eq!(page.items[2].stream_icon.as_deref(), Some(specific));
        let now = catalog::epg_now(&sync.pool, &[11, 12], "2026-01-01T00:00:00Z")
            .await
            .unwrap();
        assert_eq!(now.len(), 2);
        assert!(
            now.iter()
                .all(|row| row.stream_icon.as_deref() == Some(hockey))
        );

        // The same slots are reused and renumbered for tomorrow's games.
        rows[0]["name"] = json!("NHL 11: Next game");
        rows[0]["num"] = json!(81);
        rows[1]["stream_icon"] = json!("https://art.example/team.png");
        panel.set("get_live_streams", rows);
        done(sync.sync_once().await.unwrap());
        let all = catalog::list_live(&sync.pool, &ListOpts::default())
            .await
            .unwrap();
        let icon = |id| {
            all.items
                .iter()
                .find(|c| c.stream_id == id)
                .unwrap()
                .stream_icon
                .as_deref()
        };
        assert_eq!(icon(11), Some(hockey));
        assert_eq!(icon(12), Some("https://art.example/team.png"));
        assert_eq!(icon(14), Some(offline));
        assert_eq!(icon(15), Some(other));
        assert_eq!(icon(16), None);
    }

    #[tokio::test]
    async fn hockey_fallback_requires_a_current_public_sibling_and_an_exact_placeholder() {
        use crate::catalog::{ListOpts, list_live};

        let (panel, sync, _dir) = setup().await;
        let offline = "https://logos.example/sport/offline.png";
        let signed = "https://logos.example/sport/offline.png?image=custom";
        let mut rows = json!([
            {"stream_id":1, "num":1, "name":"NHL 11: Home", "stream_icon":offline},
            {"stream_id":2, "num":2, "name":"NHL 12: Away", "stream_icon":signed},
            {"stream_id":3, "num":3, "name":"NHL", "stream_icon":"https://logos.example/sport/nhl.png"},
            {"stream_id":4, "num":4, "name":"NHL", "stream_icon":"https://logos.example/nhl.png"},
            {"stream_id":5, "num":5, "name":"Restricted", "is_adult":1, "stream_icon":"https://logos.example/sport/nhl.png"}
        ]);
        panel.set("get_live_streams", rows.clone());
        done(sync.sync_once().await.unwrap());
        let first = list_live(&sync.pool, &ListOpts::default()).await.unwrap();
        assert_eq!(
            first.items[0].stream_icon.as_deref(),
            Some("https://logos.example/sport/nhl.png")
        );
        assert_eq!(first.items[1].stream_icon.as_deref(), Some(signed));

        // Only a restricted row and a different directory remain today.
        // Yesterday's public row must not authorize a guessed URL.
        rows.as_array_mut().unwrap().remove(2);
        panel.set("get_live_streams", rows);
        done(sync.sync_once().await.unwrap());
        let next = list_live(&sync.pool, &ListOpts::default()).await.unwrap();
        assert_eq!(next.items[0].stream_icon.as_deref(), Some(offline));
    }

    #[tokio::test]
    async fn populates_the_catalog_and_records_last_sync() {
        let (_panel, sync, _dir) = setup().await;
        let s = done(sync.sync_once().await.unwrap());
        assert_eq!(
            (s.channels, s.vod, s.series, s.episodes, s.categories),
            (1, 1, 1, 1, 3)
        );
        let p = &sync.pool;
        let ch: (String, Option<String>, i64, Option<i64>) =
            sqlx::query_as("SELECT name, epg_channel_id, tv_archive, tv_archive_duration FROM channels WHERE stream_id = 10")
                .fetch_one(p)
                .await
                .unwrap();
        assert_eq!(ch, ("C".into(), Some("c.1".into()), 1, Some(7)));
        let ep: (i64, i64, String, Option<i64>) =
            sqlx::query_as("SELECT series_id, season, title, duration_secs FROM series_episodes WHERE episode_id = '101'")
                .fetch_one(p)
                .await
                .unwrap();
        assert_eq!(ep, (30, 1, "Pilot".into(), Some(1200)));
        let links: Vec<(String, i64, String, i64)> = sqlx::query_as(
            "SELECT iptv_kind, iptv_id, tmdb_kind, tmdb_id FROM iptv_title_link ORDER BY iptv_kind",
        )
        .fetch_all(p)
        .await
        .unwrap();
        assert_eq!(
            links,
            vec![
                ("series".into(), 30, "tv".into(), 1399),
                ("vod".into(), 20, "movie".into(), 603)
            ]
        );
        assert_eq!(get_state(p, "last_sync").await.unwrap().unwrap().0, "ok");
    }

    #[tokio::test]
    async fn a_delisted_title_goes_its_link_is_tombstoned_and_its_category_pruned() {
        let (panel, sync, _dir) = setup().await;
        done(sync.sync_once().await.unwrap());

        // fetched_at has millisecond resolution; keep the runs apart.
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        panel.set("get_vod_streams", json!([]));
        panel.set("get_vod_categories", json!([]));
        panel.set("get_series", json!([]));
        let s = done(sync.sync_once().await.unwrap());
        assert_eq!((s.channels, s.vod, s.series), (1, 0, 0));
        let p = &sync.pool;
        assert_eq!(count(p, "SELECT COUNT(*) FROM vod").await, 0);
        assert_eq!(count(p, "SELECT COUNT(*) FROM series").await, 0);
        assert_eq!(
            count(p, "SELECT COUNT(*) FROM series_episodes").await,
            0,
            "episodes cascade with their series"
        );
        assert_eq!(count(p, "SELECT COUNT(*) FROM channels").await, 1);
        assert_eq!(
            count(
                p,
                "SELECT COUNT(*) FROM iptv_title_link WHERE removed_at IS NOT NULL"
            )
            .await,
            2
        );
        let kinds: Vec<String> = sqlx::query_scalar("SELECT kind FROM categories ORDER BY kind")
            .fetch_all(p)
            .await
            .unwrap();
        assert_eq!(
            kinds,
            vec!["live", "series"],
            "vod's category is pruned, the others stay"
        );

        // Re-listed: the tombstone is cleared.
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        fixture(&panel);
        done(sync.sync_once().await.unwrap());
        assert_eq!(
            count(
                p,
                "SELECT COUNT(*) FROM iptv_title_link WHERE removed_at IS NULL"
            )
            .await,
            2
        );
        assert_eq!(count(p, "SELECT COUNT(*) FROM categories").await, 3);
    }

    #[tokio::test]
    async fn a_non_array_list_fails_the_sync_without_deleting_anything() {
        let (panel, sync, _dir) = setup().await;
        done(sync.sync_once().await.unwrap());
        panel.set("get_vod_streams", json!({"user_info": {"auth": 0}}));
        let err = sync.sync_once().await.unwrap_err();
        assert_eq!(err, "xtream.get_vod_streams_not_a_list");
        let p = &sync.pool;
        assert_eq!(count(p, "SELECT COUNT(*) FROM vod").await, 1);
        assert_eq!(
            count(
                p,
                "SELECT COUNT(*) FROM iptv_title_link WHERE removed_at IS NULL"
            )
            .await,
            2
        );
        let (value, _) = get_state(p, "last_sync").await.unwrap().unwrap();
        assert_eq!(value, "error:xtream.get_vod_streams_not_a_list");
    }

    #[tokio::test]
    async fn a_wrong_list_shape_cannot_replace_the_lineup_with_channel_zero() {
        let (panel, sync, _dir) = setup().await;
        let now = Utc::now();
        done(sync.sync_at(now).await.unwrap());
        panel.set("get_live_streams", json!([{"error":"failed to authorize"}]));
        let err = sync
            .sync_at(now + chrono::TimeDelta::seconds(5))
            .await
            .unwrap_err();
        assert_eq!(err, "xtream.get_live_streams_invalid_row");
        assert_eq!(
            count(
                &sync.pool,
                "SELECT COUNT(*) FROM channels WHERE stream_id=10"
            )
            .await,
            1
        );
    }

    #[tokio::test]
    async fn single_blank_category_vod_and_series_reads_cannot_prune_working_titles() {
        let (panel, sync, _dir) = setup().await;
        let now = Utc::now();
        done(sync.sync_at(now).await.unwrap());
        for action in [
            "get_live_categories",
            "get_vod_categories",
            "get_series_categories",
            "get_vod_streams",
            "get_series",
        ] {
            panel.next_reply(action, json!([]));
        }
        let s = done(
            sync.sync_at(now + chrono::TimeDelta::seconds(5))
                .await
                .unwrap(),
        );
        assert_eq!(
            (s.categories, s.channels, s.vod, s.series, s.episodes),
            (3, 1, 1, 1, 1)
        );
        assert_eq!(
            count(
                &sync.pool,
                "SELECT COUNT(*) FROM iptv_title_link WHERE removed_at IS NULL"
            )
            .await,
            2
        );
    }

    #[tokio::test]
    async fn a_failed_live_read_then_one_empty_response_cannot_clear_the_catalog() {
        let (panel, sync, _dir) = setup().await;
        let now = Utc::now();
        done(sync.sync_at(now).await.unwrap());
        panel.next_status("get_live_streams", 502);
        panel.set("get_live_streams", json!([]));
        let err = sync
            .sync_at(now + chrono::TimeDelta::seconds(5))
            .await
            .unwrap_err();
        assert_eq!(err, "xtream.get_live_streams_unconfirmed_empty");
        assert_eq!(count(&sync.pool, "SELECT COUNT(*) FROM channels").await, 1);
    }

    #[tokio::test]
    async fn recovery_one_empty_live_list_cannot_erase_a_populated_lineup() {
        let (panel, sync, _dir) = setup().await;
        let now = Utc::now();
        done(sync.sync_at(now).await.unwrap());
        panel.next_reply("get_live_streams", json!([]));
        let refreshed = done(
            sync.sync_at(now + chrono::TimeDelta::seconds(5))
                .await
                .unwrap(),
        );
        assert_eq!(refreshed.channels, 1);
        assert_eq!(
            count(
                &sync.pool,
                "SELECT COUNT(*) FROM channels WHERE stream_id = 10"
            )
            .await,
            1
        );

        // A genuine removal must still be reconciled.
        panel.set("get_live_streams", json!([]));
        let cleared = done(
            sync.sync_at(now + chrono::TimeDelta::seconds(10))
                .await
                .unwrap(),
        );
        assert_eq!(cleared.channels, 0);
        assert_eq!(count(&sync.pool, "SELECT COUNT(*) FROM channels").await, 0);
    }

    #[tokio::test]
    async fn recovery_failed_confirmation_keeps_the_last_good_lineup() {
        let (panel, sync, _dir) = setup().await;
        let now = Utc::now();
        done(sync.sync_at(now).await.unwrap());
        panel.next_reply("get_live_streams", json!([]));
        panel.set_status("get_live_streams", 503);
        assert!(
            sync.sync_at(now + chrono::TimeDelta::seconds(5))
                .await
                .is_err()
        );
        assert_eq!(
            count(
                &sync.pool,
                "SELECT COUNT(*) FROM channels WHERE stream_id = 10"
            )
            .await,
            1
        );
    }

    #[tokio::test]
    async fn an_all_empty_panel_is_an_error_not_an_empty_catalog() {
        let (panel, sync, _dir) = setup().await;
        done(sync.sync_once().await.unwrap());
        for action in [
            "get_live_categories",
            "get_vod_categories",
            "get_series_categories",
            "get_live_streams",
            "get_vod_streams",
            "get_series",
        ] {
            panel.set(action, json!([]));
        }
        assert_eq!(sync.sync_once().await.unwrap_err(), "xtream_empty_response");
        assert_eq!(count(&sync.pool, "SELECT COUNT(*) FROM channels").await, 1);
    }

    #[tokio::test]
    async fn aborting_the_first_guide_download_resumes_only_the_guide() {
        let (panel, sync, _dir) = setup().await;
        panel.hold_feed("/xmltv.php");
        {
            let run = sync.sync_once();
            let arrived = async {
                while panel.feed_hits().is_empty() {
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            };
            tokio::select! {
                _=run=>panic!("test guide must still be open"),
                observed=tokio::time::timeout(std::time::Duration::from_secs(5),arrived)=>observed.unwrap(),
            }
        }
        let baseline = panel.hits();
        assert_eq!(
            get_state(&sync.pool, "sync_phase")
                .await
                .unwrap()
                .unwrap()
                .0,
            "guide"
        );
        assert!(get_state(&sync.pool, "last_sync").await.unwrap().is_none());
        panel.set_feed("/xmltv.php", b"<tv></tv>");
        sync.on_start().await.unwrap();
        sync.on_start().await.unwrap();
        assert_eq!(panel.hits(), baseline);
        assert_eq!(panel.feed_hits(), ["/xmltv.php", "/xmltv.php"]);
        assert!(get_state(&sync.pool, "sync_phase").await.unwrap().is_none());
        assert_eq!(
            get_state(&sync.pool, "last_sync").await.unwrap().unwrap().0,
            "ok"
        );
    }

    #[tokio::test]
    async fn panel_denial_wrapped_in_json_stops_episode_requests_immediately() {
        let (panel, sync, _dir) = setup().await;
        panel.set(
            "get_series",
            serde_json::Value::Array(
                (1..=8)
                    .map(|i| json!({"series_id":i,"name":"Control"}))
                    .collect(),
            ),
        );
        panel.set("get_series_info", json!({"user_info":{"auth":0}}));
        let result = done(sync.sync_once().await.unwrap());
        assert_eq!(result.series, 8);
        assert_eq!(panel.episode_hits().len(), 1);
        assert_eq!(result.episodes, 0);
    }

    #[tokio::test]
    async fn a_large_duplicated_list_needs_only_changed_or_uncached_episode_reads() {
        let (panel, sync, _dir) = setup().await;
        sqlx::query("WITH RECURSIVE seq(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM seq WHERE n<3990) \
            INSERT INTO series(series_id,name,last_modified,fetched_at) SELECT n,'Title','1000','old' FROM seq")
            .execute(&sync.pool).await.unwrap();
        sqlx::query(
            "INSERT INTO series_episodes(episode_id,series_id,season,episode_num) \
            SELECT CAST(series_id AS TEXT),series_id,1,1 FROM series WHERE series_id<>3990",
        )
        .execute(&sync.pool)
        .await
        .unwrap();
        let mut input = Vec::new();
        for id in 1..=3990 {
            let version = if id <= 10 { 2000 } else { 1000 };
            for _ in 0..2 {
                input.push(json!({"series_id":id,"name":"Title","last_modified":version}));
            }
            if id <= 10 || id == 3990 {
                panel.set(
                    &format!("get_series_info:{id}"),
                    json!({"episodes":{"1":[{"id":id,"episode_num":1}]}}),
                );
            }
        }
        panel.set("get_series", serde_json::Value::Array(input));
        let result = done(sync.sync_once().await.unwrap());
        assert_eq!((result.series, result.episodes), (3990, 11));
        assert_eq!(panel.episode_hits(), [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 3990]);
        assert_eq!(
            count(&sync.pool, "SELECT count(*) FROM series_episodes").await,
            3990
        );
    }

    #[tokio::test]
    async fn one_episode_read_per_changed_series_retries_failed_versions_without_losing_cache() {
        let (panel, sync, _dir) = setup().await;
        let now = Utc::now();
        let stamp = |minutes| now + chrono::TimeDelta::minutes(minutes);
        let list = |version| {
            json!([
                {"series_id":"30","name":"First","last_modified":version},
                {"series_id":30,"name":"Final","last_modified":version}
            ])
        };
        panel.set("get_series", list(1234));
        let first = done(sync.sync_at(stamp(0)).await.unwrap());
        assert_eq!((first.series, first.episodes), (1, 1));
        assert_eq!(panel.episode_hits(), [30]);
        assert_eq!(
            sqlx::query_scalar::<_, String>("SELECT name FROM series")
                .fetch_one(&sync.pool)
                .await
                .unwrap(),
            "Final"
        );
        done(sync.sync_at(stamp(1)).await.unwrap());
        assert_eq!(panel.episode_hits(), [30]);
        panel.set("get_series", list(9876));
        panel.next_status("get_series_info", 500);
        done(sync.sync_at(stamp(2)).await.unwrap());
        assert_eq!(panel.episode_hits(), [30, 30]);
        assert_eq!(
            count(&sync.pool, "SELECT COUNT(*) FROM series_episodes").await,
            1
        );
        done(sync.sync_at(stamp(3)).await.unwrap());
        done(sync.sync_at(stamp(4)).await.unwrap());
        assert_eq!(panel.episode_hits(), [30, 30, 30]);
        sqlx::query("DELETE FROM series_episodes")
            .execute(&sync.pool)
            .await
            .unwrap();
        done(sync.sync_at(stamp(5)).await.unwrap());
        assert_eq!(
            panel.episode_hits(),
            [30, 30, 30, 30],
            "missing episodes must be repaired"
        );
    }

    #[tokio::test]
    async fn episode_limit_halts_the_batch_but_preserves_titles_guide_and_retry_work() {
        for status in [429, 503] {
            let (panel, sync, _dir) = setup().await;
            let now = Utc::now();
            let list = |version| {
                json!([
                    {"series_id":30,"name":"one","last_modified":version},
                    {"series_id":31,"name":"two","last_modified":version}
                ])
            };
            panel.set("get_series", list(1234));
            panel.set(
                "get_series_info:31",
                json!({"episodes":{"1":[{"id":"201","episode_num":1}]}}),
            );
            done(sync.sync_at(now).await.unwrap());
            assert_eq!(panel.episode_hits().len(), 2);
            panel.set("get_series", list(9876));
            if status == 429 {
                panel.next_status("get_series_info", 429)
            } else {
                panel.set_retry_after("get_series_info:30")
            }
            let second = done(
                sync.sync_at(now + chrono::TimeDelta::minutes(1))
                    .await
                    .unwrap(),
            );
            assert_eq!((second.series, second.channels), (2, 1));
            assert_eq!(
                panel.episode_hits().len(),
                3,
                "requested more episodes after a limit"
            );
            assert_eq!(
                count(&sync.pool, "SELECT COUNT(*) FROM series_episodes").await,
                2
            );
            fixture(&panel);
            panel.set("get_series", list(9876));
            panel.set(
                "get_series_info:30",
                json!({"episodes":{"1":[{"id":"101","episode_num":1}]}}),
            );
            if status == 503 {
                done(
                    sync.sync_at(now + chrono::TimeDelta::minutes(2))
                        .await
                        .unwrap(),
                );
                assert_eq!(panel.episode_hits(), [30, 31, 30], "ignored Retry-After");
            }
            done(
                sync.sync_at(now + chrono::TimeDelta::hours(6))
                    .await
                    .unwrap(),
            );
            assert_eq!(panel.episode_hits(), [30, 31, 30, 30, 31]);
            assert!(panel.feed_hits().len() >= 3);
        }
    }

    #[tokio::test]
    async fn a_failed_series_info_skips_that_series_only() {
        let (panel, sync, _dir) = setup().await;
        panel.set_status("get_series_info", 500);
        let s = done(sync.sync_once().await.unwrap());
        assert_eq!((s.series, s.episodes), (1, 0));
    }

    #[tokio::test]
    async fn refresh_interrupts_idle_work_and_keeps_it_out_until_the_writer_releases() {
        let (_panel, sync, _dir) = setup().await;
        let mut background = Box::pin(sync.while_idle(std::future::pending::<()>()));
        tokio::select! {
            biased;
            _ = &mut background => panic!("idle work declined without a refresh"),
            _ = tokio::task::yield_now() => {}
        }
        let mut refresh = Box::pin(sync.sync_once());
        tokio::select! {
            biased;
            _ = &mut refresh => panic!("the panel has not yet supplied the catalog"),
            _ = &mut background => {}
        }
        assert_eq!(sync.while_idle(async { 1 }).await, None);
        drop(refresh);
        assert_eq!(sync.while_idle(async { 2 }).await, Some(2));
        done(sync.sync_once().await.unwrap());
        assert_eq!(sync.while_idle(async { 3 }).await, Some(3));
    }

    #[tokio::test]
    async fn overlapping_runs_return_busy() {
        let (_panel, sync, _dir) = setup().await;
        let (a, b) = tokio::join!(sync.sync_once(), sync.sync_once());
        let results = [a.unwrap(), b.unwrap()];
        assert_eq!(
            results
                .iter()
                .filter(|r| matches!(r, SyncResult::Busy { busy: true }))
                .count(),
            1
        );
        let winner = results.into_iter().find_map(|r| match r {
            SyncResult::Done(s) => Some(s),
            SyncResult::Busy { .. } => None,
        });
        assert_eq!(winner.unwrap().channels, 1, "the winner did real work");
        // The guard is released: the next run goes ahead.
        assert!(matches!(
            sync.sync_once().await.unwrap(),
            SyncResult::Done(_)
        ));
    }

    #[tokio::test]
    async fn missing_creds_record_an_error_state() {
        let dir = tempfile::tempdir().unwrap();
        let pool = crate::db::open(dir.path().join("iptv.db").to_str().unwrap())
            .await
            .unwrap();
        let sync = CatalogSync::new(pool, Arc::new(crate::config::test_config(&[])));
        assert_eq!(
            sync.sync_once().await.unwrap_err(),
            "xtream_credentials_missing"
        );
        let (value, _) = get_state(&sync.pool, "last_sync").await.unwrap().unwrap();
        assert_eq!(value, "error:xtream_credentials_missing");
    }

    /// The scenario in tests/fixtures/epg-sync-scenario.json (panel catalog,
    /// provider XMLTV, a plain and a gzipped external feed, two syncs) leaves
    /// epg_programs and epg_resolved_id exactly as the TS sync did
    /// (epg-goldens.json, written by the TS stack before S8 removed it).
    #[tokio::test]
    async fn a_full_mock_sync_matches_the_ts_goldens() {
        let golden = json_fixture("epg-goldens.json");
        let scenario = Scenario::start().await;
        let sync = &scenario.sync;
        for i in 0..scenario.steps() {
            let stats = done(scenario.run_step(i).await);
            let want = &golden["syncs"][i];
            assert_eq!(
                stats.epg as u64,
                want["epg"].as_u64().unwrap(),
                "sync {i} epg count"
            );
            for (sql, key) in [
                (
                    "SELECT json_group_array(json_object('channel_id', channel_id, 'start_utc', start_utc,
                       'stop_utc', stop_utc, 'title', title, 'description', description, 'derived', derived))
                     FROM (SELECT * FROM epg_programs ORDER BY channel_id, start_utc)",
                    "epg_programs",
                ),
                (
                    "SELECT json_group_array(json_object('stream_id', stream_id, 'epg_resolved_id', epg_resolved_id))
                     FROM (SELECT * FROM channels ORDER BY stream_id)",
                    "channels",
                ),
            ] {
                let text: String = sqlx::query_scalar(sql).fetch_one(&sync.pool).await.unwrap();
                let got: serde_json::Value = serde_json::from_str(&text).unwrap();
                assert_eq!(got, want[key], "sync {i} {key}");
            }
        }
    }
}
