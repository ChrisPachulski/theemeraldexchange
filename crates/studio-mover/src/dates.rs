//! Timestamp reading with no silent guesses.
//!
//! A value becomes an exact UTC instant only when it carries a full date, a
//! time to the second and a known zone. Day/month order of `3/4/25`-style
//! dates is decided once per file from all of its dates ([`OrderEvidence`]).

use chrono::{LocalResult, NaiveDate, TimeZone};
use chrono_tz::Tz;

/// How fine the written time is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Precision {
    /// Hours, minutes and seconds were written.
    Second,
    /// Seconds were not written.
    Minute,
    /// Only a date was written.
    Date,
}

/// Zone information written with the value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Zone {
    /// A fixed offset from UTC, in seconds east.
    Offset(i32),
    /// A named zone (written as `ET`, `PT`).
    Named(Tz),
    /// Nothing written.
    Naive,
}

/// How the calendar date was written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DateForm {
    /// Year first or month by name: order is certain.
    Certain {
        /// Year.
        y: i32,
        /// Month 1-12.
        m: u32,
        /// Day.
        d: u32,
    },
    /// `a/b/year`: either month/day or day/month.
    Slash {
        /// First number.
        a: u32,
        /// Second number.
        b: u32,
        /// Year.
        y: i32,
        /// How it was written.
        style: Style,
    },
}

/// How an `a/b/year` date is written. Dates written differently in one
/// file were not written by the same hand, so evidence about day/month
/// order does not carry from one notation to another.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Style {
    /// Separator: `/`, `-` or `.`.
    pub sep: char,
    /// Digits of the year: 2 or 4.
    pub year_digits: u8,
    /// Leading zeros.
    pub pad: Pad,
}

/// Whether one-digit days and months carry a leading zero.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Pad {
    /// `04/03/2025`.
    Padded,
    /// `4/3/2025`.
    Unpadded,
    /// Both numbers have two digits without a leading zero (`25/12/2025`).
    Unknown,
}

/// A syntactically understood timestamp, not yet an instant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParsedTs {
    /// Calendar date as written.
    pub date: DateForm,
    /// Hour, minute, second.
    pub hms: (u32, u32, u32),
    /// Written precision.
    pub precision: Precision,
    /// Written zone.
    pub zone: Zone,
    /// A non-zero fraction of a second was written.
    pub subsecond: bool,
}

/// Why a value could not become an exact instant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum DateProblem {
    /// Empty cell.
    Empty,
    /// Not recognisable as a date.
    Unparseable,
    /// Day and month cannot be told apart and the file does not settle it.
    AmbiguousDayMonth,
    /// The date does not exist (30 February, month 13).
    InvalidDate,
    /// Only a date, no time of day.
    DateOnly,
    /// Time without seconds.
    NoSeconds,
    /// No time zone written and none configured for the file.
    NaiveNoZone,
    /// Local time that happens twice (clocks going back).
    DstAmbiguous,
    /// Local time that does not exist (clocks going forward).
    DstGap,
    /// Fractions of a second present.
    SubSecond,
    /// Spreadsheet day-count number instead of a date.
    ExcelSerial,
}

impl DateProblem {
    /// Short machine name.
    pub fn name(self) -> &'static str {
        match self {
            DateProblem::Empty => "empty",
            DateProblem::Unparseable => "unparseable",
            DateProblem::AmbiguousDayMonth => "ambiguous_day_month",
            DateProblem::InvalidDate => "invalid_date",
            DateProblem::DateOnly => "date_only",
            DateProblem::NoSeconds => "no_seconds",
            DateProblem::NaiveNoZone => "no_time_zone",
            DateProblem::DstAmbiguous => "dst_ambiguous",
            DateProblem::DstGap => "dst_gap",
            DateProblem::SubSecond => "sub_second",
            DateProblem::ExcelSerial => "excel_serial",
        }
    }
}

/// Counts for dates written one way.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct OrderCounts {
    /// Dates whose first number is above 12 (so day comes first).
    pub day_first: u64,
    /// Dates whose second number is above 12 (so month comes first).
    pub month_first: u64,
    /// Dates where both numbers are 12 or less and differ.
    pub ambiguous: u64,
    /// All dates counted, including those that read the same both ways.
    pub seen: u64,
}

