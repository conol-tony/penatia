//! Calendar dates (`Day`), calendar months (`Month`), and clock helpers.

use std::fmt;

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use time::{Date, Duration, Month as TimeMonth, OffsetDateTime, UtcOffset};

/// Earliest year accepted as input. No bank record is older, and PostgreSQL has
/// no year 0.
pub const MIN_YEAR: i32 = 1900;
const YEAR_TOO_EARLY: &str = "year must be 1900 or later";
/// The last month there is: the calendar ends with the year 9999.
const LAST_MONTH: Month = Month {
    year: 9999,
    month: 12,
};

/// Calendar date `"YYYY-MM-DD"`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Day(Date);

impl Day {
    pub fn from_ymd(year: i32, month: u8, day: u8) -> Result<Self, &'static str> {
        let m = TimeMonth::try_from(month).map_err(|_| "invalid month")?;
        let d = Date::from_calendar_date(year, m, day).map_err(|_| "invalid date")?;
        Ok(Self(d))
    }

    pub fn parse(s: &str) -> Result<Self, &'static str> {
        let bytes = s.as_bytes();
        if bytes.len() != 10 || bytes[4] != b'-' || bytes[7] != b'-' {
            return Err("expected YYYY-MM-DD");
        }
        if !bytes[0..4].iter().all(u8::is_ascii_digit)
            || !bytes[5..7].iter().all(u8::is_ascii_digit)
            || !bytes[8..10].iter().all(u8::is_ascii_digit)
        {
            return Err("expected YYYY-MM-DD");
        }
        let year: i32 = s[0..4].parse().map_err(|_| "invalid year")?;
        let month: u8 = s[5..7].parse().map_err(|_| "invalid month")?;
        let day: u8 = s[8..10].parse().map_err(|_| "invalid day")?;
        if year < MIN_YEAR {
            return Err(YEAR_TOO_EARLY);
        }
        Self::from_ymd(year, month, day)
    }

    pub const fn year(self) -> i32 {
        self.0.year()
    }

    pub const fn month_num(self) -> u8 {
        self.0.month() as u8
    }

    pub const fn day(self) -> u8 {
        self.0.day()
    }

    pub const fn month(self) -> Month {
        Month {
            year: self.0.year(),
            month: self.0.month() as u8,
        }
    }

    /// Stops at the first or last day there is.
    pub fn add_days(self, delta: i64) -> Self {
        Self(self.0.saturating_add(Duration::days(delta)))
    }

    /// Stops at the first or last day there is.
    pub fn sub_days(self, delta: i64) -> Self {
        Self(self.0.saturating_sub(Duration::days(delta)))
    }

    /// Number of calendar days `self - other`.
    pub fn days_since(self, other: Self) -> i64 {
        (self.0 - other.0).whole_days()
    }

    /// Inclusive range of days `[from, to]`.
    pub fn range_inclusive(from: Self, to: Self) -> Vec<Self> {
        if from > to {
            return Vec::new();
        }
        // Count the days: after the last supported day there is no next one, so a
        // loop that steps until it passes `to` would never end.
        (0..=to.days_since(from))
            .map(|n| from.add_days(n))
            .collect()
    }

    pub fn try_from_utc_millis(ms: i64) -> Result<Self, &'static str> {
        let nanos = i128::from(ms)
            .checked_mul(1_000_000)
            .ok_or("timestamp overflow")?;
        let dt = OffsetDateTime::from_unix_timestamp_nanos(nanos)
            .map_err(|_| "timestamp out of range")?;
        Ok(Self(dt.date()))
    }

    pub fn try_from_local_millis(ms: i64, offset_minutes: i32) -> Result<Self, &'static str> {
        let nanos = i128::from(ms)
            .checked_mul(1_000_000)
            .ok_or("timestamp overflow")?;
        let dt = OffsetDateTime::from_unix_timestamp_nanos(nanos)
            .map_err(|_| "timestamp out of range")?;
        let secs = offset_minutes
            .checked_mul(60)
            .ok_or("utc offset overflow")?;
        let off = UtcOffset::from_whole_seconds(secs).map_err(|_| "invalid utc offset")?;
        Ok(Self(dt.to_offset(off).date()))
    }

    pub fn from_utc_millis(ms: i64) -> Self {
        Self::try_from_utc_millis(ms).unwrap_or(Self(OffsetDateTime::UNIX_EPOCH.date()))
    }

    pub fn from_local_millis(ms: i64, offset_minutes: i32) -> Self {
        Self::try_from_local_millis(ms, offset_minutes)
            .unwrap_or(Self(OffsetDateTime::UNIX_EPOCH.date()))
    }
}

