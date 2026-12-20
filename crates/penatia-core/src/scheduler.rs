//! Scheduler planning: which telemetry partitions to create and which to drop.
//!
//! Pure functions over dates. Running the DDL belongs to the database layer
//! (`penatia-store` creates today's and tomorrow's partitions and does not use
//! this plan yet; nothing drops partitions); `telemetry.ensure_partition` in the
//! migrations is the SQL side of [`PartitionPlan::create`].

use time::{Date, Duration, Month};

/// Raw telemetry is partitioned by day (DR-0009).
pub const PARTITION_PREFIX: &str = "telemetry_";

/// `telemetry_20261220`.
pub fn partition_name(day: Date) -> String {
    format!(
        "{PARTITION_PREFIX}{:04}{:02}{:02}",
        day.year(),
        u8::from(day.month()),
        day.day()
    )
}

/// The day a partition covers, or `None` for anything that is not a day
/// partition (the default partition, the rollup tables).
pub fn partition_day(name: &str) -> Option<Date> {
    let digits = name.strip_prefix(PARTITION_PREFIX)?;
    if digits.len() != 8 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let year = digits[..4].parse().ok()?;
    let month = Month::try_from(digits[4..6].parse::<u8>().ok()?).ok()?;
    let day = digits[6..].parse().ok()?;
    Date::from_calendar_date(year, month, day).ok()
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PartitionPlan {
    pub create: Vec<Date>,
    /// Dropped, never row-deleted.
    pub drop: Vec<Date>,
}

/// Plan partitions for `today`.
///
/// Creates today's partition and the next `ahead_days`, so a midnight insert
/// never waits on DDL. Drops every partition older than the `retention_days`
/// most recent full days.
pub fn plan_partitions(
    today: Date,
    existing: &[Date],
    ahead_days: u16,
    retention_days: u16,
) -> PartitionPlan {
    let create = (0..=i64::from(ahead_days))
        .filter_map(|offset| today.checked_add(Duration::days(offset)))
        .filter(|day| !existing.contains(day))
        .collect();
    let mut drop: Vec<Date> = match today.checked_sub(Duration::days(i64::from(retention_days))) {
        Some(oldest_kept) => existing
            .iter()
            .copied()
            .filter(|day| *day < oldest_kept)
            .collect(),
        None => Vec::new(),
    };
    drop.sort_unstable();
    PartitionPlan { create, drop }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn date(year: i32, month: u8, day: u8) -> Date {
        Date::from_calendar_date(year, Month::try_from(month).unwrap(), day).unwrap()
    }

    #[test]
    fn partition_names_round_trip() {
        let day = date(2026, 12, 20);
        assert_eq!(partition_name(day), "telemetry_20261220");
        assert_eq!(partition_day("telemetry_20261220"), Some(day));
        for other in [
            "telemetry_default",
            "telemetry_1m",
            "telemetry_20261340",
            "audit",
        ] {
            assert_eq!(partition_day(other), None, "{other}");
        }
    }

    #[test]
    fn creates_today_and_the_days_ahead_across_a_year_boundary() {
        let plan = plan_partitions(date(2026, 12, 31), &[date(2026, 12, 31)], 2, 7);
        assert_eq!(plan.create, [date(2027, 1, 1), date(2027, 1, 2)]);
        assert!(plan.drop.is_empty());
    }

    #[test]
    fn drops_only_what_is_older_than_the_retention_window() {
        let today = date(2026, 3, 3);
        let existing: Vec<Date> = (0..12)
            .map(|back| today.checked_sub(Duration::days(back)).unwrap())
            .collect();
        let plan = plan_partitions(today, &existing, 0, 7);
        assert!(plan.create.is_empty());
        // 7 full days are kept (Feb 24 .. Mar 2) plus today; Feb 20-23 go.
        assert_eq!(
            plan.drop,
            [
                date(2026, 2, 20),
                date(2026, 2, 21),
                date(2026, 2, 22),
                date(2026, 2, 23)
            ]
        );
    }
}