impl OrderCounts {
    fn plus(self, o: OrderCounts) -> OrderCounts {
        OrderCounts {
            day_first: self.day_first + o.day_first,
            month_first: self.month_first + o.month_first,
            ambiguous: self.ambiguous + o.ambiguous,
            seen: self.seen + o.seen,
        }
    }

    /// The decision these counts support.
    pub fn decide(&self) -> OrderDecision {
        match (self.day_first > 0, self.month_first > 0) {
            (true, true) => OrderDecision::Conflict,
            (true, false) => OrderDecision::DayFirst,
            (false, true) => OrderDecision::MonthFirst,
            (false, false) if self.ambiguous > 0 => OrderDecision::Unresolved,
            (false, false) => OrderDecision::NotNeeded,
        }
    }
}

/// Everything one file says about day/month order, by notation.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OrderEvidence {
    groups: std::collections::BTreeMap<Style, OrderCounts>,
}

/// File-wide decision on day/month order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OrderDecision {
    /// No `a/b/year` dates in the file.
    NotNeeded,
    /// Month first: every deciding date says so.
    MonthFirst,
    /// Day first.
    DayFirst,
    /// The file contains both kinds; only self-evident dates are accepted.
    Conflict,
    /// No date in the file settles it; ambiguous dates are flagged.
    Unresolved,
}

impl OrderDecision {
    /// Machine name.
    pub fn name(self) -> &'static str {
        match self {
            OrderDecision::NotNeeded => "not_needed",
            OrderDecision::MonthFirst => "month_first",
            OrderDecision::DayFirst => "day_first",
            OrderDecision::Conflict => "conflict",
            OrderDecision::Unresolved => "unresolved",
        }
    }
}

impl OrderEvidence {
    /// Add one parsed value.
    pub fn add(&mut self, p: &ParsedTs) {
        if let DateForm::Slash { a, b, style, .. } = p.date {
            let c = self.groups.entry(style).or_default();
            c.seen += 1;
            if a > 12 && b <= 12 {
                c.day_first += 1;
            } else if b > 12 && a <= 12 {
                c.month_first += 1;
            } else if a != b && a <= 12 && b <= 12 {
                c.ambiguous += 1;
            }
        }
    }

    fn total(&self) -> OrderCounts {
        self.groups
            .values()
            .fold(OrderCounts::default(), |acc, c| acc.plus(*c))
    }

    /// Whether the file writes such dates in one notation only (ignoring
    /// dates whose leading-zero habit cannot be seen).
    fn single_notation(&self) -> bool {
        let mut kinds = std::collections::BTreeSet::new();
        for (st, c) in &self.groups {
            if c.seen > 0 {
                kinds.insert((st.sep, st.year_digits));
            }
        }
        let padded = self
            .groups
            .iter()
            .any(|(st, c)| st.pad == Pad::Padded && c.seen > 0);
        let unpadded = self
            .groups
            .iter()
            .any(|(st, c)| st.pad == Pad::Unpadded && c.seen > 0);
        kinds.len() <= 1 && !(padded && unpadded)
    }

    /// The counts that apply to a date written in `style`.
    pub fn counts_for(&self, style: Style) -> OrderCounts {
        if self.single_notation() {
            return self.total();
        }
        // Several notations in one file: only dates written exactly this
        // way count, and a date whose leading-zero habit cannot be seen
        // belongs to no group.
        if style.pad == Pad::Unknown {
            return OrderCounts::default();
        }
        self.groups.get(&style).copied().unwrap_or_default()
    }

    /// The decision for one parsed value.
    pub fn decide_for(&self, p: &ParsedTs) -> OrderDecision {
        match p.date {
            DateForm::Certain { .. } => OrderDecision::NotNeeded,
            DateForm::Slash { a, b, style, .. } => {
                let d = self.counts_for(style).decide();
                if d == OrderDecision::NotNeeded && a != b {
                    OrderDecision::Unresolved
                } else {
                    d
                }
            }
        }
    }

    /// The decision when the whole file is taken as one notation.
    pub fn decide(&self) -> OrderDecision {
        self.total().decide()
    }

