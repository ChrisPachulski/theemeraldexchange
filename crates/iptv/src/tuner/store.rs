//! `tuner_devices` and `tuner_lineup`, and the projection of the enabled
//! lineup into `channels`. Every statement here is scoped to tuner rows
//! (`source = 'tuner'`, a device's id block, the reserved category id), so
//! nothing the Xtream sync owns is ever written.

use std::collections::{BTreeMap, HashMap, HashSet};

use emerald_fetch::Url;
use serde::Serialize;
use sqlx::{Sqlite, SqlitePool, Transaction};

use super::carrier::{self, Number};
use super::device::{Discovered, LineupEntry};
use super::{
    ANTENNA_CATEGORY_ID, ANTENNA_CATEGORY_NAME, MAX_SLOT, TUNER_ID_BASE, TunerChannel, TunerError,
    channel_id, device_range,
};
use crate::egress::authority as authority_of;

#[derive(Clone, Debug, Serialize, sqlx::FromRow)]
#[serde(rename_all = "camelCase")]
pub struct DeviceRow {
    pub device_id: String,
    #[serde(skip)]
    pub slot: i64,
    pub base_url: String,
    #[serde(skip)]
    pub lineup_url: String,
    /// `host:port` the lineup's stream URLs live on (port 5004 on a real device).
    pub stream_authority: Option<String>,
    pub tuner_count: i64,
    pub name: Option<String>,
    pub model: Option<String>,
    pub firmware: Option<String>,
    /// 'configured' (HDHOMERUN_HOSTS), 'discovered' (UDP) or 'manual' (the API).
    pub origin: String,
    /// Lineup entries left out because they are content-protected.
    pub skipped_protected: i64,
    /// Lineup entries left out because they could not be used (no guide
    /// number this service can number, or a stream URL off the device).
    pub skipped_invalid: i64,
    pub last_seen: String,
    pub last_lineup_at: Option<String>,
    /// Lineup channels stored (enabled or not).
    pub channels: i64,
    /// Of those, the ones listed in the guide.
    pub enabled_channels: i64,
}

const DEVICE_COLS: &str = "d.device_id, d.slot, d.base_url, d.lineup_url, d.stream_authority, \
     d.tuner_count, d.name, d.model, d.firmware, d.origin, d.skipped_protected, d.skipped_invalid, \
     d.last_seen, d.last_lineup_at, \
     (SELECT COUNT(*) FROM tuner_lineup l WHERE l.device_id = d.device_id) AS channels, \
     (SELECT COUNT(*) FROM tuner_lineup l WHERE l.device_id = d.device_id AND l.enabled = 1) AS enabled_channels";

pub async fn devices(db: &SqlitePool) -> Result<Vec<DeviceRow>, sqlx::Error> {
    sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {DEVICE_COLS} FROM tuner_devices d ORDER BY d.slot"
    )))
    .fetch_all(db)
    .await
}

pub async fn device(db: &SqlitePool, device_id: &str) -> Result<Option<DeviceRow>, sqlx::Error> {
    sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {DEVICE_COLS} FROM tuner_devices d WHERE d.device_id = ?"
    )))
    .bind(device_id)
    .fetch_optional(db)
    .await
}