impl fmt::Display for Day {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{:04}-{:02}-{:02}",
            self.year(),
            self.month_num(),
            self.day()
        )
    }
}

impl Serialize for Day {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for Day {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        Self::parse(&s).map_err(serde::de::Error::custom)
    }
}

/// Calendar month `"YYYY-MM"`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Month {
    pub year: i32,
    pub month: u8,
}

impl Month {
    pub fn from_ym(year: i32, month: u8) -> Result<Self, &'static str> {
        if !(1..=12).contains(&month) {
            return Err("invalid month");
        }
        Ok(Self { year, month })
    }

    pub fn parse(s: &str) -> Result<Self, &'static str> {
        let bytes = s.as_bytes();
        if bytes.len() != 7 || bytes[4] != b'-' {
            return Err("expected YYYY-MM");
        }
        if !bytes[0..4].iter().all(u8::is_ascii_digit)
            || !bytes[5..7].iter().all(u8::is_ascii_digit)
        {
            return Err("expected YYYY-MM");
        }
        let year: i32 = s[0..4].parse().map_err(|_| "invalid year")?;
        let month: u8 = s[5..7].parse().map_err(|_| "invalid month")?;
        if year < MIN_YEAR {
            return Err(YEAR_TOO_EARLY);
        }
        Self::from_ym(year, month)
    }

    pub fn first_day(self) -> Day {
        Day::from_ymd(self.year, self.month, 1).expect("valid month")
    }

    pub fn days_in_month(self) -> u8 {
        let m = TimeMonth::try_from(self.month).expect("valid month");
        m.length(self.year)
    }

    pub fn last_day(self) -> Day {
        Day::from_ymd(self.year, self.month, self.days_in_month()).expect("valid month")
    }

    pub fn prev(self) -> Self {
        if self.month == 1 {
            Self {
                year: self.year - 1,
                month: 12,
            }
        } else {
            Self {
                year: self.year,
                month: self.month - 1,
            }
        }
    }

    /// Stops at the last month there is.
    pub fn next(self) -> Self {
        if self >= LAST_MONTH {
            LAST_MONTH
        } else if self.month == 12 {
            Self {
                year: self.year + 1,
                month: 1,
            }
        } else {
            Self {
                year: self.year,
                month: self.month + 1,
            }
        }
    }

    /// The months from `from` through `to`, ascending.
    pub fn range_inclusive(from: Self, to: Self) -> Vec<Self> {
        let count = usize::try_from(to.months_since(from) + 1).unwrap_or(0);
        std::iter::successors(Some(from), |m| Some(m.next()))
            .take(count)
            .collect()
    }

    /// Number of months `self - other`.
    pub fn months_since(self, other: Self) -> i32 {
        (self.year - other.year) * 12 + (i32::from(self.month) - i32::from(other.month))
    }

    /// Clamp a day-of-month into this month (e.g. 31 in April -> 30).
    pub fn clamped_day(self, dom: u8) -> Day {
        let d = dom.min(self.days_in_month()).max(1);
        Day::from_ymd(self.year, self.month, d).expect("valid clamped day")
    }
}

impl fmt::Display for Month {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:04}-{:02}", self.year, self.month)
    }
}

impl Serialize for Month {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for Month {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        Self::parse(&s).map_err(serde::de::Error::custom)
    }
}

/// Format Unix milliseconds as RFC 3339 UTC string for SQL `timestamptz` binds.
pub fn format_utc_rfc3339(ms: i64) -> String {
    let dt = OffsetDateTime::from_unix_timestamp_nanos(i128::from(ms) * 1_000_000)
        .unwrap_or(OffsetDateTime::UNIX_EPOCH);
    dt.format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_else(|_| "1970-01-01T00:00:00Z".to_owned())
}