    /// One line for the report, or `None` when the file has no such dates.
    pub fn describe(&self) -> Option<String> {
        let t = self.total();
        if t.seen == 0 {
            return None;
        }
        let line = |name: &str, c: &OrderCounts| {
            format!(
                "{name} (day-first evidence {}, month-first evidence {}, undecidable {})",
                c.day_first, c.month_first, c.ambiguous
            )
        };
        if self.single_notation() {
            return Some(line(t.decide().name(), &t));
        }
        let mut parts = vec!["several_notations".to_string()];
        for (st, c) in &self.groups {
            if c.seen == 0 {
                continue;
            }
            let how = match st.pad {
                Pad::Padded => "leading zeros",
                Pad::Unpadded => "no leading zeros",
                Pad::Unknown => "two-digit day and month",
            };
            let d = self.counts_for(*st).decide();
            parts.push(format!(
                "[{}{}{}-digit year, {how}: {}]",
                st.sep,
                st.sep,
                st.year_digits,
                line(
                    if d == OrderDecision::NotNeeded {
                        "self_evident_only"
                    } else {
                        d.name()
                    },
                    c
                )
            ));
        }
        Some(parts.join(" "))
    }
}

/// Outcome of turning a cell into an instant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Resolved {
    /// Exact UTC instant, seconds since the Unix epoch.
    Exact(i64),
    /// Not exact. The calendar date is given when it is certain.
    Problem(DateProblem, Option<NaiveDate>),
}

impl Resolved {
    /// The instant if exact.
    pub fn exact(self) -> Option<i64> {
        match self {
            Resolved::Exact(t) => Some(t),
            Resolved::Problem(..) => None,
        }
    }
}

const MONTHS: [&str; 12] = [
    "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
];

fn month_from_name(s: &str) -> Option<u32> {
    let l = s.to_ascii_lowercase();
    let l = l.trim_end_matches('.');
    if l.len() < 3 {
        return None;
    }
    const FULL: [&str; 12] = [
        "january",
        "february",
        "march",
        "april",
        "may",
        "june",
        "july",
        "august",
        "september",
        "october",
        "november",
        "december",
    ];
    for (i, m) in MONTHS.iter().enumerate() {
        if l == *m || l == FULL[i] || (l == "sept" && i == 8) {
            return Some(i as u32 + 1);
        }
    }
    None
}

fn year_from(s: &str) -> Option<i32> {
    let v: i32 = s.parse().ok()?;
    match s.len() {
        4 => Some(v),
        // Two-digit years: 70-99 are 19xx, 00-69 are 20xx.
        2 => Some(if v >= 70 { 1900 + v } else { 2000 + v }),
        _ => None,
    }
}

fn all_digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

/// Strip surrounding whitespace, invisible characters and wrapping quotes.
pub fn clean_cell(s: &str) -> &str {
    let is_junk = |c: char| {
        c.is_whitespace()
            || matches!(
                c,
                '\u{FEFF}' | '\u{200B}' | '\u{200C}' | '\u{200D}' | '\u{2060}' | '\u{00A0}'
            )
    };
    let mut t = s.trim_matches(is_junk);
    loop {
        let before = t;
        for (open, close) in [
            ('"', '"'),
            ('\u{201C}', '\u{201D}'),
            ('\u{2018}', '\u{2019}'),
            ('\'', '\''),
        ] {
            if t.len() >= open.len_utf8() + close.len_utf8()
                && t.starts_with(open)
                && t.ends_with(close)
            {
                t = t[open.len_utf8()..t.len() - close.len_utf8()].trim_matches(is_junk);
            }
        }
        // Excel text guards: ="00123" and a leading apostrophe.
        if let Some(inner) = t.strip_prefix("=\"").and_then(|x| x.strip_suffix('"')) {
            t = inner;
        }
        if t == before {
            break;
        }
    }
    t
}

/// Time of day, its precision, whether a non-zero fraction was written,
/// and the unparsed rest.
type ParsedTime<'a> = ((u32, u32, u32), Precision, bool, &'a str);