/// Record a device that just answered. A new one takes the next slot; a known
/// one keeps its slot (and so its channel ids) whatever address it now has.
/// A rediscovery never downgrades how the device was added.
pub async fn upsert_device(
    db: &SqlitePool,
    d: &Discovered,
    origin: &str,
    now: &str,
) -> Result<DeviceRow, TunerError> {
    // It reads, then writes. Begun as a reader it cannot wait for another
    // writer: once that one commits, SQLite refuses the write at once
    // ("database is locked"), whatever the busy timeout says.
    let mut tx = db.begin_with("BEGIN IMMEDIATE").await?;
    let known: Option<(i64, String)> =
        sqlx::query_as("SELECT slot, base_url FROM tuner_devices WHERE device_id = ?")
            .bind(&d.device_id)
            .fetch_optional(&mut *tx)
            .await?;
    match known {
        Some((_, old_base)) => {
            sqlx::query(
                "UPDATE tuner_devices SET base_url = ?2, lineup_url = ?3, tuner_count = ?4, \
                 name = ?5, model = ?6, firmware = ?7, last_seen = ?8, \
                 origin = CASE WHEN ?9 = 'discovered' THEN origin ELSE ?9 END, \
                 stream_authority = CASE WHEN ?10 THEN stream_authority ELSE NULL END \
                 WHERE device_id = ?1",
            )
            .bind(&d.device_id)
            .bind(&d.base_url)
            .bind(&d.lineup_url)
            .bind(d.tuner_count)
            .bind(&d.name)
            .bind(&d.model)
            .bind(&d.firmware)
            .bind(now)
            .bind(origin)
            // The device moved: its old stream URLs are not trusted until
            // the next lineup import rewrites them.
            .bind(old_base == d.base_url)
            .execute(&mut *tx)
            .await?;
        }
        None => {
            if origin == "discovered" {
                let n: i64 = sqlx::query_scalar(
                    "SELECT COUNT(*) FROM tuner_devices WHERE origin = 'discovered'",
                )
                .fetch_one(&mut *tx)
                .await?;
                if n >= MAX_DISCOVERED {
                    return Err(TunerError::TooMany);
                }
            }
            // Its own slot again, or one nobody ever had: a slot is part of
            // every channel id, which favourites and recordings keep.
            let slot: i64 = sqlx::query_scalar(
                "SELECT COALESCE((SELECT slot FROM tuner_removed WHERE device_id = ?1), \
                 (SELECT COALESCE(MAX(slot), 0) + 1 FROM \
                  (SELECT slot FROM tuner_devices UNION ALL SELECT slot FROM tuner_removed)))",
            )
            .bind(&d.device_id)
            .fetch_one(&mut *tx)
            .await?;
            sqlx::query("DELETE FROM tuner_removed WHERE device_id = ?")
                .bind(&d.device_id)
                .execute(&mut *tx)
                .await?;
            if slot > MAX_SLOT {
                return Err(TunerError::Db("no free tuner device slot".into()));
            }
            sqlx::query(
                "INSERT INTO tuner_devices (device_id, slot, base_url, lineup_url, tuner_count, \
                 name, model, firmware, origin, last_seen) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(&d.device_id)
            .bind(slot)
            .bind(&d.base_url)
            .bind(&d.lineup_url)
            .bind(d.tuner_count)
            .bind(&d.name)
            .bind(&d.model)
            .bind(&d.firmware)
            .bind(origin)
            .bind(now)
            .execute(&mut *tx)
            .await?;
        }
    }
    tx.commit().await?;
    device(db, &d.device_id)
        .await?
        .ok_or(TunerError::UnknownDevice)
}

/// Devices found on the network by themselves, at most. Anything can answer a
/// broadcast; a household has one or two.
pub const MAX_DISCOVERED: i64 = 8;

/// Forget a device and its channels. It is not taken up again by itself, only
/// when somebody names it. False when there is no such device.
pub async fn remove(db: &SqlitePool, device_id: &str, now: &str) -> Result<bool, sqlx::Error> {
    let mut tx = db.begin().await?;
    let slot: Option<i64> =
        sqlx::query_scalar("DELETE FROM tuner_devices WHERE device_id = ? RETURNING slot")
            .bind(device_id)
            .fetch_optional(&mut *tx)
            .await?;
    let Some(slot) = slot else {
        return Ok(false);
    };
    sqlx::query(
        "INSERT OR REPLACE INTO tuner_removed (device_id, slot, removed_at) VALUES (?, ?, ?)",
    )
    .bind(device_id)
    .bind(slot)
    .bind(now)
    .execute(&mut *tx)
    .await?;
    // The lineup went with the device (its foreign key); the guide's rows did not.
    let (lo, hi) = device_range(slot);
    for sql in [
        "DELETE FROM channels WHERE source = 'tuner' AND stream_id >= ? AND stream_id < ?",
        "DELETE FROM tuner_epg WHERE stream_id >= ? AND stream_id < ?",
    ] {
        sqlx::query(sql).bind(lo).bind(hi).execute(&mut *tx).await?;
    }
    drop_empty_category(&mut tx).await?;
    tx.commit().await?;
    Ok(true)
}

/// An admin removed this device.
pub async fn is_removed(db: &SqlitePool, device_id: &str) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM tuner_removed WHERE device_id = ?)")
        .bind(device_id)
        .fetch_one(db)
        .await
}

