//! How evenly each feed delivers, and so how early a viewer may start on it.
//!
//! An early start leaves a player little in reserve, and a feed that arrives
//! in real time never lets it catch up: a pause then shows as a stall. So a
//! channel earns its early start by delivering without a pause, and loses it
//! at its first pause or failure, for the rest of that day and the next. Every
//! other start is a full one: the long probe, then four
//! segments. The probe's ten seconds are reserve too, held by the source and
//! the playlist, which a short probe with a longer playlist does not match.
//! Learned only from what already flows, viewers and recordings;
//! nothing is dialed to find out.
//!
//! `IPTV_EARLY_START=1` lets channels start early. Without it every start is a
//! full one, and this only keeps the record that would decide.

use super::Remux;
use sqlx::SqlitePool;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

/// Longer than the usual keyframe spacing: the source paused.
const PAUSE_GAP: Duration = Duration::from_secs(4);
/// Delivery without a pause after which a channel may start with no reserve.
const STEADY_AFTER: Duration = Duration::from_secs(600);
/// The most media a start waits for, inside the 15 s playlist wait.
pub(super) const DEEP_START_SECONDS: f64 = 10.0;
/// What is learned is saved at most this often per feed, and at every pause.
const SAVE_EVERY: Duration = Duration::from_secs(60);
/// A feed not seen for this long has to earn its start again.
const KEEP_DAYS: i64 = 14;
/// How often a recording's file is looked at.
const FILE_POLL: Duration = Duration::from_secs(1);

/// Gaps that agree this closely are a feed's beat, not chance.
const EVEN: Duration = Duration::from_millis(600);
/// Beyond the beat by this much, an early start that trusted it runs dry.
const LATE: Duration = Duration::from_millis(750);

/// One launch's last few gaps. On a feed with an even beat a gap well past it
/// is a fault, though short of a pause: damaged keyframes, for one. A feed
/// with irregular keyframes has no beat to miss.
#[derive(Default)]
pub(super) struct Beat(Vec<Duration>);