fn parse_time(s: &str) -> Option<ParsedTime<'_>> {
    // H:MM[:SS[.frac]] [AM|PM] rest
    let bytes = s.as_bytes();
    let mut i = 0;
    let num = |i: &mut usize, max: usize| -> Option<u32> {
        let st = *i;
        while *i < bytes.len() && bytes[*i].is_ascii_digit() && *i - st < max {
            *i += 1;
        }
        if *i == st {
            None
        } else {
            s[st..*i].parse().ok()
        }
    };
    let mut h = num(&mut i, 2)?;
    if i >= bytes.len() || bytes[i] != b':' {
        return None;
    }
    i += 1;
    let st = i;
    let m = num(&mut i, 2)?;
    if i - st != 2 {
        return None;
    }
    let mut sec = 0;
    let mut precision = Precision::Minute;
    let mut subsecond = false;
    if i < bytes.len() && bytes[i] == b':' {
        i += 1;
        let st = i;
        sec = num(&mut i, 2)?;
        if i - st != 2 {
            return None;
        }
        precision = Precision::Second;
        if i < bytes.len() && (bytes[i] == b'.' || bytes[i] == b',') {
            let st = i + 1;
            let mut j = st;
            while j < bytes.len() && bytes[j].is_ascii_digit() {
                j += 1;
            }
            if j == st {
                return None;
            }
            subsecond = s[st..j].bytes().any(|b| b != b'0');
            i = j;
        }
    }
    let mut rest = s[i..].trim_start();
    let up = rest.to_ascii_uppercase();
    for (tag, pm) in [("AM", false), ("PM", true), ("A.M.", false), ("P.M.", true)] {
        if up.starts_with(tag) {
            let after = &rest[tag.len()..];
            if after
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphabetic())
            {
                continue;
            }
            if !(1..=12).contains(&h) {
                return None;
            }
            h = if pm { (h % 12) + 12 } else { h % 12 };
            rest = after.trim_start();
            break;
        }
    }
    if h > 23 || m > 59 || sec > 59 {
        return None;
    }
    Some(((h, m, sec), precision, subsecond, rest))
}

fn parse_zone(s: &str) -> Option<Zone> {
    let t = s.trim();
    if t.is_empty() {
        return Some(Zone::Naive);
    }
    let up = t.to_ascii_uppercase();
    let fixed = |h: i32| Some(Zone::Offset(h * 3600));
    match up.as_str() {
        "Z" | "UTC" | "GMT" | "+00:00" | "(UTC)" | "UT" => return Some(Zone::Offset(0)),
        "EST" => return fixed(-5),
        "EDT" => return fixed(-4),
        "PST" => return fixed(-8),
        "PDT" => return fixed(-7),
        "MDT" => return fixed(-6),
        "CDT" => return fixed(-5),
        "ET" => return Some(Zone::Named(chrono_tz::America::New_York)),
        "PT" => return Some(Zone::Named(chrono_tz::America::Los_Angeles)),
        _ => {}
    }
    // "+0000 UTC": an offset followed by a zone name that says the same.
    if let Some((off, name)) = up.split_once(' ') {
        let a = parse_zone(off)?;
        let b = parse_zone(name)?;
        return if a == b && matches!(a, Zone::Offset(_)) {
            Some(a)
        } else {
            None
        };
    }
    let body = up
        .strip_prefix("UTC")
        .or_else(|| up.strip_prefix("GMT"))
        .unwrap_or(&up)
        .trim();
    let (sign, digits) = match body.as_bytes().first()? {
        b'+' => (1, &body[1..]),
        b'-' => (-1, &body[1..]),
        _ => return None,
    };
    let (hh, mm) = if let Some((h, m)) = digits.split_once(':') {
        (h, m)
    } else if digits.len() == 4 {
        (&digits[..2], &digits[2..])
    } else {
        return None;
    };
    if !all_digits(hh) || !all_digits(mm) || hh.len() > 2 || mm.len() != 2 {
        return None;
    }
    let h: i32 = hh.parse().ok()?;
    let m: i32 = mm.parse().ok()?;
    if h > 14 || m > 59 {
        return None;
    }
    Some(Zone::Offset(sign * (h * 3600 + m * 60)))
}

fn split3(s: &str) -> Option<(&str, &str, &str, char)> {
    for sep in ['/', '-', '.'] {
        let mut it = s.split(sep);
        if let (Some(a), Some(b), Some(c), None) = (it.next(), it.next(), it.next(), it.next()) {
            return Some((a, b, c, sep));
        }
    }
    None
}

