//! Keep the full title catalog even when the provider throttles episode
//! metadata. The retry set commits with the titles, so a changed title can
//! never make an old episode list appear up to date after a failed fetch.

use super::{db_err, get_state, json};
use crate::xtream::{Client, EpisodeReply, EpisodeRow, SeriesRow};
use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::time::Duration;

pub(super) const KEY: &str = "episode_refresh";
const GAP: Duration = Duration::from_millis(125);

#[derive(Serialize, Deserialize, Default)]
struct Pending {
    ids: BTreeSet<i64>,
    retry_at: i64,
}

async fn pending(pool: &SqlitePool) -> Result<Pending, String> {
    let Some((value, _)) = get_state(pool, KEY).await.map_err(db_err)? else {
        return Ok(Pending::default());
    };
    serde_json::from_str(&value).map_err(|_| "invalid episode refresh state".to_owned())
}

/// A previous release could commit new title versions and then stop
/// before finishing the guide, with no record of which episode reads
/// had succeeded. Keep recently changed titles eligible at the next sync.
pub(super) async fn retain_unverified(
    pool: &SqlitePool,
    since: i64,
    stamp: &str,
) -> Result<(), String> {
    let mut work = pending(pool).await?;
    let changed: Vec<i64> = sqlx::query_scalar(
        "SELECT series_id FROM series WHERE CAST(last_modified AS INTEGER) >= ?",
    )
    .bind(since)
    .fetch_all(pool)
    .await
    .map_err(db_err)?;
    work.ids.extend(changed);
    super::put_state(pool, KEY, &json(&work), stamp)
        .await
        .map_err(db_err)
}

pub(super) async fn expand(
    pool: &SqlitePool,
    client: &Client,
    series: &mut Vec<SeriesRow>,
    now: impl Fn() -> i64,
) -> Result<(Vec<EpisodeRow>, String), String> {
    // Panels repeat titles under multiple categories. Keep the last row,
    // exactly as the SQLite upsert did, and look up each unique id once.
    let mut seen = HashSet::new();
    series.reverse();
    series.retain(|s| seen.insert(s.series_id));
    series.reverse();

    let cached: HashMap<i64, String> = sqlx::query_as(
        "SELECT series_id,last_modified FROM series s WHERE last_modified IS NOT NULL \
         AND EXISTS (SELECT 1 FROM series_episodes e WHERE e.series_id=s.series_id)",
    )
    .fetch_all(pool)
    .await
    .map_err(db_err)?
    .into_iter()
    .collect();
    let mut work = pending(pool).await?;
    work.ids.retain(|id| seen.contains(id));
    for s in series.iter() {
        let version = s
            .last_modified
            .as_ref()
            .filter(|v| v.parse::<i64>().is_ok_and(|n| n > 0));
        if version.is_none() || cached.get(&s.series_id) != version {
            work.ids.insert(s.series_id);
        }
    }
    let mut rows = Vec::new();
    let mut requested = 0;
    if now() >= work.retry_at {
        work.retry_at = 0;
        for s in series.iter() {
            let id = s.series_id;
            if !work.ids.contains(&id) {
                continue;
            }
            // Only one request in flight. A 429 cannot race more workers
            // into the remaining queue, even on a very large first sync.
            if requested > 0 {
                tokio::time::sleep(GAP).await;
            }
            requested += 1;
            match client.episode_list(id, now()).await {
                Ok(EpisodeReply::Rows(eps)) if !eps.is_empty() => {
                    rows.extend(eps);
                    work.ids.remove(&id);
                }
                Ok(EpisodeReply::Pause { reason, until }) => {
                    work.retry_at = until;
                    tracing::warn!(
                        %reason,
                        remaining = work.ids.len(),
                        "episode lookups paused"
                    );
                    break;
                }
                // Preserve the existing rows and retry this id next sync.
                Ok(EpisodeReply::Rows(_)) | Err(_) => {}
            }
        }
    }
    tracing::info!(
        titles = series.len(),
        requested,
        remaining = work.ids.len(),
        "episode metadata refresh"
    );
    Ok((rows, json(&work)))
}
