//! The broadcast's own guide (ATSC PSIP, parsed by `psip`) as the fallback
//! for antenna channels no XMLTV feed could be matched to.
//!
//! For each tuner device, one channel per major number that still has an
//! unplaced channel is tuned for a short while (a transport stream's tables
//! describe every sub-channel on it, and sub-channels of one major share a
//! transport stream), its PSIP is read and the events are stored under the
//! guide id `psip:<stream id>` for the channels with nothing better. A
//! channel that later gets an XMLTV match or a manual id moves to that.
//!
//! The capture is a *background* use of a tuner: a viewer, a recording or a
//! channel held warm takes it at once. A capture that lost its tuner, or got
//! none, is tried again after [`AGAIN`].
//!
//! Unverified on hardware: whether a real tuner's `/auto/v` stream carries
//! the PSIP PIDs at all is not known (see `psip`). If it does not, every
//! capture here ends with no tables and nothing is stored or changed.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use sqlx::SqlitePool;

use crate::psip::{Guide, Psip, Tables};
use crate::streams::Streams;
use crate::tuner::Purpose;
use crate::tuner::hub::{Event, Join};
use crate::xtream::iso;

/// How it was matched, in `tuner_epg.matched_by`.
pub const BY_PSIP: &str = "psip";
/// EIT-0 repeats every half second, EIT-1 every three, EIT-2 and EIT-3 up to
/// once a minute: long enough for the next six hours, usually twelve.
const CAPTURE: Duration = Duration::from_secs(25);
/// Keep reading this long after the first usable guide, for the later EITs.
const AFTER_FIRST: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 8 });
/// With no PSIP packet at all by then, the stream does not carry it.
const GIVE_UP_WITHOUT_PSIP: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 6 });
const EVERY: Duration = Duration::from_secs(3 * 3600);
const FIRST: Duration = Duration::from_secs(120);
/// After a pass that did not get to every channel for want of a tuner.
const AGAIN: Duration = Duration::from_secs(5 * 60);
/// Why a capture did not happen or did not finish.
const BUSY: &str = "tuner_busy";

/// The guide id a channel's PSIP programmes are stored under.
pub fn epg_id(stream_id: i64) -> String {
    format!("psip:{stream_id}")
}

/// Read PSIP off one tuner channel for up to `max`. `Err` when the tuner
/// could not be had, was needed for something else, or was not dialed; an `Ok`
/// guide may be empty.
pub async fn capture(
    streams: &Streams,
    pool: &SqlitePool,
    stream_id: i64,
    max: Duration,
) -> Result<Guide, String> {
    let ch = streams
        .tuners
        .channel(pool, stream_id)
        .await
        .map_err(|e| format!("{e:?}"))?
        .ok_or("unknown channel")?;
    let holder = format!("psip:{}", ch.device_id);
    let _lease = streams
        .tuners
        .leases
        .join(&ch.device_id, ch.stream_id, Purpose::Background, &holder)
        .map_err(|_| BUSY.to_string())?;
    let gave_way = || streams.tuners.leases.lease_of(&holder).is_none();
    // Every byte in turn, like a recording: tables have no pictures to skip to.
    let hub = streams.tuners.hubs.open(&ch);
    let mut reader = hub.reader(Join::Oldest, true);
    let mut psip = Psip::new(Tables::default());
    let started = tokio::time::Instant::now();
    let mut deadline = started + max;
    let mut complete = false;
    loop {
        let chunk = tokio::select! {
            ev = tokio::time::timeout_at(deadline, reader.next()) => match ev {
                Ok(Some(Event::Data(d))) => d.bytes,
                Ok(Some(_)) => continue,
                _ => break,
            },
            // A device that refuses says so without sending anything.
            () = hub.stirred(Duration::from_millis(250)), if !reader.started() => {
                if let Some(why) = hub.refusal() {
                    return Err(format!("tuner refused: {why:?}"));
                }
                continue;
            }
        };
        psip.push(&chunk);
        // Somebody needs the tuner: let go at once.
        if gave_way() {
            break;
        }
        if psip.packets == 0 && started.elapsed() >= GIVE_UP_WITHOUT_PSIP.min(max) {
            break;
        }
        if !complete && psip.has_guide() {
            complete = true;
            deadline = deadline.min(tokio::time::Instant::now() + AFTER_FIRST);
        }
    }
    // What was read so far is only of use when it is a whole guide.
    if gave_way() && !complete {
        return Err(BUSY.into());
    }
    Ok(psip.guide())
}