/// Understand the text of a timestamp cell.
pub fn parse_ts(raw: &str) -> Result<ParsedTs, DateProblem> {
    let s = clean_cell(raw);
    if s.is_empty() {
        return Err(DateProblem::Empty);
    }
    if !s.is_ascii() || s.len() > 64 {
        return Err(DateProblem::Unparseable);
    }
    // Spreadsheet serial such as 45720 or 45720.5.
    if s.bytes().all(|b| b.is_ascii_digit() || b == b'.')
        && s.bytes().filter(|b| *b == b'.').count() <= 1
    {
        return Err(if s.len() >= 4 && s.len() <= 12 {
            DateProblem::ExcelSerial
        } else {
            DateProblem::Unparseable
        });
    }
    // Find where the date part ends.
    let (date_part, time_part): (String, &str) = split_date_time(s)?;
    let date = parse_date(&date_part)?;
    let time_part = time_part.trim();
    let time_part = time_part
        .strip_prefix("at ")
        .or_else(|| time_part.strip_prefix("AT "))
        .unwrap_or(time_part);
    if time_part.is_empty() {
        return Ok(ParsedTs {
            date,
            hms: (0, 0, 0),
            precision: Precision::Date,
            zone: Zone::Naive,
            subsecond: false,
        });
    }
    let (hms, precision, subsecond, rest) =
        parse_time(time_part).ok_or(DateProblem::Unparseable)?;
    let zone = parse_zone(rest).ok_or(DateProblem::Unparseable)?;
    Ok(ParsedTs {
        date,
        hms,
        precision,
        zone,
        subsecond,
    })
}

fn split_date_time(s: &str) -> Result<(String, &str), DateProblem> {
    let b = s.as_bytes();
    // ISO: YYYY-MM-DD followed by T or space.
    if b.len() >= 10 && b[..4].iter().all(u8::is_ascii_digit) && !b[4].is_ascii_digit() {
        let mut end = 0;
        let mut parts = 0;
        let mut i = 0;
        while i < b.len() {
            if b[i].is_ascii_digit() {
                i += 1;
                continue;
            }
            if parts < 2 && matches!(b[i], b'-' | b'/' | b'.') {
                parts += 1;
                i += 1;
                continue;
            }
            break;
        }
        if parts == 2 {
            end = i;
        }
        if end > 0 {
            let rest = &s[end..];
            let rest = rest
                .strip_prefix('T')
                .or_else(|| rest.strip_prefix('t'))
                .unwrap_or(rest);
            if !rest.is_empty() && !s[end..].starts_with(['T', 't', ' ']) {
                return Err(DateProblem::Unparseable);
            }
            return Ok((s[..end].to_string(), rest));
        }
    }
    // Otherwise the time starts at the first token containing ':'.
    let mut date_tokens: Vec<&str> = Vec::new();
    let mut offset = 0;
    let mut time_start = s.len();
    for tok in s.split(' ') {
        if tok.contains(':') {
            time_start = offset;
            break;
        }
        if !tok.is_empty() {
            date_tokens.push(tok);
        }
        offset += tok.len() + 1;
    }
    let time = if time_start < s.len() {
        &s[time_start..]
    } else {
        ""
    };
    Ok((date_tokens.join(" "), time))
}