/// (device, channel) -> stream URL now, for the hubs that have to dial again.
pub async fn addresses(db: &SqlitePool) -> Result<HashMap<(String, i64), String>, sqlx::Error> {
    let rows: Vec<(String, i64, String, String)> = sqlx::query_as(
        "SELECT l.device_id, l.stream_id, l.url, d.stream_authority \
         FROM tuner_lineup l JOIN tuner_devices d ON d.device_id = l.device_id \
         WHERE l.enabled = 1 AND d.stream_authority IS NOT NULL",
    )
    .fetch_all(db)
    .await?;
    let on_device = |url: &str, authority: &str| {
        Url::parse(url).is_ok_and(|u| u.scheme() == "http" && authority_of(&u) == authority)
    };
    Ok(rows
        .into_iter()
        .filter(|(_, _, url, authority)| on_device(url, authority))
        .map(|(device, id, url, _)| ((device, id), url))
        .collect())
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportStats {
    /// Unprotected entries stored this pass.
    pub imported: usize,
    /// Entries with DRM set: counted, never stored.
    pub skipped_protected: usize,
    pub skipped_invalid: usize,
    /// Channels the device no longer lists.
    pub removed: usize,
}

/// Store one fetched lineup. Protected entries are dropped before anything is
/// written (their numbers are kept, to stay away from them), and a channel that
/// has become protected goes whatever `prune` says. `prune` removes channels
/// the lineup no longer has (off while the device may be scanning, and never on
/// an empty lineup: a device that briefly answers `[]` must not cost the
/// household its channels and favourites). One that was switched off is kept,
/// out of the guide as it was: it must not come back switched on because it was
/// missing once.
pub async fn import_lineup(
    db: &SqlitePool,
    dev: &DeviceRow,
    entries: &[LineupEntry],
    prune: bool,
    now: &str,
) -> Result<ImportStats, TunerError> {
    let base_host = Url::parse(&dev.base_url)
        .ok()
        .and_then(|u| u.host_str().map(String::from))
        .ok_or(TunerError::UnknownDevice)?;
    let mut stats = ImportStats::default();
    let mut stream_authority: Option<String> = None;
    let mut tx = db.begin().await?;
    if prune {
        sqlx::query("DELETE FROM tuner_protected WHERE device_id = ?")
            .bind(&dev.device_id)
            .execute(&mut *tx)
            .await?;
    }
    for e in entries {
        if e.protected() {
            sqlx::query(
                "INSERT OR IGNORE INTO tuner_protected (device_id, guide_number) VALUES (?, ?)",
            )
            .bind(&dev.device_id)
            .bind(e.guide_number.trim())
            .execute(&mut *tx)
            .await?;
            stats.skipped_protected += 1;
            sqlx::query(
                "DELETE FROM tuner_lineup WHERE device_id = ?1 AND (guide_number = ?2 OR stream_id = ?3)",
            )
            .bind(&dev.device_id)
            .bind(e.guide_number.trim())
            .bind(channel_id(dev.slot, e.guide_number.trim()))
            .execute(&mut *tx)
            .await?;
            continue;
        }
        let guide_number = e.guide_number.trim();
        // The stream has to be plain http on the device that listed it, and
        // every channel of a device on one stream authority.
        let url = e
            .url
            .as_deref()
            .and_then(|u| Url::parse(u.trim()).ok())
            .filter(|u| u.scheme() == "http" && u.host_str() == Some(base_host.as_str()))
            .filter(|u| {
                let a = authority_of(u);
                *stream_authority.get_or_insert(a.clone()) == a
            });
        let (Some(id), Some(url)) = (channel_id(dev.slot, guide_number), url) else {
            stats.skipped_invalid += 1;
            continue;
        };
        let name = e
            .guide_name
            .as_deref()
            .map(str::trim)
            .filter(|n| !n.is_empty())
            .unwrap_or(guide_number);
        let codec = |c: &Option<String>| {
            c.as_deref()
                .map(|c| c.trim().to_ascii_uppercase())
                .filter(|c| !c.is_empty() && c.len() <= 16)
        };
        sqlx::query(
            "INSERT INTO tuner_lineup (stream_id, device_id, guide_number, name, url, video_codec, \
             audio_codec, hd, atsc3, fetched_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?) \
             ON CONFLICT(stream_id) DO UPDATE SET guide_number = excluded.guide_number, \
             name = excluded.name, url = excluded.url, video_codec = excluded.video_codec, \
             audio_codec = excluded.audio_codec, hd = excluded.hd, atsc3 = excluded.atsc3, \
             fetched_at = excluded.fetched_at",
        )
        .bind(id)
        .bind(&dev.device_id)
        .bind(guide_number)
        .bind(name)
        .bind(url.as_str())
        .bind(codec(&e.video_codec))
        .bind(codec(&e.audio_codec))
        .bind(e.hd())
        .bind(e.atsc3())
        .bind(now)
        .execute(&mut *tx)
        .await?;
        stats.imported += 1;
    }
    if prune && stats.imported > 0 {
        stats.removed = sqlx::query(
            "DELETE FROM tuner_lineup WHERE device_id = ? AND fetched_at != ? AND enabled = 1",
        )
        .bind(&dev.device_id)
        .bind(now)
        .execute(&mut *tx)
        .await?
        .rows_affected() as usize;
    }
    sqlx::query(
        "UPDATE tuner_devices SET skipped_protected = ?2, skipped_invalid = ?3, last_lineup_at = ?4, \
         stream_authority = COALESCE(?5, stream_authority) WHERE device_id = ?1",
    )
    .bind(&dev.device_id)
    .bind(stats.skipped_protected as i64)
    .bind(stats.skipped_invalid as i64)
    .bind(now)
    .bind(&stream_authority)
    .execute(&mut *tx)
    .await?;
    project(&mut tx, dev, now).await?;
    tx.commit().await?;
    Ok(stats)
}

/// Make `channels` hold exactly this device's enabled lineup. A channel that
/// stays keeps its row (and whatever guide mapping or icon it gained).
async fn project(
    tx: &mut Transaction<'_, Sqlite>,
    dev: &DeviceRow,
    now: &str,
) -> Result<(), sqlx::Error> {
    let (lo, hi) = device_range(dev.slot);
    sqlx::query(
        "INSERT INTO categories (category_id, kind, name, parent_id) VALUES (?, 'live', ?, 0) \
         ON CONFLICT(kind, category_id) DO UPDATE SET name = excluded.name",
    )
    .bind(ANTENNA_CATEGORY_ID)
    .bind(ANTENNA_CATEGORY_NAME)
    .execute(&mut **tx)
    .await?;
    sqlx::query(
        "INSERT INTO channels (stream_id, num, name, category_id, is_adult, tv_archive, fetched_at, \
           source, guide_number, video_codec, audio_codec) \
         SELECT l.stream_id, l.stream_id - ?1, l.name, ?2, 0, 0, ?3, 'tuner', l.guide_number, \
           l.video_codec, l.audio_codec \
         FROM tuner_lineup l WHERE l.device_id = ?4 AND l.enabled = 1 \
         ON CONFLICT(stream_id) DO UPDATE SET num = excluded.num, name = excluded.name, \
           category_id = excluded.category_id, fetched_at = excluded.fetched_at, \
           guide_number = excluded.guide_number, video_codec = excluded.video_codec, \
           audio_codec = excluded.audio_codec \
         WHERE channels.source = 'tuner'",
    )
    .bind(lo)
    .bind(ANTENNA_CATEGORY_ID)
    .bind(now)
    .bind(&dev.device_id)
    .execute(&mut **tx)
    .await?;
    sqlx::query(
        "DELETE FROM channels WHERE source = 'tuner' AND stream_id >= ?1 AND stream_id < ?2 \
         AND stream_id NOT IN (SELECT stream_id FROM tuner_lineup WHERE device_id = ?3 AND enabled = 1)",
    )
    .bind(lo)
    .bind(hi)
    .bind(&dev.device_id)
    .execute(&mut **tx)
    .await?;
    drop_empty_category(tx).await
}

/// No antenna channel left: no empty category in the guide picker.
async fn drop_empty_category(tx: &mut Transaction<'_, Sqlite>) -> Result<(), sqlx::Error> {
    sqlx::query(
        "DELETE FROM categories WHERE kind = 'live' AND category_id = ? \
         AND NOT EXISTS (SELECT 1 FROM channels WHERE source = 'tuner')",
    )
    .bind(ANTENNA_CATEGORY_ID)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// One lineup channel as the admin UI lists it.
#[derive(Clone, Debug, Serialize, sqlx::FromRow)]
#[serde(rename_all = "camelCase")]
pub struct LineupRow {
    pub stream_id: i64,
    pub guide_number: String,
    pub name: String,
    pub video_codec: Option<String>,
    pub audio_codec: Option<String>,
    pub hd: bool,
    pub atsc3: bool,
    pub enabled: bool,
}

pub async fn lineup(db: &SqlitePool, device_id: &str) -> Result<Vec<LineupRow>, sqlx::Error> {
    sqlx::query_as(
        "SELECT stream_id, guide_number, name, video_codec, audio_codec, hd, atsc3, enabled \
         FROM tuner_lineup WHERE device_id = ? ORDER BY stream_id",
    )
    .bind(device_id)
    .fetch_all(db)
    .await
}

#[derive(sqlx::FromRow)]
struct ChannelRow {
    stream_id: i64,
    device_id: String,
    guide_number: String,
    name: String,
    url: String,
    video_codec: Option<String>,
    audio_codec: Option<String>,
    hd: bool,
    atsc3: bool,
    stream_authority: Option<String>,
}

/// The enabled lineup row for `stream_id` and its device's stream authority.
pub async fn channel(
    db: &SqlitePool,
    stream_id: i64,
) -> Result<Option<(TunerChannel, Option<String>)>, sqlx::Error> {
    let row: Option<ChannelRow> = sqlx::query_as(
        "SELECT l.stream_id, l.device_id, l.guide_number, l.name, l.url, l.video_codec, \
         l.audio_codec, l.hd, l.atsc3, d.stream_authority \
         FROM tuner_lineup l JOIN tuner_devices d ON d.device_id = l.device_id \
         WHERE l.stream_id = ? AND l.enabled = 1",
    )
    .bind(stream_id)
    .fetch_optional(db)
    .await?;
    Ok(row.map(|r| {
        (
            TunerChannel {
                stream_id: r.stream_id,
                device_id: r.device_id,
                guide_number: r.guide_number,
                name: r.name,
                url: r.url,
                video_codec: r.video_codec,
                audio_codec: r.audio_codec,
                hd: r.hd,
                atsc3: r.atsc3,
            },
            r.stream_authority,
        )
    }))
}

/// `stream_id` (when it is an enabled channel), then the enabled channels with
/// the same guide number on other devices, by device slot.
pub async fn same_guide_number(db: &SqlitePool, stream_id: i64) -> Result<Vec<i64>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT o.stream_id FROM tuner_lineup me \
         JOIN tuner_lineup o ON o.guide_number = me.guide_number AND o.enabled = 1 \
         WHERE me.stream_id = ? AND me.enabled = 1 AND me.stream_id >= ? \
         ORDER BY o.stream_id != me.stream_id, o.stream_id",
    )
    .bind(stream_id)
    .bind(TUNER_ID_BASE)
    .fetch_all(db)
    .await
}