/// Store a capture's programmes for the channels of `device_id` that have no
/// XMLTV match and no manual id. Returns `(channels, programmes)` stored.
pub async fn store(
    pool: &SqlitePool,
    device_id: &str,
    guide: &Guide,
    now: DateTime<Utc>,
) -> sqlx::Result<(usize, usize)> {
    let on_device: Vec<(i64, String)> = sqlx::query_as(
        "SELECT stream_id, guide_number FROM tuner_lineup WHERE device_id = ? AND enabled = 1",
    )
    .bind(device_id)
    .fetch_all(pool)
    .await?;
    let state: HashMap<i64, crate::tuner_epg::TunerGuide> = crate::tuner_epg::channels(pool)
        .await?
        .into_iter()
        .map(|g| (g.stream_id, g))
        .collect();
    let mut by_number: BTreeMap<(u16, u16), Vec<&crate::psip::Programme>> = BTreeMap::new();
    for p in &guide.programmes {
        by_number.entry((p.major, p.minor)).or_default().push(p);
    }
    let (mut channels, mut programmes) = (0, 0);
    for (stream_id, number) in on_device {
        let Some(g) = state.get(&stream_id) else {
            continue;
        };
        // Only where there is nothing better: no id at all, or PSIP's own.
        let ours = g.manual_epg_id.is_none()
            && (g.matched_epg_id.is_none() || g.matched_by.as_deref() == Some(BY_PSIP));
        let key = number
            .split_once('.')
            .and_then(|(a, b)| Some((a.parse().ok()?, b.parse().ok()?)));
        let Some(list) = key.and_then(|k| by_number.get(&k)).filter(|_| ours) else {
            continue;
        };
        // Events still to come (or on now).
        let list: Vec<&&crate::psip::Programme> =
            list.iter().filter(|p| p.stop > now.timestamp()).collect();
        let Some(first) = list.iter().map(|p| p.start).min() else {
            continue;
        };
        let id = epg_id(stream_id);
        let t = |secs: i64| iso(DateTime::from_timestamp(secs, 0).unwrap_or_default());
        let mut tx = pool.begin().await?;
        // The same replacement rule as a feed: this channel's schedule from
        // the first delivered start on.
        sqlx::query("DELETE FROM epg_programs WHERE channel_id = ? AND stop_utc > ?")
            .bind(&id)
            .bind(t(first))
            .execute(&mut *tx)
            .await?;
        for p in &list {
            sqlx::query(
                "INSERT OR REPLACE INTO epg_programs (channel_id, start_utc, stop_utc, title, description)
                 VALUES (?, ?, ?, ?, ?)",
            )
            .bind(&id)
            .bind(t(p.start))
            .bind(t(p.stop))
            .bind(&p.title)
            .bind(&p.description)
            .execute(&mut *tx)
            .await?;
            programmes += 1;
        }
        tx.commit().await?;
        crate::tuner_epg::set_match(pool, stream_id, &id, BY_PSIP, &iso(now)).await?;
        channels += 1;
    }
    if channels > 0 {
        crate::epg::bump_generation();
    }
    Ok((channels, programmes))
}

/// One pass: for every device, read PSIP for the majors that still have a
/// channel without an XMLTV guide, and store it. Returns `(channels,
/// programmes)` stored; a busy or silent tuner is skipped, not an error.
pub async fn refresh(streams: &Streams, pool: &SqlitePool) -> sqlx::Result<(usize, usize)> {
    let pass = pass(streams, pool, None).await?;
    Ok((pass.channels, pass.programmes))
}