fn parse_date(s: &str) -> Result<DateForm, DateProblem> {
    let s = s.trim().trim_end_matches(',');
    // Numeric with separators.
    if !s.contains(' ')
        && let Some((a, b, c, _sep)) = split3(s)
    {
        if all_digits(a) && a.len() == 4 && all_digits(b) && all_digits(c) {
            if b.len() > 2 || c.len() > 2 {
                return Err(DateProblem::Unparseable);
            }
            return Ok(DateForm::Certain {
                y: a.parse().map_err(|_| DateProblem::Unparseable)?,
                m: b.parse().map_err(|_| DateProblem::Unparseable)?,
                d: c.parse().map_err(|_| DateProblem::Unparseable)?,
            });
        }
        if all_digits(a) && all_digits(c) && !all_digits(b) {
            // 04-Mar-2025
            let m = month_from_name(b).ok_or(DateProblem::Unparseable)?;
            let y = year_from(c).ok_or(DateProblem::Unparseable)?;
            if a.len() > 2 {
                return Err(DateProblem::Unparseable);
            }
            return Ok(DateForm::Certain {
                y,
                m,
                d: a.parse().map_err(|_| DateProblem::Unparseable)?,
            });
        }
        if all_digits(a) && all_digits(b) && all_digits(c) && a.len() <= 2 && b.len() <= 2 {
            // 25-03-04 could be year-month-day; refuse rather than guess.
            if _sep == '-' && c.len() == 2 {
                return Err(DateProblem::Unparseable);
            }
            let y = year_from(c).ok_or(DateProblem::Unparseable)?;
            let zero = |x: &str| x.len() == 2 && x.starts_with('0');
            let pad = if zero(a) || zero(b) {
                if a.len() == 1 || b.len() == 1 {
                    Pad::Unknown
                } else {
                    Pad::Padded
                }
            } else if a.len() == 1 || b.len() == 1 {
                Pad::Unpadded
            } else {
                Pad::Unknown
            };
            return Ok(DateForm::Slash {
                a: a.parse().map_err(|_| DateProblem::Unparseable)?,
                b: b.parse().map_err(|_| DateProblem::Unparseable)?,
                y,
                style: Style {
                    sep: _sep,
                    year_digits: c.len() as u8,
                    pad,
                },
            });
        }
        return Err(DateProblem::Unparseable);
    }
    // Month names: "Mar 4, 2025", "4 Mar 2025", "March 4 2025".
    let toks: Vec<&str> = s.split([' ', ',']).filter(|t| !t.is_empty()).collect();
    if toks.len() == 3 {
        let strip_ord = |t: &str| -> String {
            let l = t.to_ascii_lowercase();
            for suf in ["st", "nd", "rd", "th"] {
                if let Some(x) = l.strip_suffix(suf)
                    && all_digits(x)
                {
                    return x.to_string();
                }
            }
            l
        };
        let (mi, di) = if month_from_name(toks[0]).is_some() {
            (0, 1)
        } else if month_from_name(toks[1]).is_some() {
            (1, 0)
        } else {
            return Err(DateProblem::Unparseable);
        };
        let m = month_from_name(toks[mi]).ok_or(DateProblem::Unparseable)?;
        let d = strip_ord(toks[di]);
        if !all_digits(&d) || d.len() > 2 || toks[2].len() != 4 {
            return Err(DateProblem::Unparseable);
        }
        return Ok(DateForm::Certain {
            y: year_from(toks[2]).ok_or(DateProblem::Unparseable)?,
            m,
            d: d.parse().map_err(|_| DateProblem::Unparseable)?,
        });
    }
    Err(DateProblem::Unparseable)
}

/// Calendar date of a parsed value under a file-wide order decision.
pub fn civil_date(p: &ParsedTs, order: OrderDecision) -> Result<NaiveDate, DateProblem> {
    let (y, m, d) = match p.date {
        DateForm::Certain { y, m, d } => (y, m, d),
        DateForm::Slash { a, b, y, .. } => {
            if a > 12 && b > 12 {
                return Err(DateProblem::InvalidDate);
            }
            if a == b {
                (y, a, a)
            } else if a > 12 {
                // Self-evident day first.
                if order == OrderDecision::MonthFirst {
                    return Err(DateProblem::AmbiguousDayMonth);
                }
                (y, b, a)
            } else if b > 12 {
                if order == OrderDecision::DayFirst {
                    return Err(DateProblem::AmbiguousDayMonth);
                }
                (y, a, b)
            } else {
                match order {
                    OrderDecision::MonthFirst => (y, a, b),
                    OrderDecision::DayFirst => (y, b, a),
                    _ => return Err(DateProblem::AmbiguousDayMonth),
                }
            }
        }
    };
    if !(1970..=2200).contains(&y) {
        return Err(DateProblem::InvalidDate);
    }
    NaiveDate::from_ymd_opt(y, m, d).ok_or(DateProblem::InvalidDate)
}

/// Turn a cell into an exact instant, or say exactly why not.
pub fn resolve(raw: &str, order: OrderDecision, naive_tz: Option<Tz>) -> Resolved {
    let p = match parse_ts(raw) {
        Ok(p) => p,
        Err(e) => return Resolved::Problem(e, None),
    };
    resolve_parsed(&p, order, naive_tz)
}

/// As [`resolve`], with the day/month decision taken from the evidence of
/// the file, for the notation this value is written in.
pub fn resolve_in(raw: &str, ev: &OrderEvidence, naive_tz: Option<Tz>) -> Resolved {
    let p = match parse_ts(raw) {
        Ok(p) => p,
        Err(e) => return Resolved::Problem(e, None),
    };
    resolve_parsed(&p, ev.decide_for(&p), naive_tz)
}

