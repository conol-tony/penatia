//! Clock abstraction and UTC/local day-basis helpers.
//!
//! Production commands always use [`SystemClock`]. [`FixedClock`] is used only
//! by tests and the offline `examples/testbed.rs` runner.

use time::format_description::well_known::Rfc3339;
use time::{Date, Duration, Month, OffsetDateTime, PrimitiveDateTime, Time, UtcOffset};

/// Wall-clock source injected into the runner and store.
pub trait Clock: Send + Sync {
    fn now_utc(&self) -> OffsetDateTime;
}

/// Real system clock used by the production binary.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now_utc(&self) -> OffsetDateTime {
        OffsetDateTime::now_utc()
    }
}

/// Pinned clock for deterministic tests and the offline testbed.
#[derive(Debug, Clone, Copy)]
pub struct FixedClock(pub OffsetDateTime);

impl Clock for FixedClock {
    fn now_utc(&self) -> OffsetDateTime {
        self.0
    }
}

/// Parse a fixed UTC offset string like `"+08:00"`, `"-05:30"`, or `"Z"` into minutes.
pub fn parse_utc_offset_minutes(s: &str) -> Result<i32, String> {
    let s = s.trim();
    if s == "Z" || s == "z" {
        return Ok(0);
    }
    // Whole characters: the text comes from a file that a person edits.
    let chars: Vec<char> = s.chars().collect();
    let number =
        |tens: char, ones: char| Some((tens.to_digit(10)? * 10 + ones.to_digit(10)?).cast_signed());
    let parsed = match chars[..] {
        [sign @ ('+' | '-'), h1, h2, ':', m1, m2] => number(h1, h2)
            .zip(number(m1, m2))
            .map(|(hours, mins)| (if sign == '-' { -1 } else { 1 }, hours, mins)),
        _ => None,
    };
    let Some((sign, hours, mins)) = parsed else {
        return Err(format!(
            "invalid UTC offset '{s}': expected ±HH:MM (for example +08:00)"
        ));
    };
    if !(0..=14).contains(&hours) || !(0..=59).contains(&mins) || (hours == 14 && mins > 0) {
        return Err(format!("UTC offset '{s}' out of range (-14:00..=+14:00)"));
    }
    Ok(sign * (hours * 60 + mins))
}

/// Convert UTC instant to local date under a fixed UTC offset in minutes.
pub fn local_date(at_utc: OffsetDateTime, offset_minutes: i32) -> Date {
    let offset = UtcOffset::from_whole_seconds(offset_minutes * 60).unwrap_or(UtcOffset::UTC);
    at_utc.to_offset(offset).date()
}

/// Format a `Date` as `YYYY-MM-DD`.
pub fn format_date(d: Date) -> String {
    format!("{:04}-{:02}-{:02}", d.year(), u8::from(d.month()), d.day())
}

/// Parse a `YYYY-MM-DD` date strictly.
pub fn parse_date(s: &str) -> Result<Date, String> {
    let parts: Vec<&str> = s.trim().split('-').collect();
    if parts.len() != 3 || parts[0].len() != 4 || parts[1].len() != 2 || parts[2].len() != 2 {
        return Err(format!("invalid date '{s}': expected YYYY-MM-DD"));
    }
    let y: i32 = parts[0]
        .parse()
        .map_err(|_| format!("invalid year in '{s}'"))?;
    let m: u8 = parts[1]
        .parse()
        .map_err(|_| format!("invalid month in '{s}'"))?;
    let d: u8 = parts[2]
        .parse()
        .map_err(|_| format!("invalid day in '{s}'"))?;
    let month = Month::try_from(m).map_err(|_| format!("invalid month {m} in '{s}'"))?;
    Date::from_calendar_date(y, month, d).map_err(|e| format!("invalid date '{s}': {e}"))
}

/// Parse an RFC 3339 timestamp into a UTC `OffsetDateTime`.
pub fn parse_rfc3339(s: &str) -> Result<OffsetDateTime, String> {
    OffsetDateTime::parse(s.trim(), &Rfc3339)
        .map(|dt| dt.to_offset(UtcOffset::UTC))
        .map_err(|e| format!("invalid RFC 3339 timestamp '{s}': {e}"))
}

/// Format a UTC `OffsetDateTime` as RFC 3339 (`Z`).
pub fn format_rfc3339(dt: OffsetDateTime) -> String {
    dt.to_offset(UtcOffset::UTC)
        .format(&Rfc3339)
        .expect("RFC 3339 formatting of UTC OffsetDateTime never fails")
}

/// End of a calendar day in UTC (`23:59:59Z`) or at a fixed local offset converted to UTC.
pub fn end_of_day_utc(day: Date, offset_minutes: i32) -> OffsetDateTime {
    let offset = UtcOffset::from_whole_seconds(offset_minutes * 60).unwrap_or(UtcOffset::UTC);
    PrimitiveDateTime::new(day, Time::from_hms(23, 59, 59).expect("valid time"))
        .assume_offset(offset)
        .to_offset(UtcOffset::UTC)
}

/// Start of a UTC day (`00:00:00Z`).
pub fn start_of_utc_day(day: Date) -> OffsetDateTime {
    PrimitiveDateTime::new(day, Time::MIDNIGHT).assume_utc()
}

/// Enumerate every date from `from` to `to` inclusive.
pub fn date_range_inclusive(from: Date, to: Date) -> Vec<Date> {
    let mut out = Vec::new();
    let mut cur = from;
    while cur <= to {
        out.push(cur);
        cur = match cur.next_day() {
            Some(next) => next,
            None => break,
        };
    }
    out
}

/// Return `day - days`.
pub fn sub_days(day: Date, days: i64) -> Date {
    (start_of_utc_day(day) - Duration::days(days)).date()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utc_and_local_day_edges() {
        // 2026-12-27T22:30:00Z is 2026-12-28 06:30 in +08:00.
        let instant = parse_rfc3339("2026-12-27T22:30:00Z").unwrap();
        assert_eq!(format_date(instant.date()), "2026-12-27");
        assert_eq!(format_date(local_date(instant, 480)), "2026-12-28");

        // 2026-12-27T15:59:59Z is still 2026-12-27 23:59:59 in +08:00.
        let before_midnight = parse_rfc3339("2026-12-27T15:59:59Z").unwrap();
        assert_eq!(format_date(local_date(before_midnight, 480)), "2026-12-27");

        // 2026-12-27T16:00:00Z is 2026-12-28 00:00:00 in +08:00.
        let midnight = parse_rfc3339("2026-12-27T16:00:00Z").unwrap();
        assert_eq!(format_date(local_date(midnight, 480)), "2026-12-28");
    }

    #[test]
    fn offset_parsing() {
        assert_eq!(parse_utc_offset_minutes("+08:00").unwrap(), 480);
        assert_eq!(parse_utc_offset_minutes("-05:30").unwrap(), -330);
        assert_eq!(parse_utc_offset_minutes("Z").unwrap(), 0);
        assert_eq!(parse_utc_offset_minutes("+14:00").unwrap(), 840);
        for bad in [
            "东八", "+0八:0", "é8:00", "+08-00", "++8:00", "+8:000", "+08:+5", "+ 8:00", "+08:0",
            "08:00", "+14:01", "+15:00", "+08:60", "", "٠٨٠",
        ] {
            assert!(parse_utc_offset_minutes(bad).is_err(), "{bad}");
        }
        assert!(parse_utc_offset_minutes("08:00").is_err());
        assert!(parse_utc_offset_minutes("+15:00").is_err());
    }
}