#[derive(Default)]
struct Pass {
    channels: usize,
    programmes: usize,
    /// Channels there was no tuner for.
    left: Vec<i64>,
}

/// `only`: what an earlier pass left. None: everything that needs a guide.
async fn pass(streams: &Streams, pool: &SqlitePool, only: Option<&[i64]>) -> sqlx::Result<Pass> {
    let state = crate::tuner_epg::channels(pool).await?;
    let needs = |id: i64| {
        state.iter().any(|g| {
            g.stream_id == id
                && g.manual_epg_id.is_none()
                && (g.matched_epg_id.is_none() || g.matched_by.as_deref() == Some(BY_PSIP))
        })
    };
    let lineup: Vec<(String, i64, String)> = sqlx::query_as(
        "SELECT device_id, stream_id, guide_number FROM tuner_lineup WHERE enabled = 1
          ORDER BY device_id, stream_id",
    )
    .fetch_all(pool)
    .await?;
    // (device, major) -> the channel to tune for it.
    let mut tune: BTreeMap<(String, String), i64> = BTreeMap::new();
    for (device, stream_id, number) in &lineup {
        if needs(*stream_id) {
            let major = number.split('.').next().unwrap_or("").to_string();
            tune.entry((device.clone(), major)).or_insert(*stream_id);
        }
    }
    let mut out = Pass::default();
    for ((device, _), stream_id) in tune {
        if only.is_some_and(|o| !o.contains(&stream_id)) {
            continue;
        }
        match capture(streams, pool, stream_id, CAPTURE).await {
            Ok(guide) => {
                let (c, p) = store(pool, &device, &guide, Utc::now()).await?;
                tracing::info!(
                    device,
                    stream_id,
                    psip_channels = guide.channels.len(),
                    stored_channels = c,
                    stored_programmes = p,
                    undecodable = guide.undecodable,
                    "broadcast guide read"
                );
                out.channels += c;
                out.programmes += p;
            }
            Err(e) if e == BUSY => out.left.push(stream_id),
            Err(e) => tracing::info!(device, stream_id, error = e, "broadcast guide not read"),
        }
    }
    if !out.left.is_empty() {
        tracing::info!(
            channels = out.left.len(),
            "broadcast guide not read: no tuner to spare; trying again later"
        );
    }
    Ok(out)
}