/// As [`resolve`], for an already parsed value.
pub fn resolve_parsed(p: &ParsedTs, order: OrderDecision, naive_tz: Option<Tz>) -> Resolved {
    let date = match civil_date(p, order) {
        Ok(d) => d,
        Err(e) => return Resolved::Problem(e, None),
    };
    match p.precision {
        Precision::Date => return Resolved::Problem(DateProblem::DateOnly, Some(date)),
        Precision::Minute => return Resolved::Problem(DateProblem::NoSeconds, Some(date)),
        Precision::Second => {}
    }
    if p.subsecond {
        return Resolved::Problem(DateProblem::SubSecond, Some(date));
    }
    let Some(local) = date.and_hms_opt(p.hms.0, p.hms.1, p.hms.2) else {
        return Resolved::Problem(DateProblem::InvalidDate, None);
    };
    let named = |tz: Tz| match tz.from_local_datetime(&local) {
        LocalResult::Single(dt) => Resolved::Exact(dt.timestamp()),
        LocalResult::Ambiguous(..) => Resolved::Problem(DateProblem::DstAmbiguous, None),
        LocalResult::None => Resolved::Problem(DateProblem::DstGap, None),
    };
    match p.zone {
        Zone::Offset(off) => Resolved::Exact(local.and_utc().timestamp() - off as i64),
        Zone::Named(tz) => named(tz),
        Zone::Naive => match naive_tz {
            Some(tz) => named(tz),
            None => Resolved::Problem(DateProblem::NaiveNoZone, Some(date)),
        },
    }
}

/// The calendar dates a cell could mean, whatever the day/month order:
/// one for an unambiguous date, two for `3/4/25`, none if unreadable.
pub fn calendar_candidates(raw: &str) -> [Option<NaiveDate>; 2] {
    let Ok(p) = parse_ts(raw) else {
        return [None, None];
    };
    let mut both = [
        civil_date(&p, OrderDecision::MonthFirst).ok(),
        civil_date(&p, OrderDecision::DayFirst).ok(),
    ];
    // Same set, same value: 3/4 and 4/3 are the same pair of possibilities.
    both.sort();
    if both[0] == both[1] {
        both[0] = None;
    }
    both
}

/// Format an instant as RFC 3339 UTC (`2025-03-04T15:30:00Z`).
pub fn fmt_utc(t: i64) -> String {
    match chrono::DateTime::from_timestamp(t, 0) {
        Some(dt) => dt.format("%Y-%m-%dT%H:%M:%SZ").to_string(),
        None => format!("@{t}"),
    }
}

