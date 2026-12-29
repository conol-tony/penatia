//! Fixed bill schedule rule in Rust (Contract §3.3, §8.9).
//!
//! Used by `check-config` to validate bill version sets and preview upcoming
//! charge dates before anything is stored. Matches `activity.bill_due_dates`
//! and `activity.bill_guard()` on every vector of `bill_vectors.json`, including
//! nonadjacent versions separated by an empty version and distant future starts.

use serde::{Deserialize, Serialize};
use time::{Date, Month};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BillInterval {
    Monthly,
    Yearly,
}

impl BillInterval {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Monthly => "monthly",
            Self::Yearly => "yearly",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BillVersionSpec {
    pub starts_on: Date,
    pub ends_on: Option<Date>,
    pub interval: BillInterval,
    pub day_of_month: u8,
    pub month_of_year: Option<u8>,
}

/// Last calendar day of `(year, month)`.
fn last_day_of_month(year: i32, month: Month) -> u8 {
    month.length(year)
}

/// Compute all due dates of one bill version inside the inclusive range `[from, to]`.
pub fn bill_due_dates(v: &BillVersionSpec, from: Date, to: Date) -> Vec<Date> {
    let eff_from = v.starts_on.max(from);
    let eff_to = match v.ends_on {
        Some(end) => end.min(to),
        None => to,
    };
    if eff_from > eff_to {
        return Vec::new();
    }

    let mut out = Vec::new();
    match v.interval {
        BillInterval::Monthly => {
            let mut year = eff_from.year();
            let mut month_num = u8::from(eff_from.month());
            let end_year = eff_to.year();
            let end_month = u8::from(eff_to.month());

            while (year, month_num) <= (end_year, end_month) {
                let month = Month::try_from(month_num).expect("valid month 1..=12");
                let day = v.day_of_month.min(last_day_of_month(year, month));
                let due = Date::from_calendar_date(year, month, day).expect("valid due date");
                if due >= eff_from && due <= eff_to {
                    out.push(due);
                }
                if month_num == 12 {
                    year += 1;
                    month_num = 1;
                } else {
                    month_num += 1;
                }
            }
        }
        BillInterval::Yearly => {
            let Some(m) = v.month_of_year else {
                return out;
            };
            let Ok(month) = Month::try_from(m) else {
                return out;
            };
            for year in eff_from.year()..=eff_to.year() {
                let day = v.day_of_month.min(last_day_of_month(year, month));
                let due = Date::from_calendar_date(year, month, day).expect("valid due date");
                if due >= eff_from && due <= eff_to {
                    out.push(due);
                }
            }
        }
    }
    out
}

/// Validate a single bill version's field constraints.
pub fn validate_version_fields(id: &str, v: &BillVersionSpec) -> Result<(), String> {
    if v.day_of_month == 0 || v.day_of_month > 31 {
        return Err(format!(
            "bill '{id}': day_of_month must be between 1 and 31 (got {})",
            v.day_of_month
        ));
    }
    match v.interval {
        BillInterval::Monthly => {
            if v.month_of_year.is_some() {
                return Err(format!(
                    "bill '{id}': monthly bill must not specify month_of_year"
                ));
            }
        }
        BillInterval::Yearly => match v.month_of_year {
            Some(m) if (1..=12).contains(&m) => {}
            _ => {
                return Err(format!(
                    "bill '{id}': yearly bill requires month_of_year between 1 and 12"
                ));
            }
        },
    }
    if let Some(end) = v.ends_on
        && end < v.starts_on
    {
        return Err(format!(
            "bill '{id}': ends_on ({end}) precedes starts_on ({})",
            v.starts_on
        ));
    }
    Ok(())
}

/// Validate all versions sharing one bill `id`.
///
/// Rejects:
/// - invalid fields on any version
/// - overlapping `[starts_on, ends_on]` ranges
/// - interval changes under one `id`
/// - any two versions (adjacent OR nonadjacent across an empty middle version) due in the same period
///
/// Returns non-fatal warnings when a period between versions has no charge from any version.
pub fn validate_version_set(id: &str, versions: &[BillVersionSpec]) -> Result<Vec<String>, String> {
    if versions.is_empty() {
        return Ok(Vec::new());
    }
    for v in versions {
        validate_version_fields(id, v)?;
    }

    let first_interval = versions[0].interval;
    for v in &versions[1..] {
        if v.interval != first_interval {
            return Err(format!(
                "bill '{id}': cannot change interval across versions (create a new bill id)"
            ));
        }
    }

    let mut sorted: Vec<&BillVersionSpec> = versions.iter().collect();
    sorted.sort_by_key(|v| v.starts_on);

    // 1. Check range overlap on adjacent sorted versions.
    for pair in sorted.windows(2) {
        let a = pair[0];
        let b = pair[1];
        match a.ends_on {
            None => {
                return Err(format!(
                    "bill '{id}': open-ended version starting {} overlaps version starting {}",
                    a.starts_on, b.starts_on
                ));
            }
            Some(a_end) => {
                if a_end >= b.starts_on {
                    return Err(format!(
                        "bill '{id}': overlapping versions ({}..={a_end} and {}..)",
                        a.starts_on, b.starts_on
                    ));
                }
            }
        }
    }

    // 2. Check ALL pairs (i < j) for same-period double charges, including nonadjacent
    //    versions separated by an empty intermediate version (Astra #13).
    for i in 0..sorted.len() {
        let a = sorted[i];
        let Some(a_end) = a.ends_on else {
            continue;
        };
        for b in &sorted[(i + 1)..] {
            match first_interval {
                BillInterval::Monthly => {
                    if a_end.year() == b.starts_on.year() && a_end.month() == b.starts_on.month() {
                        let p_start = Date::from_calendar_date(a_end.year(), a_end.month(), 1)
                            .expect("valid month start");
                        let p_end = Date::from_calendar_date(
                            a_end.year(),
                            a_end.month(),
                            last_day_of_month(a_end.year(), a_end.month()),
                        )
                        .expect("valid month end");
                        let a_due = !bill_due_dates(a, p_start, p_end).is_empty();
                        let b_due = !bill_due_dates(b, p_start, p_end).is_empty();
                        if a_due && b_due {
                            return Err(format!(
                                "bill '{id}': two versions are both due in {:04}-{:02}",
                                a_end.year(),
                                u8::from(a_end.month())
                            ));
                        }
                    }
                }
                BillInterval::Yearly => {
                    if a_end.year() == b.starts_on.year() {
                        let y = a_end.year();
                        let p_start =
                            Date::from_calendar_date(y, Month::January, 1).expect("jan 1");
                        let p_end =
                            Date::from_calendar_date(y, Month::December, 31).expect("dec 31");
                        let a_due = !bill_due_dates(a, p_start, p_end).is_empty();
                        let b_due = !bill_due_dates(b, p_start, p_end).is_empty();
                        if a_due && b_due {
                            return Err(format!("bill '{id}': two versions are both due in {y}"));
                        }
                    }
                }
            }
        }
    }

    // 3. Collect non-fatal warnings when a period between adjacent versions has no charge
    //    across the entire version set.
    let mut warnings = Vec::new();
    for pair in sorted.windows(2) {
        let a = pair[0];
        let b = pair[1];
        let Some(a_end) = a.ends_on else {
            continue;
        };
        match first_interval {
            BillInterval::Monthly => {
                let mut ym = (a_end.year(), u8::from(a_end.month()));
                let end_ym = (b.starts_on.year(), u8::from(b.starts_on.month()));
                while ym <= end_ym {
                    let m = Month::try_from(ym.1).expect("valid month");
                    let p_start = Date::from_calendar_date(ym.0, m, 1).expect("valid start");
                    let p_end = Date::from_calendar_date(ym.0, m, last_day_of_month(ym.0, m))
                        .expect("valid end");
                    let any_due = sorted
                        .iter()
                        .any(|v| !bill_due_dates(v, p_start, p_end).is_empty());
                    if !any_due {
                        warnings.push(format!(
                            "bill '{id}': no charge is due in {:04}-{:02} between versions",
                            ym.0, ym.1
                        ));
                        break;
                    }
                    if ym.1 == 12 {
                        ym = (ym.0 + 1, 1);
                    } else {
                        ym = (ym.0, ym.1 + 1);
                    }
                }
            }
            BillInterval::Yearly => {
                for y in a_end.year()..=b.starts_on.year() {
                    let p_start = Date::from_calendar_date(y, Month::January, 1).expect("jan 1");
                    let p_end = Date::from_calendar_date(y, Month::December, 31).expect("dec 31");
                    let any_due = sorted
                        .iter()
                        .any(|v| !bill_due_dates(v, p_start, p_end).is_empty());
                    if !any_due {
                        warnings.push(format!(
                            "bill '{id}': no charge is due in {y} between versions"
                        ));
                        break;
                    }
                }
            }
        }
    }

    Ok(warnings)
}

/// Preview the next `count` due dates (on or after `from_inclusive`) for a bill's versions,
/// advancing from each version's actual `[starts_on, ends_on]` bounds so distant future
/// start dates (e.g. 2035) are never hidden behind a fixed horizon.
pub fn preview_next_due_dates(
    versions: &[BillVersionSpec],
    from_inclusive: Date,
    count: usize,
) -> Vec<Date> {
    if versions.is_empty() || count == 0 {
        return Vec::new();
    }
    let mut sorted: Vec<&BillVersionSpec> = versions.iter().collect();
    sorted.sort_by_key(|v| v.starts_on);

    let mut dates = Vec::new();
    for v in sorted {
        if v.ends_on.is_some_and(|e| e < from_inclusive) {
            continue;
        }
        let eff_from = v.starts_on.max(from_inclusive);
        let needed = count.saturating_sub(dates.len());
        if needed == 0 {
            break;
        }
        let span_years = match v.interval {
            BillInterval::Monthly => ((needed as i32) / 12) + 2,
            BillInterval::Yearly => (needed as i32) + 2,
        };
        let end_year = (eff_from.year() + span_years).min(9999);
        let local_horizon =
            Date::from_calendar_date(end_year, Month::December, 31).expect("valid date");
        let eff_to = match v.ends_on {
            Some(e) => e.min(local_horizon),
            None => local_horizon,
        };
        if eff_from <= eff_to {
            dates.extend(bill_due_dates(v, eff_from, eff_to));
        }
    }
    dates.sort();
    dates.dedup();
    dates.truncate(count);
    dates
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::{format_date, parse_date};
    use serde::Deserialize;

    #[derive(Deserialize)]
    struct VectorsFile {
        version: u32,
        due_dates: Vec<DueCase>,
        version_sets: Vec<VersionSetCase>,
    }

    #[derive(Deserialize)]
    struct DueCase {
        name: String,
        starts_on: String,
        ends_on: Option<String>,
        interval: BillInterval,
        day_of_month: u8,
        month_of_year: Option<u8>,
        from: String,
        to: String,
        expect: Vec<String>,
    }

    #[derive(Deserialize)]
    struct VersionEntry {
        starts_on: String,
        ends_on: Option<String>,
        interval: BillInterval,
        day_of_month: u8,
        month_of_year: Option<u8>,
    }

    #[derive(Deserialize)]
    struct VersionSetCase {
        name: String,
        versions: Vec<VersionEntry>,
        accept: bool,
    }

    #[test]
    fn passes_shared_bill_vectors() {
        let raw = include_str!("../tests/fixtures/bill_vectors.json");
        let vectors: VectorsFile = serde_json::from_str(raw).expect("valid vectors JSON");
        assert_eq!(vectors.version, 1);

        for c in &vectors.due_dates {
            let spec = BillVersionSpec {
                starts_on: parse_date(&c.starts_on).unwrap(),
                ends_on: c.ends_on.as_deref().map(|s| parse_date(s).unwrap()),
                interval: c.interval,
                day_of_month: c.day_of_month,
                month_of_year: c.month_of_year,
            };
            let got: Vec<String> = bill_due_dates(
                &spec,
                parse_date(&c.from).unwrap(),
                parse_date(&c.to).unwrap(),
            )
            .into_iter()
            .map(format_date)
            .collect();
            assert_eq!(got, c.expect, "due_dates vector '{}' failed", c.name);
        }

        for vs in &vectors.version_sets {
            let specs: Vec<BillVersionSpec> = vs
                .versions
                .iter()
                .map(|v| BillVersionSpec {
                    starts_on: parse_date(&v.starts_on).unwrap(),
                    ends_on: v.ends_on.as_deref().map(|s| parse_date(s).unwrap()),
                    interval: v.interval,
                    day_of_month: v.day_of_month,
                    month_of_year: v.month_of_year,
                })
                .collect();
            let res = validate_version_set("vec", &specs);
            assert_eq!(
                res.is_ok(),
                vs.accept,
                "version_sets vector '{}' expected accept={}, got {:?}",
                vs.name,
                vs.accept,
                res
            );
        }
    }

    #[test]
    fn rejects_nonadjacent_monthly_and_yearly_double_charges_across_empty_middle_version() {
        // Monthly: Jan 1-10 (day 5), Jan 11-15 (day 1 -> no charge), Jan 16-31 (day 20).
        let monthly_three = vec![
            BillVersionSpec {
                starts_on: parse_date("2026-01-01").unwrap(),
                ends_on: Some(parse_date("2026-01-10").unwrap()),
                interval: BillInterval::Monthly,
                day_of_month: 5,
                month_of_year: None,
            },
            BillVersionSpec {
                starts_on: parse_date("2026-01-11").unwrap(),
                ends_on: Some(parse_date("2026-01-15").unwrap()),
                interval: BillInterval::Monthly,
                day_of_month: 1,
                month_of_year: None,
            },
            BillVersionSpec {
                starts_on: parse_date("2026-01-16").unwrap(),
                ends_on: Some(parse_date("2026-01-31").unwrap()),
                interval: BillInterval::Monthly,
                day_of_month: 20,
                month_of_year: None,
            },
        ];
        assert!(validate_version_set("m3", &monthly_three).is_err());

        // Yearly: Jan-Mar (due Feb 1), Apr-Jun (due Jan 1 -> no charge), Jul-Dec (due Nov 1).
        let yearly_three = vec![
            BillVersionSpec {
                starts_on: parse_date("2026-01-01").unwrap(),
                ends_on: Some(parse_date("2026-03-31").unwrap()),
                interval: BillInterval::Yearly,
                day_of_month: 1,
                month_of_year: Some(2),
            },
            BillVersionSpec {
                starts_on: parse_date("2026-04-01").unwrap(),
                ends_on: Some(parse_date("2026-06-30").unwrap()),
                interval: BillInterval::Yearly,
                day_of_month: 1,
                month_of_year: Some(1),
            },
            BillVersionSpec {
                starts_on: parse_date("2026-07-01").unwrap(),
                ends_on: Some(parse_date("2026-12-31").unwrap()),
                interval: BillInterval::Yearly,
                day_of_month: 1,
                month_of_year: Some(11),
            },
        ];
        assert!(validate_version_set("y3", &yearly_three).is_err());
    }

    #[test]
    fn previews_distant_future_start_dates() {
        let specs = vec![BillVersionSpec {
            starts_on: parse_date("2035-06-01").unwrap(),
            ends_on: None,
            interval: BillInterval::Monthly,
            day_of_month: 15,
            month_of_year: None,
        }];
        let got: Vec<String> = preview_next_due_dates(&specs, parse_date("2026-01-01").unwrap(), 3)
            .into_iter()
            .map(format_date)
            .collect();
        assert_eq!(got, vec!["2035-06-15", "2035-07-15", "2035-08-15"]);
    }

    #[test]
    fn warns_on_gap_period_between_versions() {
        let specs = vec![
            BillVersionSpec {
                starts_on: parse_date("2026-01-01").unwrap(),
                ends_on: Some(parse_date("2026-06-30").unwrap()),
                interval: BillInterval::Monthly,
                day_of_month: 5,
                month_of_year: None,
            },
            BillVersionSpec {
                starts_on: parse_date("2026-08-01").unwrap(),
                ends_on: None,
                interval: BillInterval::Monthly,
                day_of_month: 5,
                month_of_year: None,
            },
        ];
        let warnings = validate_version_set("gap", &specs).unwrap();
        assert!(!warnings.is_empty());
    }
}