/// Flip one channel and re-project its device; false when the device has no
/// such channel.
pub async fn set_enabled(
    db: &SqlitePool,
    device_id: &str,
    stream_id: i64,
    enabled: bool,
    now: &str,
) -> Result<bool, TunerError> {
    let Some(dev) = device(db, device_id).await? else {
        return Err(TunerError::UnknownDevice);
    };
    let mut tx = db.begin().await?;
    let hit =
        sqlx::query("UPDATE tuner_lineup SET enabled = ? WHERE stream_id = ? AND device_id = ?")
            .bind(enabled)
            .bind(stream_id)
            .bind(device_id)
            .execute(&mut *tx)
            .await?
            .rows_affected();
    if hit == 0 {
        return Ok(false);
    }
    project(&mut tx, &dev, now).await?;
    tx.commit().await?;
    Ok(true)
}

// ---- whole frequencies (tuner/carrier.rs) ----------------------------------------

/// Numbers of the lineup's protected entries.
pub async fn protected(db: &SqlitePool, device_id: &str) -> Result<HashSet<Number>, sqlx::Error> {
    let all: Vec<String> =
        sqlx::query_scalar("SELECT guide_number FROM tuner_protected WHERE device_id = ?")
            .bind(device_id)
            .fetch_all(db)
            .await?;
    Ok(all.iter().filter_map(|n| carrier::number(n)).collect())
}