/// Parse the RFC 3339 UTC form written by [`fmt_utc`].
pub fn parse_utc(s: &str) -> Option<i64> {
    resolve(s, OrderDecision::NotNeeded, None).exact()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ex(s: &str) -> Option<i64> {
        resolve(s, OrderDecision::NotNeeded, None).exact()
    }

    #[test]
    fn iso_forms_agree() {
        let t = 1741102200; // 2025-03-04T15:30:00Z
        for s in [
            "2025-03-04T15:30:00Z",
            "2025-03-04 15:30:00 UTC",
            "2025-03-04T17:30:00+02:00",
            "2025-03-04 10:30:00 -0500",
            "2025-03-04T15:30:00.000Z",
            "2025/03/04 15:30:00 GMT",
            "Mar 4, 2025 3:30:00 PM UTC",
            "4 March 2025 15:30:00 Z",
            "04-Mar-2025 15:30:00 +00:00",
            "2025-03-04 10:30:00 EST",
            "2025-03-04 15:30:00 +0000 UTC",
            "2025-03-04 10:30:00 -0500 EST",
        ] {
            assert_eq!(ex(s), Some(t), "{s}");
        }
        assert_eq!(fmt_utc(t), "2025-03-04T15:30:00Z");
    }

    #[test]
    fn coarse_and_naive_are_not_exact() {
        assert_eq!(
            resolve("2025-03-04", OrderDecision::NotNeeded, None),
            Resolved::Problem(DateProblem::DateOnly, NaiveDate::from_ymd_opt(2025, 3, 4))
        );
        assert!(matches!(
            resolve("2025-03-04 00:00", OrderDecision::NotNeeded, None),
            Resolved::Problem(DateProblem::NoSeconds, _)
        ));
        assert!(matches!(
            resolve("2025-03-04 15:30:00", OrderDecision::NotNeeded, None),
            Resolved::Problem(DateProblem::NaiveNoZone, _)
        ));
        assert!(matches!(
            resolve("45720.5", OrderDecision::NotNeeded, None),
            Resolved::Problem(DateProblem::ExcelSerial, _)
        ));
    }

    #[test]
    fn naive_with_zone_and_dst() {
        let ny = Some(chrono_tz::America::New_York);
        assert_eq!(
            resolve("2025-03-04 10:30:00", OrderDecision::NotNeeded, ny).exact(),
            Some(1741102200)
        );
        assert!(matches!(
            resolve("2025-11-02 01:30:00", OrderDecision::NotNeeded, ny),
            Resolved::Problem(DateProblem::DstAmbiguous, _)
        ));
        assert!(matches!(
            resolve("2025-03-09 02:30:00", OrderDecision::NotNeeded, ny),
            Resolved::Problem(DateProblem::DstGap, _)
        ));
    }

    #[test]
    fn slash_order() {
        let s = "3/4/25 15:30:00 UTC";
        assert!(matches!(
            resolve(s, OrderDecision::Unresolved, None),
            Resolved::Problem(DateProblem::AmbiguousDayMonth, _)
        ));
        assert_eq!(
            resolve(s, OrderDecision::MonthFirst, None).exact(),
            Some(1741102200)
        );
        assert_eq!(
            resolve("4/3/2025 15:30:00 UTC", OrderDecision::DayFirst, None).exact(),
            Some(1741102200)
        );
        assert_eq!(
            resolve("3/3/2025 15:30:00 UTC", OrderDecision::Unresolved, None).exact(),
            ex("2025-03-03T15:30:00Z")
        );
        assert!(matches!(
            resolve("13/4/2025 15:30:00 UTC", OrderDecision::MonthFirst, None),
            Resolved::Problem(DateProblem::AmbiguousDayMonth, _)
        ));
        let mut ev = OrderEvidence::default();
        ev.add(&parse_ts("3/4/25").unwrap());
        assert_eq!(ev.decide(), OrderDecision::Unresolved);
        ev.add(&parse_ts("25/12/24").unwrap());
        assert_eq!(ev.decide(), OrderDecision::DayFirst);
        ev.add(&parse_ts("12/25/24").unwrap());
        assert_eq!(ev.decide(), OrderDecision::Conflict);
    }

    #[test]
    fn evidence_does_not_cross_notations() {
        // Padded dates are day-first; the unpadded date is written by
        // another hand and nothing in its own notation settles it.
        let mut ev = OrderEvidence::default();
        for s in [
            "22/08/2026 10:00:00 UTC",
            "05/03/2026 10:00:00 UTC",
            "4/1/2027 02:11:30 UTC",
        ] {
            ev.add(&parse_ts(s).unwrap());
        }
        assert_eq!(
            resolve_in("05/03/2026 10:00:00 UTC", &ev, None).exact(),
            ex("2026-03-05T10:00:00Z")
        );
        assert!(matches!(
            resolve_in("4/1/2027 02:11:30 UTC", &ev, None),
            Resolved::Problem(DateProblem::AmbiguousDayMonth, _)
        ));
        assert!(ev.describe().unwrap().starts_with("several_notations"));
        // One notation: a two-digit day settles it for all.
        let mut ev = OrderEvidence::default();
        for s in ["25/12/2026 10:00:00 UTC", "4/3/2027 02:11:30 UTC"] {
            ev.add(&parse_ts(s).unwrap());
        }
        assert_eq!(
            resolve_in("4/3/2027 02:11:30 UTC", &ev, None).exact(),
            ex("2027-03-04T02:11:30Z")
        );
        assert!(ev.describe().unwrap().starts_with("day_first"));
    }

    /// Known limit, stated here so that it stays visible: a file that mixes
    /// both orders in the same notation, where only one order happens to
    /// have a self-evident date, is read in that order throughout.
    #[test]
    fn known_limit_both_orders_in_one_notation() {
        let mut ev = OrderEvidence::default();
        for s in ["22/8/2026 10:00:00 UTC", "4/1/2027 02:11:30 UTC"] {
            ev.add(&parse_ts(s).unwrap());
        }
        // If the second row was written month-first (1 April), this is wrong.
        assert_eq!(
            resolve_in("4/1/2027 02:11:30 UTC", &ev, None).exact(),
            ex("2027-01-04T02:11:30Z")
        );
    }

    #[test]
    fn garbage() {
        for s in [
            "",
            "soon",
            "2025-13-45T00:00:00Z",
            "2025-02-30T00:00:00Z",
            "99/99/99",
            "2025-03-04T15:30:00+0",
            "2025-03-0",
        ] {
            assert!(ex(s).is_none(), "{s}");
        }
    }
}