/// Read the broadcast guide a while after boot and every few hours.
pub fn spawn(streams: Arc<Streams>, pool: SqlitePool) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        tokio::time::sleep(FIRST).await;
        let mut left: Option<Vec<i64>> = None;
        let mut full = tokio::time::Instant::now();
        loop {
            if full.elapsed() >= EVERY {
                left = None;
            }
            if left.is_none() {
                full = tokio::time::Instant::now();
            }
            left = match pass(&streams, &pool, left.as_deref()).await {
                Ok(p) => Some(p.left),
                Err(e) => {
                    tracing::error!(error = %e, "broadcast guide refresh failed");
                    Some(Vec::new())
                }
            };
            let nothing_left = left.as_ref().is_some_and(Vec::is_empty);
            let nap = if nothing_left { EVERY } else { AGAIN };
            tokio::time::sleep(nap.min(EVERY.saturating_sub(full.elapsed()))).await;
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::AppState;
    use crate::config::test_config;
    use crate::psip::tests as build;

    /// A replayable transport stream (the software tuner's synthetic one)
    /// with PSIP packets for 5.1 and 5.2 mixed in.
    fn broadcast_with_psip(dir: &std::path::Path, now: DateTime<Utc>) -> std::path::PathBuf {
        let av = softtuner::synth::build(&softtuner::synth::Spec::default());
        let at = |mins: i64| {
            let t = now + chrono::TimeDelta::minutes(mins);
            build::gps(&t.to_rfc3339(), 18)
        };
        let mut c = [0u8; 3];
        let mut psip = build::packets(
            crate::psip::BASE_PID,
            &[
                build::mgt(&[(0x0100, 0x1D00), (0x0200, 0x1E00)]),
                build::vct(&[("WEWS-HD", 5, 1, 1), ("Grit", 5, 2, 2)]),
                build::stt(at(0), 18),
            ],
            &mut c[0],
        );
        psip.extend(build::packets(
            0x1D00,
            &[
                build::eit(
                    1,
                    &[
                        (1, at(-30), 3600, build::mss("On Now")),
                        (2, at(30), 1800, build::mss("Up Next")),
                        (3, at(-600), 600, build::mss("Long Over")),
                    ],
                ),
                build::eit(2, &[(1, at(-10), 7200, build::mss("Western"))]),
            ],
            &mut c[1],
        ));
        psip.extend(build::packets(
            0x1E00,
            &[build::ett(1, 1, "What is on now.")],
            &mut c[2],
        ));
        // One PSIP packet after every eighth packet of the programme.
        let mut out = Vec::new();
        let mut extra = psip.chunks(188);
        for (n, p) in av.chunks(188).enumerate() {
            out.extend_from_slice(p);
            if n % 8 == 7
                && let Some(x) = extra.next()
            {
                out.extend_from_slice(x);
            }
        }
        for x in extra {
            out.extend_from_slice(x);
        }
        let file = dir.join("psip.ts");
        std::fs::write(&file, out).unwrap();
        file
    }

    async fn schedule(pool: &SqlitePool, id: &str) -> Vec<(String, Option<String>)> {
        sqlx::query_as(
            "SELECT title, description FROM epg_programs WHERE channel_id = ? ORDER BY start_utc",
        )
        .bind(id)
        .fetch_all(pool)
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn the_broadcasts_own_guide_fills_channels_with_no_xmltv_match() {
        let dir = tempfile::tempdir().unwrap();
        let now = Utc::now();
        let file = broadcast_with_psip(dir.path(), now);
        // 8.1 is on another transport stream, one that carries no PSIP.
        let plain = dir.path().join("plain.ts");
        std::fs::write(
            &plain,
            softtuner::synth::build(&softtuner::synth::Spec::default()),
        )
        .unwrap();
        let tuner = softtuner::Tuner::start(softtuner::Config {
            channels: vec![
                softtuner::Channel::new("5.1", "WEWS-HD", &file),
                softtuner::Channel::new("5.2", "Grit", &file),
                softtuner::Channel::new("8.1", "WJW", &plain),
            ],
            tuner_count: 1,
            discovery_port: None,
            ..Default::default()
        })
        .await
        .unwrap();
        let host = tuner.http_base().trim_start_matches("http://").to_string();
        let pool = crate::db::open(dir.path().join("iptv.db").to_str().unwrap())
            .await
            .unwrap();
        let config = Arc::new(test_config(&[
            ("HDHOMERUN_HOSTS", host.as_str()),
            ("HDHOMERUN_DISCOVER", "0"),
        ]));
        let state = AppState::new(pool.clone(), config);
        let streams = state.streams.clone();
        streams
            .tuners
            .add_host(&pool, &host, "configured")
            .await
            .unwrap();
        let id = |n: &str| crate::tuner::channel_id(1, n).unwrap();
        // 5.2 already has an XMLTV match: PSIP must leave it alone.
        crate::tuner_epg::set_match(&pool, id("5.2"), "grit.us", "number+name", "t")
            .await
            .unwrap();

        // The tables are read off the stream itself.
        let guide = capture(&streams, &pool, id("5.1"), Duration::from_secs(10))
            .await
            .unwrap();
        assert_eq!(guide.channels.len(), 2);
        assert_eq!(
            guide.stream_time.map(|t| (t - now.timestamp()).abs() < 5),
            Some(true)
        );
        assert_eq!(guide.programmes.len(), 4);
        assert!(
            streams.tuners.leases.leases(None).is_empty(),
            "the tuner is given back"
        );

        let before = crate::epg::generation();
        let (channels, programmes) = refresh(&streams, &pool).await.unwrap();
        // 5.1 from its own tables. 8.1 was tuned too (another major) and its
        // stream carries no tables: nothing is stored for it.
        assert_eq!((channels, programmes), (1, 2));
        assert!(crate::epg::generation() > before);
        let stored = schedule(&pool, &epg_id(id("5.1"))).await;
        assert_eq!(
            stored,
            [
                ("On Now".to_string(), Some("What is on now.".to_string())),
                ("Up Next".to_string(), None),
            ],
            "what is over is not stored"
        );
        let guides = crate::tuner_epg::channels(&pool).await.unwrap();
        let of = |n: &str| guides.iter().find(|g| g.stream_id == id(n)).unwrap();
        assert_eq!(of("5.1").epg_id(), Some(epg_id(id("5.1")).as_str()));
        assert_eq!(of("5.1").matched_by.as_deref(), Some(BY_PSIP));
        assert_eq!(of("5.2").epg_id(), Some("grit.us"));
        assert!(schedule(&pool, &epg_id(id("5.2"))).await.is_empty());
        assert_eq!(of("8.1").epg_id(), None, "still unmatched, and reported so");
        let joined: Option<String> =
            sqlx::query_scalar("SELECT epg_resolved_id FROM channels WHERE stream_id = ?")
                .bind(id("5.1"))
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(joined, Some(epg_id(id("5.1"))));
        // Again: the same rows, not doubled.
        refresh(&streams, &pool).await.unwrap();
        assert_eq!(schedule(&pool, &epg_id(id("5.1"))).await.len(), 2);
        // A manual id takes over, and PSIP stops writing for the channel.
        crate::tuner_epg::set_manual(&pool, id("5.1"), Some("wews-dt.us"), "t")
            .await
            .unwrap();
        assert_eq!(refresh(&streams, &pool).await.unwrap().0, 0);
        // With the only tuner busy nothing is read, and that is not an error.
        let device = streams.tuners.load(&pool).await.unwrap()[0]
            .device_id
            .clone();
        let _busy = streams
            .tuners
            .leases
            .try_lease(&device, id("8.1"), Purpose::Record, "record:x")
            .unwrap();
        assert_eq!(
            capture(&streams, &pool, id("8.1"), Duration::from_secs(2)).await,
            Err("tuner_busy".to_string())
        );
        tuner.shutdown().await;
    }

    /// The reader shares a channel with a viewer. The viewer changes channel:
    /// with every other tuner in use, the reader's is the one they get.
    #[tokio::test]
    async fn the_reader_never_costs_anybody_a_tuner() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("plain.ts");
        let av = softtuner::synth::build(&softtuner::synth::Spec::default());
        std::fs::write(&file, av).unwrap();
        let ch = |n: &str| softtuner::Channel::new(n, "T", &file);
        let tuner = softtuner::Tuner::start(softtuner::Config {
            channels: vec![ch("5.1"), ch("6.1"), ch("7.1"), ch("8.1")],
            tuner_count: 2,
            discovery_port: None,
            ..Default::default()
        })
        .await
        .unwrap();
        let host = tuner.http_base().trim_start_matches("http://").to_string();
        let pool = crate::db::open(dir.path().join("iptv.db").to_str().unwrap())
            .await
            .unwrap();
        let config = Arc::new(test_config(&[
            ("HDHOMERUN_HOSTS", host.as_str()),
            ("HDHOMERUN_DISCOVER", "0"),
        ]));
        let state = AppState::new(pool.clone(), config);
        let tuners = &state.streams.tuners;
        tuners.add_host(&pool, &host, "configured").await.unwrap();
        let device = tuners.load(&pool).await.unwrap()[0].device_id.clone();
        let id = |n: &str| crate::tuner::channel_id(1, n).unwrap();
        let leases = &tuners.leases;
        let read = |n: &str| {
            let (streams, pool, id) = (state.streams.clone(), pool.clone(), id(n));
            tokio::spawn(async move { capture(&streams, &pool, id, Duration::from_secs(20)).await })
        };
        let reading = async || {
            for _ in 0..200 {
                if leases.lease_of(&format!("psip:{device}")).is_some() {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            panic!("the reader never got a tuner");
        };

        let recording = leases
            .join(&device, id("8.1"), Purpose::Record, "record:1")
            .unwrap();
        let viewer = leases
            .join(&device, id("5.1"), Purpose::Live, "live:1")
            .unwrap();
        // It shares the viewer's tuner, and may stay when the viewer goes on.
        let task = read("5.1");
        reading().await;
        let leaving = ["live:1".to_string()];
        assert!(leases.would_join(&device, id("6.1"), &leaving));
        drop(viewer);
        let viewer = leases
            .join(&device, id("6.1"), Purpose::Live, "live:1")
            .unwrap();
        assert_eq!(task.await.unwrap(), Err(BUSY.to_string()), "and says so");

        // Nor does it keep a channel from being held warm, or a scan from starting.
        drop(viewer);
        let task = read("7.1");
        reading().await;
        let warm = leases
            .join(&device, id("6.1"), Purpose::Warm, "warm:1")
            .unwrap();
        assert_eq!(task.await.unwrap(), Err(BUSY.to_string()));
        // It takes no tuner back.
        assert_eq!(read("7.1").await.unwrap(), Err(BUSY.to_string()));
        assert!(leases.lease_of("warm:1").is_some());
        drop(warm);
        let task = read("7.1");
        reading().await;
        leases.release_idle(&device);
        assert_eq!(leases.leases(None).len(), 1, "the recording");
        assert_eq!(task.await.unwrap(), Err(BUSY.to_string()));
        // What was left out is read by the next pass.
        let p = pass(&state.streams, &pool, None).await.unwrap();
        assert!(p.left.is_empty());
        let rest = recording;
        let own = leases
            .try_lease(&device, id("6.1"), Purpose::Live, "live:2")
            .unwrap();
        let p = pass(&state.streams, &pool, Some(&[id("7.1")]))
            .await
            .unwrap();
        assert_eq!(p.left, [id("7.1")]);
        drop((rest, own));
        tuner.shutdown().await;
    }

    #[tokio::test]
    async fn a_stream_without_psip_stores_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("plain.ts");
        let av = softtuner::synth::build(&softtuner::synth::Spec::default());
        std::fs::write(&file, av).unwrap();
        let tuner = softtuner::Tuner::start(softtuner::Config {
            channels: vec![softtuner::Channel::new("5.1", "WEWS-HD", &file)],
            discovery_port: None,
            ..Default::default()
        })
        .await
        .unwrap();
        let host = tuner.http_base().trim_start_matches("http://").to_string();
        let pool = crate::db::open(dir.path().join("iptv.db").to_str().unwrap())
            .await
            .unwrap();
        let config = Arc::new(test_config(&[
            ("HDHOMERUN_HOSTS", host.as_str()),
            ("HDHOMERUN_DISCOVER", "0"),
        ]));
        let state = AppState::new(pool.clone(), config);
        state
            .streams
            .tuners
            .add_host(&pool, &host, "configured")
            .await
            .unwrap();
        let id = crate::tuner::channel_id(1, "5.1").unwrap();
        let guide = capture(&state.streams, &pool, id, Duration::from_secs(2))
            .await
            .unwrap();
        assert_eq!(
            guide,
            Guide {
                gps_utc_offset: 18,
                ..Guide::default()
            }
        );
        assert_eq!(refresh(&state.streams, &pool).await.unwrap(), (0, 0));
        assert_eq!(
            crate::tuner_epg::channels(&pool).await.unwrap()[0].epg_id(),
            None
        );
        tuner.shutdown().await;
    }
}
