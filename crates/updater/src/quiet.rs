//! When an update may interrupt the household. The rule, whole:
//!
//! | behind for | goes in when |
//! |---|---|
//! | up to 3 days | nobody is watching or recording, in the quiet hours |
//! | 3 to 7 days | nobody is watching or recording, any hour |
//! | over 7 days | as before, or in the quiet hours whatever the server says |
//!
//! The last row is what bounds the wait. Nobody watches for a week without
//! one ten-minute break, so by then "busy" is a television left on, a server
//! too old to answer the question, or one that has been taken over and would
//! like to stay unpatched. The server's word must not be able to stop an
//! update for good.

use std::time::Duration;

use crate::driver::compose::Activity;
use crate::updater::Go;

const DAY: u64 = 24 * 3600;
const ANY_HOUR_AFTER: u64 = 3 * DAY;
const ANYWAY_AFTER: u64 = 7 * DAY;

/// Hours of the local day, `from` included and `to` not. May wrap midnight.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Hours {
    pub from: u32,
    pub to: u32,
}

impl Default for Hours {
    fn default() -> Self {
        Hours { from: 2, to: 6 }
    }
}

impl Hours {
    /// `2-6`, `23-5`; `0-24` is any time.
    pub fn parse(s: &str) -> Option<Hours> {
        let (a, b) = s.split_once('-')?;
        let (from, to) = (a.trim().parse().ok()?, b.trim().parse().ok()?);
        (from < 24 && to <= 24 && from != to).then_some(Hours { from, to })
    }
    fn contains(self, hour: u32) -> bool {
        if self.from < self.to {
            (self.from..self.to).contains(&hour)
        } else {
            hour >= self.from || hour < self.to
        }
    }
}

impl std::fmt::Display for Hours {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:02}:00 and {:02}:00", self.from, self.to)
    }
}

/// `+0130`, `-0800` (what `date +%z` prints) as seconds east of UTC.
pub fn parse_offset(s: &str) -> Option<i64> {
    let sign = match s.as_bytes().first()? {
        b'+' => 1,
        b'-' => -1,
        _ => return None,
    };
    let d = &s[1..];
    if d.len() != 4 || !d.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let (h, m): (i64, i64) = (d[..2].parse().ok()?, d[2..].parse().ok()?);
    Some(sign * (h * 3600 + m * 60))
}

pub fn local_hour(unix: u64, offset: i64) -> u32 {
    ((unix as i64 + offset).rem_euclid(DAY as i64) / 3600) as u32
}

pub fn decide(activity: Activity, hour: u32, hours: Hours, behind: Duration) -> Go {
    let behind = behind.as_secs();
    let quiet_hour = hours.contains(hour);
    if behind >= ANYWAY_AFTER && quiet_hour {
        return Go::Now;
    }
    match activity {
        Activity::Idle if quiet_hour || behind >= ANY_HOUR_AFTER => Go::Now,
        Activity::Idle => Go::Wait(format!("goes in between {hours}")),
        Activity::Playback => Go::Wait("someone is watching".into()),
        Activity::Recording => Go::Wait("a recording is running or about to start".into()),
        Activity::Unknown => Go::Wait("the server does not say whether it is in use".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const D: Duration = Duration::from_secs(DAY);
    fn go(a: Activity, hour: u32, behind: Duration) -> bool {
        decide(a, hour, Hours::default(), behind) == Go::Now
    }

    #[test]
    fn a_fresh_release_waits_for_a_quiet_hour_with_nobody_watching() {
        assert!(go(Activity::Idle, 3, Duration::ZERO));
        assert!(!go(Activity::Idle, 20, Duration::ZERO));
        for a in [Activity::Playback, Activity::Recording, Activity::Unknown] {
            assert!(!go(a, 3, Duration::ZERO), "{a:?}");
            assert!(!go(a, 3, D * 6), "{a:?}");
            assert!(!go(a, 20, D * 30), "{a:?}: never in the evening");
        }
    }

    #[test]
    fn the_wait_is_bounded_whatever_the_server_says() {
        assert!(go(Activity::Idle, 20, D * 3));
        for a in [Activity::Playback, Activity::Recording, Activity::Unknown] {
            assert!(go(a, 3, D * 7), "{a:?}");
        }
    }

    #[test]
    fn hours_and_offsets_parse_or_are_refused() {
        assert_eq!(Hours::parse("23-5"), Some(Hours { from: 23, to: 5 }));
        let night = Hours::parse("23-5").unwrap();
        assert!(night.contains(23) && night.contains(4) && !night.contains(5));
        assert!(Hours::parse("0-24").unwrap().contains(23));
        for bad in ["", "3", "3-3", "25-2", "a-b"] {
            assert_eq!(Hours::parse(bad), None, "{bad}");
        }
        assert_eq!(parse_offset("-0730"), Some(-27_000));
        for bad in ["", "Z", "+1", "+ab00", "0100"] {
            assert_eq!(parse_offset(bad), None, "{bad}");
        }
        assert_eq!(local_hour(0, -3600), 23);
        assert_eq!(local_hour(1_700_000_000, 7200), 0);
    }
}