/// Channel -> (frequency, programme) of the frequencies that can be tuned whole.
pub async fn whole_channels(
    db: &SqlitePool,
    device_id: &str,
) -> Result<HashMap<i64, (i64, u16)>, sqlx::Error> {
    let rows: Vec<(i64, i64, i64)> = sqlx::query_as(
        "SELECT p.stream_id, p.frequency, p.programme FROM tuner_programmes p \
         JOIN tuner_lineup l ON l.stream_id = p.stream_id AND l.device_id = p.device_id \
         JOIN tuner_frequencies f ON f.device_id = p.device_id AND f.frequency = p.frequency \
         WHERE p.device_id = ? AND f.state = 'whole' AND p.programme IS NOT NULL",
    )
    .bind(device_id)
    .fetch_all(db)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(id, f, p)| (id, (f, p as u16)))
        .collect())
}

/// `channel` was found on `frequency`.
pub async fn place(
    db: &SqlitePool,
    device_id: &str,
    channel: i64,
    frequency: i64,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO tuner_programmes (stream_id, device_id, frequency, programme) \
         VALUES (?1, ?2, ?3, NULL) ON CONFLICT(stream_id) DO UPDATE SET \
         programme = CASE WHEN frequency = excluded.frequency THEN programme END, \
         frequency = excluded.frequency",
    )
    .bind(channel)
    .bind(device_id)
    .bind(frequency)
    .execute(db)
    .await?;
    Ok(())
}