impl Beat {
    /// Note the gap that ends as segment `opened` is opened; true when late.
    pub(super) fn late(&mut self, gap: Duration, opened: i64) -> bool {
        // The opening segments give way to full ones as the window fills.
        if (40..=42).contains(&opened) {
            self.0.clear();
            return false;
        }
        let longest = self.0.iter().max().copied().unwrap_or_default();
        let even = self.0.len() == 5 && longest - self.0.iter().min().copied().unwrap() < EVEN;
        let late = even && gap > longest.max(Duration::from_secs(2)) + LATE;
        if self.0.len() == 5 {
            self.0.remove(0);
        }
        self.0.push(gap);
        late
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Feed {
    steady: Duration,
    /// `steady` when last saved.
    saved: Duration,
    /// The longest pause that still counts, up to and including `pause_until`.
    /// Zero there: the feed failed without a pause.
    pause: Duration,
    pause_until: i64,
    seen: i64,
}

#[derive(Default)]
pub(super) struct Delivery {
    feeds: Mutex<HashMap<String, Feed>>,
    saver: std::sync::OnceLock<mpsc::Sender<(String, Feed)>>,
}

fn today() -> i64 {
    chrono::Utc::now().timestamp().div_euclid(86_400)
}

impl Feed {
    /// Note `gap`; true when it is worth saving.
    fn note(&mut self, gap: Duration, day: i64) -> bool {
        let new_day = self.seen != day;
        self.seen = day;
        if gap > PAUSE_GAP {
            let known = if self.pause_until >= day {
                self.pause
            } else {
                Duration::ZERO
            };
            self.pause = known.max(gap);
            // The rest of today and all of tomorrow.
            self.pause_until = day + 1;
            self.saved = self.steady;
            return true;
        }
        let was = self.steady;
        self.steady = (was + gap).min(STEADY_AFTER);
        let earned = was < STEADY_AFTER && self.steady == STEADY_AFTER;
        let save = earned || new_day || self.steady >= self.saved + SAVE_EVERY;
        if save {
            self.saved = self.steady;
        }
        save
    }

    /// The feed closed, errored, froze or stopped.
    fn fail(&mut self, day: i64) {
        if self.pause_until < day {
            self.pause = Duration::ZERO;
        }
        self.pause_until = day + 1;
        self.seen = day;
        self.saved = self.steady;
    }

    fn full_start(&self, day: i64) -> Option<f64> {
        let bad = self.pause_until >= day;
        if bad && !self.pause.is_zero() {
            Some((self.pause.as_secs_f64() + 1.0).min(DEEP_START_SECONDS))
        } else if bad || self.steady < STEADY_AFTER {
            Some(0.0)
        } else {
            None
        }
    }
}

impl Remux {
    /// A feed's next segment came `gap` after the one before it.
    pub(crate) fn note_gap(&self, stream_id: &str, gap: Duration) {
        self.learn(stream_id, |feed| feed.note(gap, today()));
    }

    /// A feed failed under a viewer, or never started.
    pub(super) fn note_failure(&self, stream_id: &str) {
        self.learn(stream_id, |feed| {
            feed.fail(today());
            true
        });
    }

    /// Change what is known of a feed; saved when `change` says it is worth it.
    fn learn(&self, stream_id: &str, change: impl FnOnce(&mut Feed) -> bool) {
        let d = &self.0.delivery;
        let feed = {
            let mut feeds = d.feeds.lock().unwrap();
            let feed = feeds.entry(stream_id.into()).or_default();
            if !change(feed) {
                return;
            }
            *feed
        };
        if let Some(tx) = d.saver.get()
            && tx.try_send((stream_id.into(), feed)).is_err()
        {
            tracing::warn!("feed delivery not saved");
        }
    }

    /// Whether channels may start early at all.
    pub fn early_starts(&self) -> bool {
        self.0.early_start
    }

    /// None when this channel has earned an early start. Otherwise the media,
    /// in seconds, that a full start on it must hold besides its segments.
    pub fn full_start(&self, stream_id: &str) -> Option<f64> {
        if !self.0.early_start {
            return Some(0.0);
        }
        let feeds = self.0.delivery.feeds.lock().unwrap();
        let feed = feeds.get(stream_id).copied().unwrap_or_default();
        feed.full_start(today())
    }

    /// Load what earlier runs learned, then save what this one does. One
    /// writer; it ends with the last owner of this registry.
    pub(crate) fn keep_delivery(&self, pool: &SqlitePool) {
        let (tx, mut rx) = mpsc::channel::<(String, Feed)>(64);
        if self.0.delivery.saver.set(tx).is_err() {
            return;
        }
        let (pool, weak) = (pool.clone(), std::sync::Arc::downgrade(&self.0));
        tokio::spawn(async move {
            match load(&pool, today()).await {
                Ok(known) => {
                    let Some(sh) = weak.upgrade() else { return };
                    let mut feeds = sh.delivery.feeds.lock().unwrap();
                    for (id, old) in known {
                        // A feed already playing keeps this run's pause.
                        let now = feeds.entry(id).or_default();
                        now.steady = (now.steady + old.steady).min(STEADY_AFTER);
                        now.seen = now.seen.max(old.seen);
                        if now.pause_until < old.pause_until || now.pause < old.pause {
                            (now.pause, now.pause_until) = (old.pause, old.pause_until);
                        }
                    }
                }
                Err(e) => tracing::warn!(error = %e, "feed delivery not loaded"),
            }
            while let Some((id, feed)) = rx.recv().await {
                if let Err(e) = save(&pool, &id, feed).await {
                    tracing::warn!(error = %e, "feed delivery not saved");
                }
            }
        });
    }

    /// Learn from a recording by its growing file, until `done`.
    pub(crate) async fn watch_recording(
        self,
        stream_id: String,
        file: PathBuf,
        done: CancellationToken,
    ) {
        let mut size = 0;
        let mut grew: Option<Instant> = None;
        loop {
            tokio::select! {
                _ = done.cancelled() => return,
                _ = tokio::time::sleep(FILE_POLL) => {}
            }
            let now = tokio::fs::metadata(&file).await.map_or(0, |m| m.len());
            if now > size {
                size = now;
                if let Some(at) = grew.replace(Instant::now()) {
                    self.note_gap(&stream_id, at.elapsed());
                }
            }
        }
    }
}

async fn load(pool: &SqlitePool, day: i64) -> Result<Vec<(String, Feed)>, sqlx::Error> {
    sqlx::query("DELETE FROM feed_delivery WHERE seen_day < ?")
        .bind(day - KEEP_DAYS)
        .execute(pool)
        .await?;
    let rows: Vec<(String, i64, i64, i64, i64)> = sqlx::query_as(
        "SELECT stream_id, steady_ms, pause_ms, pause_until_day, seen_day FROM feed_delivery",
    )
    .fetch_all(pool)
    .await?;
    let ms = |v: i64| Duration::from_millis(v.max(0) as u64);
    Ok(rows
        .into_iter()
        .map(|(id, steady, pause, pause_until, seen)| {
            let feed = Feed {
                steady: ms(steady),
                saved: ms(steady),
                pause: ms(pause),
                pause_until,
                seen,
            };
            (id, feed)
        })
        .collect())
}

async fn save(pool: &SqlitePool, id: &str, f: Feed) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO feed_delivery (stream_id, steady_ms, pause_ms, pause_until_day, seen_day) \
         VALUES (?,?,?,?,?) ON CONFLICT(stream_id) DO UPDATE SET steady_ms=excluded.steady_ms, \
         pause_ms=excluded.pause_ms, pause_until_day=excluded.pause_until_day, seen_day=excluded.seen_day",
    )
    .bind(id)
    .bind(f.steady.as_millis() as i64)
    .bind(f.pause.as_millis() as i64)
    .bind(f.pause_until)
    .bind(f.seen)
    .execute(pool)
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::tests::{Fake, LIVE, proven, remux_with, until};
    use super::*;

    const SECS: fn(u64) -> Duration = Duration::from_secs;

