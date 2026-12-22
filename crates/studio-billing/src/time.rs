//! UTC time arithmetic. Everything in the engine is an integer number of
//! seconds since the Unix epoch, UTC. There are no time zones and no floats.
//!
//! Month arithmetic follows Stripe's billing-cycle-anchor rule
//! (<https://docs.stripe.com/billing/subscriptions/billing-cycle>): the anchor
//! fixes the day of month and the time of day; a month that is too short bills
//! on its last day, and the cycle returns to the anchor day as soon as a month
//! is long enough ("January 31 bills ... February 28 (or February 29 in a leap
//! year), then March 31, April 30, and so on").

use serde::{Deserialize, Serialize};

/// Seconds in a day.
pub const DAY: i64 = 86_400;
/// Seconds in an hour.
pub const HOUR: i64 = 3_600;

/// A UTC instant, whole seconds since 1970-01-01T00:00:00Z.
#[derive(
    Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, Default,
)]
#[serde(transparent)]
pub struct Timestamp(pub i64);

/// A broken-down UTC date and time.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct Civil {
    pub year: i64,
    pub month: u32,
    pub day: u32,
    pub secs_of_day: u32,
}

/// True for Gregorian leap years.
pub fn is_leap_year(year: i64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

/// Number of days in `month` (1-12) of `year`.
pub fn days_in_month(year: i64, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap_year(year) {
                29
            } else {
                28
            }
        }
        _ => panic!("month out of range: {month}"),
    }
}

/// Days since the epoch for a proleptic Gregorian date.
pub fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let mp = (i64::from(month) + 9) % 12;
    let doy = (153 * mp + 2) / 5 + i64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Inverse of [`days_from_civil`].
pub fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let year = yoe + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

impl Timestamp {
    /// Build from a UTC calendar date and time. Panics on an impossible date.
    pub fn from_ymd_hms(year: i64, month: u32, day: u32, h: u32, mi: u32, s: u32) -> Self {
        assert!((1..=12).contains(&month), "month out of range");
        assert!(
            day >= 1 && day <= days_in_month(year, month),
            "day out of range"
        );
        assert!(h < 24 && mi < 60 && s < 60, "time out of range");
        Timestamp(days_from_civil(year, month, day) * DAY + i64::from(h * 3600 + mi * 60 + s))
    }

    /// Break down into a UTC calendar date and time.
    pub fn civil(self) -> Civil {
        let days = self.0.div_euclid(DAY);
        let secs_of_day = self.0.rem_euclid(DAY) as u32;
        let (year, month, day) = civil_from_days(days);
        Civil {
            year,
            month,
            day,
            secs_of_day,
        }
    }

    /// This instant plus a number of seconds.
    pub fn plus_secs(self, secs: i64) -> Self {
        Timestamp(self.0 + secs)
    }

    /// This instant plus a number of 86,400-second days.
    pub fn plus_days(self, days: i64) -> Self {
        Timestamp(self.0 + days * DAY)
    }

    /// ISO-8601 text, for logs and dumps.
    pub fn iso(self) -> String {
        let c = self.civil();
        format!(
            "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
            c.year,
            c.month,
            c.day,
            c.secs_of_day / 3600,
            c.secs_of_day / 60 % 60,
            c.secs_of_day % 60
        )
    }

    /// The first instant (00:00:00 UTC on the 1st) of the month after this one.
    pub fn first_of_next_month(self) -> Self {
        let c = self.civil();
        let (y, m) = if c.month == 12 {
            (c.year + 1, 1)
        } else {
            (c.year, c.month + 1)
        };
        Timestamp::from_ymd_hms(y, m, 1, 0, 0, 0)
    }
}

/// A billing-cycle anchor: a nominal day of month (1-31) and a time of day,
/// pinned to a starting month. Period boundaries are always computed from the
/// anchor, never from the previous boundary, so a short month never drags the
/// cycle earlier for good.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Anchor {
    pub year: i64,
    pub month: u32,
    /// Nominal day of month, 1-31. May exceed the length of `month`.
    pub day: u32,
    pub secs_of_day: u32,
}

impl Anchor {
    /// Anchor on the calendar day and time of `ts`.
    pub fn from_timestamp(ts: Timestamp) -> Self {
        let c = ts.civil();
        Anchor {
            year: c.year,
            month: c.month,
            day: c.day,
            secs_of_day: c.secs_of_day,
        }
    }

    /// Anchor whose first boundary is exactly `first` but whose nominal day of
    /// month is `day` (used for imported subscriptions whose known renewal
    /// date falls in a short month). Returns `None` unless `first` really is
    /// what a `day`-anchored cycle produces in that month.
    pub fn with_nominal_day(first: Timestamp, day: u32) -> Option<Self> {
        let c = first.civil();
        if !(1..=31).contains(&day) || c.day != day.min(days_in_month(c.year, c.month)) {
            return None;
        }
        Some(Anchor {
            year: c.year,
            month: c.month,
            day,
            secs_of_day: c.secs_of_day,
        })
    }

    /// The boundary `months` whole months after the anchor month, clamped to
    /// the last day of a short month.
    pub fn boundary(&self, months: i64) -> Timestamp {
        let idx = self.year * 12 + i64::from(self.month) - 1 + months;
        let year = idx.div_euclid(12);
        let month = idx.rem_euclid(12) as u32 + 1;
        let day = self.day.min(days_in_month(year, month));
        Timestamp(days_from_civil(year, month, day) * DAY + i64::from(self.secs_of_day))
    }
}

/// `ts` plus `months` calendar months, clamped (anchored on `ts` itself).
pub fn add_months(ts: Timestamp, months: i64) -> Timestamp {
    Anchor::from_timestamp(ts).boundary(months)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn civil_round_trip() {
        for days in (-800_000..800_000).step_by(37) {
            let (y, m, d) = civil_from_days(days);
            assert_eq!(days_from_civil(y, m, d), days);
        }
        assert_eq!(Timestamp::from_ymd_hms(1970, 1, 1, 0, 0, 0).0, 0);
        assert_eq!(
            Timestamp::from_ymd_hms(2024, 2, 29, 12, 0, 0).0,
            1_709_208_000
        );
        assert_eq!(Timestamp(1_709_208_000).iso(), "2024-02-29T12:00:00Z");
    }

    #[test]
    fn anchor_31_clamps_and_returns() {
        let a = Anchor::from_timestamp(Timestamp::from_ymd_hms(2024, 1, 31, 10, 0, 0));
        let days: Vec<u32> = (0..14).map(|k| a.boundary(k).civil().day).collect();
        assert_eq!(
            days,
            [31, 29, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31, 31, 28]
        );
    }

    #[test]
    fn nominal_day() {
        let feb28 = Timestamp::from_ymd_hms(2025, 2, 28, 8, 0, 0);
        let a = Anchor::with_nominal_day(feb28, 31).unwrap();
        assert_eq!(a.boundary(0), feb28);
        assert_eq!(a.boundary(1), Timestamp::from_ymd_hms(2025, 3, 31, 8, 0, 0));
        assert!(Anchor::with_nominal_day(feb28, 27).is_none());
    }
}
