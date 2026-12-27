//! Persistent schedule and timing logic for background subtitle preparation.

use std::sync::atomic::AtomicBool;
use std::time::Duration;

use chrono::{FixedOffset, NaiveTime};
use serde::{Deserialize, Serialize};
use tokio::time::Instant;

use crate::db::Db;

use super::{Transcoder, Window};

/// Upper bound on `PUT /api/media/subtitles/schedule` request bodies.
pub(crate) const MAX_BODY_BYTES: usize = 4096;

fn deserialize_strict_window<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Window, D::Error> {
    let raw = String::deserialize(d)?;
    Window::parse_strict(&raw).ok_or_else(|| {
        serde::de::Error::custom(
            "window must be HH:MM-HH:MM in 24-hour time with distinct start and end",
        )
    })
}

/// Validated schedule setting used for persistence and `PUT` request parsing.
/// Struct variants with container-level `deny_unknown_fields` reject unknown
/// fields, conflicting `window` keys on `off`/`inherit`, and duplicate keys.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum ScheduleSetting {
    Off {},
    Inherit {},
    Window {
        #[serde(deserialize_with = "deserialize_strict_window")]
        window: Window,
    },
}

impl ScheduleSetting {
    pub(crate) const fn mode_str(self) -> &'static str {
        match self {
            Self::Off {} => "off",
            Self::Inherit {} => "inherit",
            Self::Window { .. } => "window",
        }
    }

    /// Effective daily window in server local time, or `None` when disabled.
    pub(crate) fn effective_window(self, env_window: Option<Window>) -> Option<Window> {
        match self {
            Self::Off {} => None,
            Self::Inherit {} => env_window,
            Self::Window { window } => Some(window),
        }
    }

    pub(crate) fn to_response(
        self,
        env_window: Option<Window>,
        timezone: String,
        available: bool,
    ) -> ScheduleResponse {
        ScheduleResponse {
            mode: self.mode_str().to_string(),
            window: self.effective_window(env_window).map(|w| w.to_string()),
            timezone,
            available,
        }
    }
}

/// Wire contract returned by `GET` and `PUT /api/media/subtitles/schedule`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ScheduleResponse {
    pub mode: String,
    pub window: Option<String>,
    pub timezone: String,
    pub available: bool,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum ScheduleError {
    #[error(transparent)]
    Db(#[from] sqlx::Error),
    #[error("invalid stored subtitle schedule: {0}")]
    Corrupt(String),
}

/// Format a fixed offset as a server clock label such as `UTC+00:00` or `UTC-08:00`.
pub(crate) fn format_timezone(offset: &FixedOffset) -> String {
    let secs = offset.local_minus_utc();
    let sign = if secs < 0 { '-' } else { '+' };
    let abs = secs.unsigned_abs();
    format!("UTC{sign}{:02}:{:02}", abs / 3600, (abs % 3600) / 60)
}

/// Server local timezone label, e.g. `UTC+00:00`.
pub(crate) fn server_timezone() -> String {
    format_timezone(chrono::Local::now().offset())
}

/// Read the persisted setting from `media.db`. Absent row defaults to `Inherit`.
pub(crate) async fn load_setting(db: &Db) -> Result<ScheduleSetting, ScheduleError> {
    let row: Option<(String, Option<String>)> =
        sqlx::query_as("SELECT mode, window FROM subtitle_schedule WHERE id = 1")
            .fetch_optional(&db.pool)
            .await?;
    let Some((mode, window)) = row else {
        return Ok(ScheduleSetting::Inherit {});
    };
    match (mode.as_str(), window.as_deref()) {
        ("off", None) => Ok(ScheduleSetting::Off {}),
        ("inherit", None) => Ok(ScheduleSetting::Inherit {}),
        ("window", Some(raw)) => Window::parse_strict(raw)
            .map(|window| ScheduleSetting::Window { window })
            .ok_or_else(|| ScheduleError::Corrupt(format!("invalid window {raw:?}"))),
        _ => Err(ScheduleError::Corrupt(format!(
            "invalid row ({mode:?}, {window:?})"
        ))),
    }
}

/// Persist the schedule setting in `media.db`.
pub(crate) async fn save_setting(db: &Db, setting: ScheduleSetting) -> Result<(), sqlx::Error> {
    let window = match setting {
        ScheduleSetting::Window { window } => Some(window.to_string()),
        ScheduleSetting::Off {} | ScheduleSetting::Inherit {} => None,
    };
    sqlx::query(
        "INSERT INTO subtitle_schedule (id, mode, window, updated_at) \
         VALUES (1, ?, ?, ?) \
         ON CONFLICT(id) DO UPDATE SET \
             mode = excluded.mode, \
             window = excluded.window, \
             updated_at = excluded.updated_at",
    )
    .bind(setting.mode_str())
    .bind(window)
    .bind(chrono::Utc::now().to_rfc3339())
    .execute(&db.pool)
    .await?;
    Ok(())
}

/// Load the effective window from `media.db` combined with `env_window`.
pub(crate) async fn load_effective_window(
    db: &Db,
    env_window: Option<Window>,
) -> Result<Option<Window>, ScheduleError> {
    Ok(load_setting(db).await?.effective_window(env_window))
}

/// Check whether an in-progress pass started under `active_window` may begin
/// its next file. Fails closed on read errors, disabled schedule, changed
/// window, or closed window.
pub(crate) async fn check_pass_schedule(
    db: &Db,
    active_window: Window,
    env_window: Option<Window>,
    local_time: NaiveTime,
) -> Option<String> {
    match load_effective_window(db, env_window).await {
        Ok(Some(window)) if window == active_window => {
            if window.remaining(local_time).is_some() {
                None
            } else {
                Some("window closed".into())
            }
        }
        Ok(Some(_)) => Some("schedule changed".into()),
        Ok(None) => Some("schedule disabled".into()),
        Err(e) => {
            tracing::warn!(
                error = %e,
                "subtitle preparation: failed to read schedule; failing closed"
            );
            Some("schedule read error".into())
        }
    }
}

/// Next action decided by [`SchedulerState::step`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Step {
    Sleep(Duration),
    RunPass { window: Window, remaining: Duration },
}