    #[test]
    fn a_channel_earns_an_early_start_by_delivering_evenly() {
        let mut f = Feed::default();
        assert_eq!(f.full_start(100), Some(0.0));
        for _ in 0..299 {
            f.note(SECS(2), 100);
        }
        assert_eq!(f.full_start(100), Some(0.0));
        assert!(f.note(SECS(2), 100), "earning it is saved at once");
        assert_eq!(f.full_start(100), None);
        // A pause: enough to ride out the longest, today and tomorrow.
        assert!(f.note(SECS(6), 100));
        f.note(SECS(5), 100);
        assert_eq!(f.full_start(101), Some(7.0));
        assert_eq!(f.full_start(102), None);
        // One long forgotten does not count towards a new one.
        f.note(SECS(5), 110);
        assert_eq!(f.full_start(110), Some(6.0));
        f.note(SECS(60), 110);
        assert_eq!(f.full_start(110), Some(DEEP_START_SECONDS));
        // A failure without a pause: today's start, today and tomorrow.
        f.fail(200);
        assert_eq!(f.full_start(201), Some(0.0));
        assert_eq!(f.full_start(202), None);
        // It does not hide a pause seen the same day.
        f.note(SECS(6), 210);
        f.fail(210);
        assert_eq!(f.full_start(211), Some(7.0));
        let mut g = Feed::default();
        g.note(SECS(5), 100);
        assert_eq!(g.full_start(100), Some(6.0));
    }

    #[test]
    fn a_gap_is_late_by_the_channels_own_beat() {
        let late = |gaps: &[u64], from: i64| {
            let mut b = Beat::default();
            let at = |(n, ms): (usize, &u64)| {
                b.late(Duration::from_millis(*ms), from + n as i64)
                    .then_some(n)
            };
            gaps.iter().enumerate().find_map(at)
        };
        // Damaged keyframes on an even feed, after its opening burst.
        assert_eq!(
            late(&[20, 10, 990, 940, 1180, 910, 960, 1160, 2990], 2),
            Some(8)
        );
        assert_eq!(late(&[2000, 2050, 1950, 2040, 2000, 2700], 2), None);
        let irregular = [3520, 3280, 890, 1200, 2600, 3260, 960, 1150, 3550, 3500];
        assert_eq!(late(&irregular, 2), None);
        // 1.5 s keyframes: opening segments of 1.5 s, then full ones of 3 s.
        let grows = [1500, 1500, 1500, 1500, 1500, 1500, 3000, 3000, 3000, 3000];
        assert_eq!(late(&grows, 35), None);
    }

    #[tokio::test]
    async fn what_a_channel_earned_outlives_a_restart_and_expires() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("iptv.db");
        let pool = crate::db::open(path.to_str().unwrap()).await.unwrap();
        let first = remux_with(Fake::new(LIVE), &[], proven());
        first.remux.keep_delivery(&pool);
        for _ in 0..300 {
            first.remux.note_gap("1", SECS(2));
            first.remux.note_gap("2", SECS(2));
        }
        first.remux.note_gap("2", SECS(7));
        let rows = async || {
            let n: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM feed_delivery WHERE steady_ms = 600000 AND pause_ms IN (0,7000)",
            )
            .fetch_one(&pool)
            .await
            .unwrap();
            let paused: i64 =
                sqlx::query_scalar("SELECT COUNT(*) FROM feed_delivery WHERE pause_ms = 7000")
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            (n, paused)
        };
        for _ in 0..200 {
            if rows().await == (2, 1) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(rows().await, (2, 1));
        sqlx::query("INSERT INTO feed_delivery VALUES ('3', 600000, 0, 0, ?)")
            .bind(today() - KEEP_DAYS - 1)
            .execute(&pool)
            .await
            .unwrap();

        let second = remux_with(Fake::new(LIVE), &[], proven());
        second.remux.keep_delivery(&pool);
        until("the first run's channels are loaded", || {
            second.remux.full_start("1").is_none()
        })
        .await;
        assert_eq!(second.remux.full_start("2"), Some(8.0));
        assert_eq!(second.remux.full_start("3"), Some(0.0));
        let feeds = second.remux.0.delivery.feeds.lock().unwrap().len();
        assert_eq!(feeds, 2, "two weeks unseen is forgotten");
    }

    #[tokio::test]
    async fn a_recording_teaches_without_a_connection_of_its_own() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("rec.ts");
        let r = remux_with(Fake::new(LIVE), &[], proven());
        let done = CancellationToken::new();
        let task = tokio::spawn(r.remux.clone().watch_recording(
            "5".into(),
            file.clone(),
            done.clone(),
        ));
        for n in 1..=3 {
            std::fs::write(&file, vec![0; n * 1000]).unwrap();
            tokio::time::sleep(Duration::from_millis(1100)).await;
        }
        let steady = r.remux.0.delivery.feeds.lock().unwrap()["5"].steady;
        assert!(steady >= SECS(1) && steady < SECS(4), "{steady:?}");
        done.cancel();
        task.await.unwrap();
        assert!(r.fake.pids().is_empty(), "nothing was launched");
    }
}