/// Parse an ISO-8601 / RFC 3339 timestamp string into Unix milliseconds.
pub fn parse_rfc3339_millis(s: &str) -> Option<i64> {
    parse_rfc3339_nanos(s).and_then(nanos_to_millis)
}

/// Parse an RFC 3339 timestamp into Unix nanoseconds, the precision it can carry.
pub fn parse_rfc3339_nanos(s: &str) -> Option<i128> {
    OffsetDateTime::parse(s, &time::format_description::well_known::Rfc3339)
        .ok()
        .map(OffsetDateTime::unix_timestamp_nanos)
}

pub const NANOS_PER_MILLI: i128 = 1_000_000;

/// The millisecond in which this instant lies.
pub fn nanos_to_millis(nanos: i128) -> Option<i64> {
    i64::try_from(nanos.div_euclid(NANOS_PER_MILLI)).ok()
}

/// Parse a `DD Mon YYYY` (English 3-letter month) or `YYYY-MM-DD` date string.
pub fn parse_dbs_date(s: &str) -> Result<Day, &'static str> {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return Err("missing date");
    }
    if trimmed.len() == 10 && trimmed.as_bytes()[4] == b'-' {
        return Day::parse(trimmed);
    }
    let parts: Vec<&str> = trimmed.split_whitespace().collect();
    if parts.len() != 3 {
        return Err("invalid date");
    }
    if parts[0].is_empty() || parts[0].len() > 2 || !parts[0].bytes().all(|b| b.is_ascii_digit()) {
        return Err("invalid date");
    }
    let day: u8 = parts[0].parse().map_err(|_| "invalid date")?;
    let month: u8 = match parts[1].to_ascii_lowercase().as_str() {
        "jan" => 1,
        "feb" => 2,
        "mar" => 3,
        "apr" => 4,
        "may" => 5,
        "jun" => 6,
        "jul" => 7,
        "aug" => 8,
        "sep" => 9,
        "oct" => 10,
        "nov" => 11,
        "dec" => 12,
        _ => return Err("invalid date"),
    };
    if parts[2].len() != 4 || !parts[2].bytes().all(|b| b.is_ascii_digit()) {
        return Err("invalid date");
    }
    let year: i32 = parts[2].parse().map_err(|_| "invalid date")?;
    if year < MIN_YEAR {
        return Err(YEAR_TOO_EARLY);
    }
    Day::from_ymd(year, month, day)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn day_and_month_basics() {
        let d = Day::parse("2026-12-28").unwrap();
        assert_eq!(d.to_string(), "2026-12-28");
        assert_eq!(d.month().to_string(), "2026-12");
        assert_eq!(d.month().days_in_month(), 31);
        assert_eq!(Month::parse("2024-02").unwrap().days_in_month(), 29);
        assert_eq!(Month::parse("2026-02").unwrap().days_in_month(), 28);
        assert_eq!(
            Month::parse("2026-01").unwrap().prev().to_string(),
            "2025-12"
        );
        assert_eq!(
            Month::parse("2025-12").unwrap().next().to_string(),
            "2026-01"
        );
        assert!(Day::parse("2026-2-5").is_err());
        assert!(Day::parse("2026-02-29").is_err());
    }

    #[test]
    fn utc_and_local_millis_dates() {
        let t = parse_rfc3339_millis("2025-06-15T18:30:00Z").unwrap();
        assert_eq!(Day::from_utc_millis(t).to_string(), "2025-06-15");
        assert_eq!(Day::from_local_millis(t, 480).to_string(), "2025-06-16");
        assert!(Day::try_from_local_millis(t, 99_999).is_err());
    }

    #[test]
    fn dbs_dates() {
        assert_eq!(
            parse_dbs_date("15 Jun 2025").unwrap().to_string(),
            "2025-06-15"
        );
        assert_eq!(
            parse_dbs_date("2025-06-15").unwrap().to_string(),
            "2025-06-15"
        );
        assert_eq!(parse_dbs_date("").unwrap_err(), "missing date");
        assert!(parse_dbs_date("+15 Jun 2025").is_err());
        assert!(parse_dbs_date("15 Jun +2025").is_err());
    }
}