/// Pure scheduling state machine tracking the active window and `IDLE` cooldown
/// so schedule edits take effect within `WINDOW_POLL` without busy loops or
/// retriggering `IDLE`-spaced passes every minute.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SchedulerState {
    active_window: Option<Window>,
    idle_until: Option<Instant>,
}

impl SchedulerState {
    pub(crate) fn step(
        &mut self,
        now: Instant,
        local_time: NaiveTime,
        effective: Result<Option<Window>, ()>,
        window_poll: Duration,
    ) -> Step {
        let Ok(Some(window)) = effective else {
            self.active_window = None;
            self.idle_until = None;
            return Step::Sleep(window_poll);
        };
        let Some(remaining) = window.remaining(local_time) else {
            self.active_window = None;
            self.idle_until = None;
            return Step::Sleep(window_poll);
        };
        if self.active_window == Some(window)
            && let Some(until) = self.idle_until
            && now < until
        {
            return Step::Sleep(until.saturating_duration_since(now).min(window_poll));
        }
        self.active_window = Some(window);
        self.idle_until = None;
        Step::RunPass { window, remaining }
    }

    pub(crate) fn record_pass_finished(&mut self, now: Instant, window: Window, idle: Duration) {
        self.active_window = Some(window);
        self.idle_until = Some(now + idle);
    }
}