/// Enabled channels whose frequency is not known.
pub async fn unplaced(db: &SqlitePool, device_id: &str) -> Result<Vec<i64>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT stream_id FROM tuner_lineup WHERE device_id = ? AND enabled = 1 AND atsc3 = 0 \
         AND stream_id NOT IN (SELECT stream_id FROM tuner_programmes) ORDER BY stream_id",
    )
    .bind(device_id)
    .fetch_all(db)
    .await
}

/// A frequency nobody has looked at yet, with the station (major) numbers of
/// the channels known to be on it.
pub async fn untested(
    db: &SqlitePool,
    device_id: &str,
) -> Result<Option<(i64, HashSet<u16>)>, sqlx::Error> {
    let rows: Vec<(i64, String)> = sqlx::query_as(
        "SELECT p.frequency, l.guide_number FROM tuner_programmes p \
         JOIN tuner_lineup l ON l.stream_id = p.stream_id \
         WHERE p.device_id = ?1 AND p.frequency NOT IN \
           (SELECT frequency FROM tuner_frequencies WHERE device_id = ?1) ORDER BY p.frequency",
    )
    .bind(device_id)
    .fetch_all(db)
    .await?;
    let Some(first) = rows.first().map(|r| r.0) else {
        return Ok(None);
    };
    let majors = rows
        .iter()
        .filter(|r| r.0 == first)
        .filter_map(|r| Some(carrier::number(&r.1)?.0))
        .collect();
    Ok(Some((first, majors)))
}

/// What a test of a frequency, or its use, came to. "Protected" is final: it
/// is never overwritten.
pub async fn tested(
    db: &SqlitePool,
    device_id: &str,
    frequency: i64,
    result: Result<&BTreeMap<Number, u16>, &str>,
) -> Result<(), sqlx::Error> {
    let mut tx = db.begin().await?;
    sqlx::query(
        "INSERT INTO tuner_frequencies (device_id, frequency, state, checked_at) \
         VALUES (?, ?, ?, ?) ON CONFLICT(device_id, frequency) DO UPDATE SET \
         state = excluded.state, checked_at = excluded.checked_at \
         WHERE tuner_frequencies.state != 'protected'",
    )
    .bind(device_id)
    .bind(frequency)
    .bind(result.err().unwrap_or("whole"))
    .bind(super::now_iso())
    .execute(&mut *tx)
    .await?;
    if let Ok(found) = result {
        let lineup: Vec<(i64, String)> =
            sqlx::query_as("SELECT stream_id, guide_number FROM tuner_lineup WHERE device_id = ?")
                .bind(device_id)
                .fetch_all(&mut *tx)
                .await?;
        for (id, guide) in lineup {
            let Some(programme) = carrier::number(&guide).and_then(|n| found.get(&n)) else {
                continue;
            };
            sqlx::query(
                "INSERT INTO tuner_programmes (stream_id, device_id, frequency, programme) \
                 VALUES (?, ?, ?, ?) ON CONFLICT(stream_id) DO UPDATE SET \
                 frequency = excluded.frequency, programme = excluded.programme",
            )
            .bind(id)
            .bind(device_id)
            .bind(frequency)
            .bind(*programme as i64)
            .execute(&mut *tx)
            .await?;
        }
    }
    tx.commit().await
}

/// After a scan: look again, except at what is protected.
pub async fn forget_frequencies(db: &SqlitePool, device_id: &str) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM tuner_programmes WHERE device_id = ?")
        .bind(device_id)
        .execute(db)
        .await?;
    sqlx::query("DELETE FROM tuner_frequencies WHERE device_id = ? AND state != 'protected'")
        .bind(device_id)
        .execute(db)
        .await?;
    Ok(())
}