/// Long-lived scheduler loop driven by persisted settings in `media.db`.
pub(crate) async fn run_scheduler(
    db: &Db,
    transcoder: &Transcoder,
    scanning: &AtomicBool,
    env_window: Option<Window>,
    window_poll: Duration,
    idle: Duration,
    scan_poll: Duration,
) {
    let mut state = SchedulerState::default();
    loop {
        let effective = load_effective_window(db, env_window).await.map_err(|e| {
            tracing::warn!(
                error = %e,
                "subtitle preparation: failed to read schedule; failing closed"
            );
        });
        let now = Instant::now();
        let local_time = chrono::Local::now().time();
        match state.step(now, local_time, effective, window_poll) {
            Step::Sleep(wait) => tokio::time::sleep(wait).await,
            Step::RunPass { window, remaining } => {
                let deadline = Instant::now() + remaining;
                super::run_pass_checked(db, transcoder, scanning, deadline, scan_poll, || {
                    check_pass_schedule(db, window, env_window, chrono::Local::now().time())
                })
                .await;
                state.record_pass_finished(Instant::now(), window, idle);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn strict_window_and_serde_contract_reject_malformed_and_duplicates() {
        for raw in ["23:17-06:01", "00:00-23:59", "23:59-00:00", "01:00-07:00"] {
            assert_eq!(Window::parse_strict(raw).unwrap().to_string(), raw);
        }
        for bad in [
            "",
            "23:17-23:17",
            "24:00-06:00",
            "23:60-06:00",
            "1:00-06:00",
            "01:00:00-06:00:00",
            " 23:17-06:01",
            "23:17 - 06:01",
            "\u{1F680}:00-06:00",
            "01:00-é:00",
            "01:00-é0:00",
            "23:17–06:01",
        ] {
            assert_eq!(Window::parse_strict(bad), None, "{bad}");
        }

        assert_eq!(
            serde_json::from_str::<ScheduleSetting>(r#"{"mode":"off"}"#).unwrap(),
            ScheduleSetting::Off {}
        );
        assert_eq!(
            serde_json::from_str::<ScheduleSetting>(r#"{"mode":"inherit"}"#).unwrap(),
            ScheduleSetting::Inherit {}
        );
        assert_eq!(
            serde_json::from_str::<ScheduleSetting>(r#"{"mode":"window","window":"23:17-06:01"}"#)
                .unwrap(),
            ScheduleSetting::Window {
                window: Window::parse_strict("23:17-06:01").unwrap()
            }
        );

        for bad in [
            r#"{}"#,
            r#"[]"#,
            r#"{"mode":"on"}"#,
            r#"{"mode":"off","mode":"inherit"}"#,
            r#"{"mode":"off","window":"23:17-06:01"}"#,
            r#"{"mode":"off","window":null}"#,
            r#"{"mode":"inherit","window":null}"#,
            r#"{"mode":"inherit","extra":1}"#,
            r#"{"mode":"window"}"#,
            r#"{"mode":"window","window":null}"#,
            r#"{"mode":"window","window":"23:17-23:17"}"#,
            r#"{"mode":"window","window":"1:00-06:00"}"#,
            r#"{"mode":"window","window":"01:00-é:00"}"#,
            r#"{"mode":"window","window":"23:17-06:01","extra":1}"#,
            r#"{"mode":"window","window":"23:17-06:01","window":"01:00-02:00"}"#,
        ] {
            assert!(
                serde_json::from_str::<ScheduleSetting>(bad).is_err(),
                "must reject {bad}"
            );
        }
    }

    #[test]
    fn format_timezone_produces_utc_offset_labels() {
        assert_eq!(
            format_timezone(&FixedOffset::east_opt(0).unwrap()),
            "UTC+00:00"
        );
        assert_eq!(
            format_timezone(&FixedOffset::west_opt(8 * 3600).unwrap()),
            "UTC-08:00"
        );
        assert_eq!(
            format_timezone(&FixedOffset::east_opt(5 * 3600 + 30 * 60).unwrap()),
            "UTC+05:30"
        );
    }

    #[tokio::test]
    async fn persistence_defaults_to_inherit_overrides_and_fails_closed_on_errors() {
        let db = Db::connect_memory().await.unwrap();
        let env = Window::parse_strict("01:00-05:00").unwrap();
        let custom = Window::parse_strict("23:17-06:01").unwrap();

        let initial = load_setting(&db).await.unwrap();
        assert_eq!(initial, ScheduleSetting::Inherit {});
        assert_eq!(
            serde_json::to_value(initial.to_response(None, "UTC+00:00".into(), false)).unwrap(),
            json!({ "mode": "inherit", "window": null, "timezone": "UTC+00:00", "available": false })
        );
        assert_eq!(
            serde_json::to_value(initial.to_response(Some(env), "UTC+00:00".into(), true)).unwrap(),
            json!({ "mode": "inherit", "window": "01:00-05:00", "timezone": "UTC+00:00", "available": true })
        );

        save_setting(&db, ScheduleSetting::Off {}).await.unwrap();
        assert_eq!(load_effective_window(&db, Some(env)).await.unwrap(), None);

        save_setting(&db, ScheduleSetting::Window { window: custom })
            .await
            .unwrap();
        assert_eq!(
            load_effective_window(&db, Some(env)).await.unwrap(),
            Some(custom)
        );

        save_setting(&db, ScheduleSetting::Inherit {})
            .await
            .unwrap();
        assert_eq!(
            load_effective_window(&db, Some(env)).await.unwrap(),
            Some(env)
        );

        // Fail closed when schedule table cannot be read.
        sqlx::query("DROP TABLE subtitle_schedule")
            .execute(&db.pool)
            .await
            .unwrap();
        assert!(load_effective_window(&db, Some(custom)).await.is_err());
        assert_eq!(
            check_pass_schedule(
                &db,
                custom,
                Some(custom),
                NaiveTime::from_hms_opt(23, 30, 0).unwrap(),
            )
            .await
            .as_deref(),
            Some("schedule read error")
        );
    }

    #[test]
    fn scheduler_timing_respects_idle_overnight_transitions_and_changes() {
        let poll = Duration::from_secs(60);
        let idle = Duration::from_secs(15 * 60);
        let overnight = Window::parse_strict("23:17-06:01").unwrap();
        let alt = Window::parse_strict("23:00-05:00").unwrap();
        let t0 = Instant::now();
        let at = |h, m, s| NaiveTime::from_hms_opt(h, m, s).unwrap();
        let mut sched = SchedulerState::default();

        assert_eq!(
            sched.step(t0, at(23, 30, 0), Ok(None), poll),
            Step::Sleep(poll)
        );
        assert_eq!(
            sched.step(t0, at(23, 30, 0), Err(()), poll),
            Step::Sleep(poll)
        );
        assert_eq!(
            sched.step(t0, at(23, 16, 59), Ok(Some(overnight)), poll),
            Step::Sleep(poll)
        );

        // Opens at 23:17:00; 15m IDLE is preserved across 60s polls.
        assert_eq!(
            sched.step(t0, at(23, 17, 0), Ok(Some(overnight)), poll),
            Step::RunPass {
                window: overnight,
                remaining: Duration::from_secs(6 * 3600 + 44 * 60),
            }
        );
        sched.record_pass_finished(t0, overnight, idle);
        assert_eq!(
            sched.step(
                t0 + Duration::from_secs(60),
                at(23, 18, 0),
                Ok(Some(overnight)),
                poll,
            ),
            Step::Sleep(poll)
        );
        assert_eq!(
            sched.step(
                t0 + Duration::from_secs(14 * 60 + 30),
                at(23, 31, 30),
                Ok(Some(overnight)),
                poll,
            ),
            Step::Sleep(Duration::from_secs(30))
        );
        assert_eq!(
            sched.step(t0 + idle, at(23, 32, 0), Ok(Some(overnight)), poll),
            Step::RunPass {
                window: overnight,
                remaining: Duration::from_secs(6 * 3600 + 29 * 60),
            }
        );

        // Changing window or toggling off mid-IDLE takes effect on next poll.
        sched.record_pass_finished(t0 + idle, overnight, idle);
        assert_eq!(
            sched.step(
                t0 + idle + Duration::from_secs(60),
                at(23, 33, 0),
                Ok(Some(alt)),
                poll,
            ),
            Step::RunPass {
                window: alt,
                remaining: Duration::from_secs(5 * 3600 + 27 * 60),
            }
        );
        sched.record_pass_finished(t0 + idle, alt, idle);
        assert_eq!(
            sched.step(
                t0 + idle + Duration::from_secs(60),
                at(0, 10, 0),
                Ok(None),
                poll
            ),
            Step::Sleep(poll)
        );
        assert_eq!(
            sched.step(
                t0 + idle + Duration::from_secs(120),
                at(0, 11, 0),
                Ok(Some(overnight)),
                poll,
            ),
            Step::RunPass {
                window: overnight,
                remaining: Duration::from_secs(5 * 3600 + 50 * 60),
            }
        );

        // Closing boundary at 06:01:00 exits window.
        sched.record_pass_finished(t0 + idle, overnight, idle);
        assert_eq!(
            sched.step(
                t0 + idle + Duration::from_secs(60),
                at(6, 1, 0),
                Ok(Some(overnight)),
                poll,
            ),
            Step::Sleep(poll)
        );
    }
}
