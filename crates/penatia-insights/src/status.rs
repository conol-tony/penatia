//! Source status rule, synthetic sources, the 7-row coverage precedence table,
//! `Coverage` builder, and `Issue` derivation (Contract §2.2 & §2.3).

use std::collections::{BTreeMap, BTreeSet};

use crate::dates::Day;
use crate::types::{
    Coverage, CoverageEstimated, CoverageExclude, CoveragePending, CoverageProvisional, DayBasis,
    DayState, ErrorKind, ExcludeReason, Flag, HoldingExcludeReason, Issue, IssueLevel,
    ProvisionalReason, Source, SourceError, SourceKind, Status, TodayClock, WorstLevel,
};

/// Raw row from `activity.source`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourceRow {
    pub id: String,
    pub name: String,
    pub kind: SourceKind,
    pub sort: i32,
    pub configured: bool,
    pub interval_s: i32,
    pub lag_s: i32,
    pub day_basis: DayBasis,
    pub estimated: bool,
    pub note: Option<String>,
    pub last_attempt_at: Option<i64>,
    pub last_success_at: Option<i64>,
    pub last_failure_at: Option<i64>,
    pub last_incomplete_at: Option<i64>,
    pub next_attempt_at: Option<i64>,
    pub data_as_of: Option<i64>,
    pub covered_through: Option<Day>,
    pub last_error_kind: Option<ErrorKind>,
    pub last_error_status: Option<i32>,
    pub last_error: Option<String>,
}

/// Raw row from `activity.coverage`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CoverageState {
    Complete,
    Partial(CoverageReason),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CoverageReason {
    Open,
    Settling,
    Pending,
    Incomplete,
}

impl CoverageReason {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "open" => Some(Self::Open),
            "settling" => Some(Self::Settling),
            "pending" => Some(Self::Pending),
            "incomplete" => Some(Self::Incomplete),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CoverageRow {
    pub day: Day,
    pub state: CoverageState,
    pub fetched_at: i64,
}

/// Derive a collector source's `Source` wire object using the 5-step rule of §2.2.
pub fn derive_source_status(
    row: &SourceRow,
    newest_cov: Option<CoverageRow>,
    today: TodayClock,
    now_ms: i64,
) -> Source {
    let source_today = match row.day_basis {
        DayBasis::Utc => today.utc,
        DayBasis::Local => today.local,
    };

    let mut flags = BTreeSet::new();
    if row.estimated {
        flags.insert(Flag::Estimated);
    }
    if row.id == "fixed" {
        flags.insert(Flag::Manual);
    }

    // 1. not_configured
    if !row.configured {
        return Source {
            id: row.id.clone(),
            name: row.name.clone(),
            kind: row.kind,
            status: Status::NotConfigured,
            flags: flags.into_iter().collect(),
            day_basis: row.day_basis,
            covered_through: row.covered_through,
            data_as_of: row.data_as_of,
            last_attempt_at: row.last_attempt_at,
            last_success_at: row.last_success_at,
            last_failure_at: row.last_failure_at,
            last_incomplete_at: row.last_incomplete_at,
            next_attempt_at: row.next_attempt_at,
            error: None,
            note: row.note.clone(),
        };
    }

    // 2. error: last_failure_at is set and strictly later than last_success_at and last_incomplete_at
    let is_error = row.last_failure_at.is_some_and(|fail_at| {
        row.last_success_at.is_none_or(|ok_at| fail_at > ok_at)
            && row.last_incomplete_at.is_none_or(|inc_at| fail_at > inc_at)
    });
    if is_error {
        let error = Some(SourceError {
            kind: row.last_error_kind.unwrap_or(ErrorKind::Upstream),
            http_status: row.last_error_status,
            message: row
                .last_error
                .clone()
                .unwrap_or_else(|| "fetch failed".to_owned()),
        });
        return Source {
            id: row.id.clone(),
            name: row.name.clone(),
            kind: row.kind,
            status: Status::Error,
            flags: flags.into_iter().collect(),
            day_basis: row.day_basis,
            covered_through: row.covered_through,
            data_as_of: row.data_as_of,
            last_attempt_at: row.last_attempt_at,
            last_success_at: row.last_success_at,
            last_failure_at: row.last_failure_at,
            last_incomplete_at: row.last_incomplete_at,
            next_attempt_at: row.next_attempt_at,
            error,
            note: row.note.clone(),
        };
    }

    // 3. stale: there was a success, but none within 2*interval_s + lag_s, OR
    //    covered_through is more than ceil((2*interval_s + lag_s)/86400) days behind source_today.
    let stale_window_s = i64::from(row.interval_s) * 2 + i64::from(row.lag_s);
    let stale_window_ms = stale_window_s * 1_000;
    let stale_days = (stale_window_s + 86_399) / 86_400; // ceil
    let age_stale = row
        .last_success_at
        .is_some_and(|ok_at| now_ms - ok_at > stale_window_ms);
    let cov_stale = row
        .covered_through
        .is_some_and(|ct| source_today.days_since(ct) > stale_days);
    let is_stale = age_stale || cov_stale;
    if is_stale {
        return Source {
            id: row.id.clone(),
            name: row.name.clone(),
            kind: row.kind,
            status: Status::Stale,
            flags: flags.into_iter().collect(),
            day_basis: row.day_basis,
            covered_through: row.covered_through,
            data_as_of: row.data_as_of,
            last_attempt_at: row.last_attempt_at,
            last_success_at: row.last_success_at,
            last_failure_at: row.last_failure_at,
            last_incomplete_at: row.last_incomplete_at,
            next_attempt_at: row.next_attempt_at,
            error: None,
            note: row.note.clone(),
        };
    }

    // 4. partial
    // 4a. awaiting: never attempted with an outcome (all three outcome timestamps null)
    if row.last_success_at.is_none()
        && row.last_failure_at.is_none()
        && row.last_incomplete_at.is_none()
    {
        flags.insert(Flag::Awaiting);
        return Source {
            id: row.id.clone(),
            name: row.name.clone(),
            kind: row.kind,
            status: Status::Partial,
            flags: flags.into_iter().collect(),
            day_basis: row.day_basis,
            covered_through: row.covered_through,
            data_as_of: row.data_as_of,
            last_attempt_at: row.last_attempt_at,
            last_success_at: row.last_success_at,
            last_failure_at: row.last_failure_at,
            last_incomplete_at: row.last_incomplete_at,
            next_attempt_at: row.next_attempt_at,
            error: None,
            note: row.note.clone(),
        };
    }

    // 4b. incomplete: latest run was incomplete (`last_success_at` is null or strictly earlier),
    //     or newest coverage row is partial/incomplete (§2.2 rule 4b)
    let run_incomplete = row
        .last_incomplete_at
        .is_some_and(|inc_at| row.last_success_at.is_none_or(|ok_at| ok_at < inc_at));
    let newest_incomplete = matches!(
        newest_cov.map(|c| c.state),
        Some(CoverageState::Partial(CoverageReason::Incomplete))
    );
    if run_incomplete || newest_incomplete {
        flags.insert(Flag::Incomplete);
        return Source {
            id: row.id.clone(),
            name: row.name.clone(),
            kind: row.kind,
            status: Status::Partial,
            flags: flags.into_iter().collect(),
            day_basis: row.day_basis,
            covered_through: row.covered_through,
            data_as_of: row.data_as_of,
            last_attempt_at: row.last_attempt_at,
            last_success_at: row.last_success_at,
            last_failure_at: row.last_failure_at,
            last_incomplete_at: row.last_incomplete_at,
            next_attempt_at: row.next_attempt_at,
            error: None,
            note: row.note.clone(),
        };
    }

    // 4c. settling or pending on newest coverage row
    match newest_cov.map(|c| c.state) {
        Some(CoverageState::Partial(CoverageReason::Settling)) => {
            flags.insert(Flag::Settling);
            return Source {
                id: row.id.clone(),
                name: row.name.clone(),
                kind: row.kind,
                status: Status::Partial,
                flags: flags.into_iter().collect(),
                day_basis: row.day_basis,
                covered_through: row.covered_through,
                data_as_of: row.data_as_of,
                last_attempt_at: row.last_attempt_at,
                last_success_at: row.last_success_at,
                last_failure_at: row.last_failure_at,
                last_incomplete_at: row.last_incomplete_at,
                next_attempt_at: row.next_attempt_at,
                error: None,
                note: row.note.clone(),
            };
        }
        Some(CoverageState::Partial(CoverageReason::Pending)) => {
            flags.insert(Flag::Pending);
            return Source {
                id: row.id.clone(),
                name: row.name.clone(),
                kind: row.kind,
                status: Status::Partial,
                flags: flags.into_iter().collect(),
                day_basis: row.day_basis,
                covered_through: row.covered_through,
                data_as_of: row.data_as_of,
                last_attempt_at: row.last_attempt_at,
                last_success_at: row.last_success_at,
                last_failure_at: row.last_failure_at,
                last_incomplete_at: row.last_incomplete_at,
                next_attempt_at: row.next_attempt_at,
                error: None,
                note: row.note.clone(),
            };
        }
        Some(CoverageState::Partial(CoverageReason::Open)) => {
            // 5. current with open flag
            flags.insert(Flag::Open);
        }
        _ => {}
    }

    Source {
        id: row.id.clone(),
        name: row.name.clone(),
        kind: row.kind,
        status: Status::Current,
        flags: flags.into_iter().collect(),
        day_basis: row.day_basis,
        covered_through: row.covered_through,
        data_as_of: row.data_as_of,
        last_attempt_at: row.last_attempt_at,
        last_success_at: row.last_success_at,
        last_failure_at: row.last_failure_at,
        last_incomplete_at: row.last_incomplete_at,
        next_attempt_at: row.next_attempt_at,
        error: None,
        note: row.note.clone(),
    }
}

/// Synthetic `dbs_csv` source (§2.2).
pub fn derive_dbs_csv_source(
    has_batches: bool,
    current_month_has_prefix: bool,
    covered_through: Option<Day>,
    last_import_at: Option<i64>,
) -> Source {
    let (status, flags) = if !has_batches {
        (Status::NotConfigured, Vec::new())
    } else if !current_month_has_prefix {
        (Status::Partial, vec![Flag::Incomplete])
    } else {
        (Status::Current, Vec::new())
    };
    Source {
        id: "dbs_csv".to_owned(),
        name: "DBS CSV".to_owned(),
        kind: SourceKind::Ledger,
        status,
        flags,
        day_basis: DayBasis::Local,
        covered_through,
        data_as_of: None,
        last_attempt_at: last_import_at,
        last_success_at: last_import_at,
        last_failure_at: None,
        last_incomplete_at: None,
        next_attempt_at: None,
        error: None,
        note: None,
    }
}

/// Synthetic `manual:<holding_id>` source (§2.2).
pub fn derive_manual_source(
    holding_id: &str,
    holding_name: &str,
    liquid: bool,
    latest_entry: Option<(Day, i64)>,
    today_local: Day,
) -> Source {
    let (status, mut flags, covered_through, last_ts) = match latest_entry {
        None => (
            Status::Partial,
            vec![Flag::Awaiting, Flag::Manual],
            None,
            None,
        ),
        Some((day, ts)) => {
            let overdue = !liquid && today_local.days_since(day) > 90;
            if overdue {
                (
                    Status::Stale,
                    vec![Flag::Manual, Flag::Overdue],
                    Some(day),
                    Some(ts),
                )
            } else {
                (Status::Current, vec![Flag::Manual], Some(day), Some(ts))
            }
        }
    };
    flags.sort();
    Source {
        id: format!("manual:{holding_id}"),
        name: holding_name.to_owned(),
        kind: SourceKind::Manual,
        status,
        flags,
        day_basis: DayBasis::Local,
        covered_through,
        data_as_of: None,
        last_attempt_at: last_ts,
        last_success_at: last_ts,
        last_failure_at: None,
        last_incomplete_at: None,
        next_attempt_at: None,
        error: None,
        note: None,
    }
}

/// Classification of one `(source, day)` according to the 7-row coverage
/// precedence table of Contract §2.2.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DayClass {
    /// Precedence rows 1–2: gap, suppresses claims.
    Gap(ExcludeReason),
    /// Precedence row 3: pending ordinary lag.
    Pending,
    /// Precedence rows 4–5: settling or open ordinary lag.
    Provisional(ProvisionalReason),
    /// Precedence rows 6–7: fully covered.
    Covered { estimated: bool },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DayClassification {
    pub state: DayState,
    pub class: DayClass,
    /// True iff an absent additive observation means measured zero (row 7 only).
    pub absent_is_zero: bool,
    /// True iff this day counts as covered for Activity counts, streak, Shipped, PR denominator (rows 5–7).
    pub counts_for_activity: bool,
    /// True iff a stored value on this day is included in range totals.
    pub include_stored_value: bool,
}

/// Apply the source-level and 7-row day-level coverage precedence table (§2.2).
#[allow(clippy::too_many_arguments)]
pub fn classify_day(
    source: &Source,
    lag_s: i32,
    source_today: Day,
    day: Day,
    cov: Option<CoverageRow>,
    obs_estimated: bool,
    effective_incomplete: bool,
) -> DayClassification {
    // Source-level overrides first (§2.2):
    if source.status == Status::NotConfigured {
        return DayClassification {
            state: DayState::Missing,
            class: DayClass::Gap(ExcludeReason::NotConfigured),
            absent_is_zero: false,
            counts_for_activity: false,
            include_stored_value: false,
        };
    }
    if source.status == Status::Partial && source.flags.contains(&Flag::Awaiting) {
        return DayClassification {
            state: DayState::Missing,
            class: DayClass::Gap(ExcludeReason::Awaiting),
            absent_is_zero: false,
            counts_for_activity: false,
            include_stored_value: false,
        };
    }
    if matches!(source.status, Status::Error | Status::Stale)
        && source.covered_through.is_none_or(|ct| day > ct)
    {
        let reason = if source.status == Status::Error {
            ExcludeReason::Error
        } else {
            ExcludeReason::Stale
        };
        return DayClassification {
            state: DayState::Missing,
            class: DayClass::Gap(reason),
            absent_is_zero: false,
            counts_for_activity: false,
            include_stored_value: false,
        };
    }

    // Row 1: no coverage row -> missing
    let Some(cov_row) = cov else {
        return DayClassification {
            state: DayState::Missing,
            class: DayClass::Gap(ExcludeReason::Missing),
            absent_is_zero: false,
            counts_for_activity: false,
            include_stored_value: false,
        };
    };

    // Effective incomplete override (e.g., new repo added after fetched_at, or
    // fixed bill schedule missing a required posting on an earlier complete day,
    // or GitHub open day missing an explicit zero observation).
    let effective_state = if effective_incomplete {
        CoverageState::Partial(CoverageReason::Incomplete)
    } else {
        cov_row.state
    };

    // Lag window (§2.2):
    // open is ordinary only on source_today;
    // settling and pending are ordinary on today and ceil(lag_s / 86400) days before it (at least 1 day).
    let lag_days = ((i64::from(lag_s) + 86_399) / 86_400).max(1);
    let age_days = source_today.days_since(day);

    match effective_state {
        // Row 2: partial/incomplete, OR open/settling/pending outside lag window
        CoverageState::Partial(CoverageReason::Incomplete) => DayClassification {
            state: DayState::Incomplete,
            class: DayClass::Gap(ExcludeReason::Incomplete),
            absent_is_zero: false,
            counts_for_activity: false,
            include_stored_value: true,
        },
        CoverageState::Partial(CoverageReason::Open) => {
            if day == source_today {
                // Row 5
                DayClassification {
                    state: DayState::Open,
                    class: DayClass::Provisional(ProvisionalReason::Open),
                    absent_is_zero: false,
                    counts_for_activity: true,
                    include_stored_value: true,
                }
            } else {
                // Row 2: outside lag window
                DayClassification {
                    state: DayState::Incomplete,
                    class: DayClass::Gap(ExcludeReason::Incomplete),
                    absent_is_zero: false,
                    counts_for_activity: false,
                    include_stored_value: true,
                }
            }
        }
        CoverageState::Partial(CoverageReason::Pending) => {
            if (0..=lag_days).contains(&age_days) {
                // Row 3
                DayClassification {
                    state: DayState::Pending,
                    class: DayClass::Pending,
                    absent_is_zero: false,
                    counts_for_activity: false,
                    include_stored_value: false,
                }
            } else {
                // Row 2: outside lag window
                DayClassification {
                    state: DayState::Incomplete,
                    class: DayClass::Gap(ExcludeReason::Incomplete),
                    absent_is_zero: false,
                    counts_for_activity: false,
                    include_stored_value: true,
                }
            }
        }
        CoverageState::Partial(CoverageReason::Settling) => {
            if (0..=lag_days).contains(&age_days) {
                // Row 4
                DayClassification {
                    state: DayState::Settling,
                    class: DayClass::Provisional(ProvisionalReason::Settling),
                    absent_is_zero: false,
                    counts_for_activity: false,
                    include_stored_value: true,
                }
            } else {
                // Row 2: outside lag window
                DayClassification {
                    state: DayState::Incomplete,
                    class: DayClass::Gap(ExcludeReason::Incomplete),
                    absent_is_zero: false,
                    counts_for_activity: false,
                    include_stored_value: true,
                }
            }
        }
        CoverageState::Complete => {
            if obs_estimated {
                // Row 6
                DayClassification {
                    state: DayState::Estimated,
                    class: DayClass::Covered { estimated: true },
                    absent_is_zero: false,
                    counts_for_activity: true,
                    include_stored_value: true,
                }
            } else {
                // Row 7
                DayClassification {
                    state: DayState::Complete,
                    class: DayClass::Covered { estimated: false },
                    absent_is_zero: true,
                    counts_for_activity: true,
                    include_stored_value: true,
                }
            }
        }
    }
}

/// Build a `Coverage` summary across a list of sources (already in catalogue
/// order) and their per-day classifications.
///
/// Groups contiguous exclusions of the same reason per source, preserves source
/// sort then date order, and always emits arrays.
pub fn build_coverage(sources_with_days: &[(&Source, &[(Day, DayClassification)])]) -> Coverage {
    let mut excludes = Vec::new();
    let mut pending = Vec::new();
    let mut provisional = Vec::new();
    let mut estimated = Vec::new();

    for (src, days) in sources_with_days {
        if src.status == Status::NotConfigured {
            excludes.push(CoverageExclude {
                source: src.id.clone(),
                name: src.name.clone(),
                reason: ExcludeReason::NotConfigured,
                from: None,
                to: None,
            });
            continue;
        }
        if src.status == Status::Partial && src.flags.contains(&Flag::Awaiting) {
            let from = days.first().map(|(d, _)| *d);
            let to = days.last().map(|(d, _)| *d);
            excludes.push(CoverageExclude {
                source: src.id.clone(),
                name: src.name.clone(),
                reason: ExcludeReason::Awaiting,
                from,
                to,
            });
            continue;
        }

        let mut saw_estimated = false;
        let mut cur_excl: Option<(ExcludeReason, Day, Day)> = None;

        for &(day, cls) in *days {
            match cls.class {
                DayClass::Gap(reason) => match cur_excl {
                    Some((r, from, to)) if r == reason && day == to.add_days(1) => {
                        cur_excl = Some((r, from, day));
                    }
                    Some((r, from, to)) => {
                        excludes.push(CoverageExclude {
                            source: src.id.clone(),
                            name: src.name.clone(),
                            reason: r,
                            from: Some(from),
                            to: Some(to),
                        });
                        cur_excl = Some((reason, day, day));
                    }
                    None => {
                        cur_excl = Some((reason, day, day));
                    }
                },
                other => {
                    if let Some((r, from, to)) = cur_excl.take() {
                        excludes.push(CoverageExclude {
                            source: src.id.clone(),
                            name: src.name.clone(),
                            reason: r,
                            from: Some(from),
                            to: Some(to),
                        });
                    }
                    match other {
                        DayClass::Pending => pending.push(CoveragePending {
                            source: src.id.clone(),
                            name: src.name.clone(),
                            day,
                        }),
                        DayClass::Provisional(reason) => provisional.push(CoverageProvisional {
                            source: src.id.clone(),
                            name: src.name.clone(),
                            day,
                            reason,
                        }),
                        DayClass::Covered { estimated: est } => {
                            if est {
                                saw_estimated = true;
                            }
                        }
                        DayClass::Gap(_) => unreachable!(),
                    }
                }
            }
        }
        if let Some((r, from, to)) = cur_excl {
            excludes.push(CoverageExclude {
                source: src.id.clone(),
                name: src.name.clone(),
                reason: r,
                from: Some(from),
                to: Some(to),
            });
        }
        if saw_estimated {
            estimated.push(CoverageEstimated {
                source: src.id.clone(),
                name: src.name.clone(),
            });
        }
    }

    let partial = !excludes.is_empty() || !pending.is_empty() || !provisional.is_empty();
    Coverage {
        partial,
        excludes,
        pending,
        provisional,
        estimated,
    }
}

/// Derive `issues`, `to_check`, and `worst` for `GET /sources` (§2.3).
pub fn derive_issues(
    sources: &[Source],
    holding_excludes_today: &[(String, String, HoldingExcludeReason)],
) -> (Vec<Issue>, WorstLevel) {
    let mut issues = Vec::new();
    let mut seen_keys: BTreeSet<String> = BTreeSet::new();

    // Pre-index price_missing holdings by holding_id so we emit them right after
    // price sources or in holding order, preserving catalogue order.
    let price_missing: Vec<(&str, &str)> = holding_excludes_today
        .iter()
        .filter(|(_, _, r)| *r == HoldingExcludeReason::PriceMissing)
        .map(|(id, name, _)| (id.as_str(), name.as_str()))
        .collect();

    let mut emitted_prices = false;

    for src in sources {
        // Insert price_missing issues right before manual:* or dbs_csv (after price sources)
        if !emitted_prices && matches!(src.kind, SourceKind::Manual | SourceKind::Ledger) {
            for &(hid, hname) in &price_missing {
                let key = format!("price:{hid}");
                if seen_keys.insert(key.clone()) {
                    issues.push(Issue {
                        key,
                        level: IssueLevel::Warn,
                        reason: format!("{hname} price unavailable"),
                    });
                }
            }
            emitted_prices = true;
        }

        match src.kind {
            SourceKind::Activity | SourceKind::Work | SourceKind::Fx | SourceKind::Prices => {
                let item = match src.status {
                    Status::Error => Some((
                        IssueLevel::Crit,
                        src.error
                            .as_ref()
                            .map(|e| e.message.clone())
                            .unwrap_or_else(|| format!("{} fetch failed", src.name)),
                    )),
                    Status::Stale => {
                        Some((IssueLevel::Warn, format!("{} data is stale", src.name)))
                    }
                    Status::NotConfigured => {
                        Some((IssueLevel::Warn, format!("{} is not configured", src.name)))
                    }
                    Status::Partial if src.flags.contains(&Flag::Awaiting) => Some((
                        IssueLevel::Warn,
                        format!("{} waiting for the first run", src.name),
                    )),
                    Status::Partial if src.flags.contains(&Flag::Incomplete) => {
                        Some((IssueLevel::Warn, format!("{} partly fetched", src.name)))
                    }
                    _ => None,
                };
                if let Some((level, reason)) = item {
                    let key = format!("source:{}", src.id);
                    if seen_keys.insert(key.clone()) {
                        issues.push(Issue { key, level, reason });
                    }
                }
            }
            SourceKind::Manual => {
                let hid = src.id.strip_prefix("manual:").unwrap_or(&src.id);
                let key = format!("balance:{hid}");
                if src.flags.contains(&Flag::Overdue) {
                    if seen_keys.insert(key.clone()) {
                        issues.push(Issue {
                            key,
                            level: IssueLevel::Warn,
                            reason: format!("{} balance overdue", src.name),
                        });
                    }
                } else if src.flags.contains(&Flag::Awaiting) && seen_keys.insert(key.clone()) {
                    issues.push(Issue {
                        key,
                        level: IssueLevel::Warn,
                        reason: format!("{} has no balance entered yet", src.name),
                    });
                }
            }
            SourceKind::Ledger => {
                let key = "import:dbs_csv".to_owned();
                if src.status == Status::NotConfigured {
                    if seen_keys.insert(key.clone()) {
                        issues.push(Issue {
                            key,
                            level: IssueLevel::Warn,
                            reason: "No bank import".to_owned(),
                        });
                    }
                } else if src.status == Status::Partial && seen_keys.insert(key.clone()) {
                    issues.push(Issue {
                        key,
                        level: IssueLevel::Warn,
                        reason: "Partial bank import coverage".to_owned(),
                    });
                }
            }
        }
    }

    if !emitted_prices {
        for &(hid, hname) in &price_missing {
            let key = format!("price:{hid}");
            if seen_keys.insert(key.clone()) {
                issues.push(Issue {
                    key,
                    level: IssueLevel::Warn,
                    reason: format!("{hname} price unavailable"),
                });
            }
        }
    }

    let worst = if issues.iter().any(|i| i.level == IssueLevel::Crit) {
        WorstLevel::Crit
    } else if !issues.is_empty() {
        WorstLevel::Warn
    } else {
        WorstLevel::Ok
    };
    (issues, worst)
}

/// Filter `sources` to the subset of source IDs a view depends on, preserving
/// catalogue order.
pub fn filter_sources(all: &[Source], ids: &[&str], include_manual: bool) -> Vec<Source> {
    let mut map: BTreeMap<&str, &Source> = BTreeMap::new();
    for s in all {
        map.insert(s.id.as_str(), s);
    }
    all.iter()
        .filter(|s| {
            ids.contains(&s.id.as_str()) || (include_manual && s.kind == SourceKind::Manual)
        })
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dates::parse_rfc3339_millis;

    fn base_today() -> (TodayClock, i64) {
        let t = parse_rfc3339_millis("2026-12-28T01:12:00Z").unwrap();
        let d = Day::parse("2026-12-28").unwrap();
        (
            TodayClock {
                utc: d,
                local: d,
                utc_offset_minutes: 480,
            },
            t,
        )
    }

    fn mk_source(id: &str, interval_s: i32, lag_s: i32) -> SourceRow {
        SourceRow {
            id: id.to_owned(),
            name: id.to_owned(),
            kind: SourceKind::Work,
            sort: 1,
            configured: true,
            interval_s,
            lag_s,
            day_basis: DayBasis::Utc,
            estimated: false,
            note: None,
            last_attempt_at: None,
            last_success_at: None,
            last_failure_at: None,
            last_incomplete_at: None,
            next_attempt_at: None,
            data_as_of: None,
            covered_through: None,
            last_error_kind: None,
            last_error_status: None,
            last_error: None,
        }
    }

    #[test]
    fn status_rule_covers_every_outcome() {
        let (today, t) = base_today();

        // 1. not_configured
        let mut r = mk_source("github", 3600, 0);
        r.configured = false;
        assert_eq!(
            derive_source_status(&r, None, today, t).status,
            Status::NotConfigured
        );

        // 2. awaiting: configured, all three outcome timestamps null (even if attempted)
        r.configured = true;
        r.last_attempt_at = Some(t);
        let s = derive_source_status(&r, None, today, t);
        assert_eq!(s.status, Status::Partial);
        assert_eq!(s.flags, vec![Flag::Awaiting]);

        // 3. first attempt incomplete -> incomplete, NOT awaiting
        r.last_incomplete_at = Some(t);
        let s = derive_source_status(&r, None, today, t);
        assert_eq!(s.status, Status::Partial);
        assert_eq!(s.flags, vec![Flag::Incomplete]);

        // 4. first failure -> error
        let mut r2 = mk_source("openai", 3600, 0);
        r2.last_failure_at = Some(t);
        r2.last_error_kind = Some(ErrorKind::Auth);
        r2.last_error_status = Some(401);
        r2.last_error = Some("unauthorized".to_owned());
        let s = derive_source_status(&r2, None, today, t);
        assert_eq!(s.status, Status::Error);
        assert_eq!(s.error.unwrap().http_status, Some(401));

        // 5. failure then later success -> cleared -> current
        r2.last_success_at = Some(t + 1000);
        let s = derive_source_status(&r2, None, today, t + 2000);
        assert_eq!(s.status, Status::Current);
        assert!(s.error.is_none());

        // 6. stale-aws: 49 h old beyond 48 h (2 * 86400)
        let mut aws = mk_source("aws", 86400, 0);
        aws.estimated = true;
        aws.last_success_at = Some(t - 49 * 3600 * 1000);
        aws.covered_through = Some(Day::parse("2026-12-26").unwrap());
        let s = derive_source_status(&aws, None, today, t);
        assert_eq!(s.status, Status::Stale);
        assert!(s.flags.contains(&Flag::Estimated));

        // 7. current with open flag
        let mut gh = mk_source("github", 3600, 0);
        gh.last_success_at = Some(t - 7 * 60 * 1000);
        gh.covered_through = Some(today.utc);
        let cov = CoverageRow {
            day: today.utc,
            state: CoverageState::Partial(CoverageReason::Open),
            fetched_at: t - 7 * 60 * 1000,
        };
        let s = derive_source_status(&gh, Some(cov), today, t);
        assert_eq!(s.status, Status::Current);
        assert_eq!(s.flags, vec![Flag::Open]);
    }

    #[test]
    fn coverage_precedence_all_seven_rows() {
        let (today, t) = base_today();
        let d28 = today.utc;
        let d27 = d28.sub_days(1);
        let d26 = d28.sub_days(2);
        let d25 = d28.sub_days(3);

        let mut row = mk_source("anthropic", 3600, 86400);
        row.last_success_at = Some(t - 600_000);
        row.covered_through = Some(d28);
        let src = derive_source_status(&row, None, today, t);

        // Row 1: missing
        let c1 = classify_day(&src, 86400, d28, d25, None, false, false);
        assert_eq!(c1.state, DayState::Missing);
        assert_eq!(c1.class, DayClass::Gap(ExcludeReason::Missing));
        assert!(!c1.counts_for_activity && !c1.absent_is_zero && !c1.include_stored_value);

        // Row 2: open on a past day (outside lag window) -> incomplete
        let cov_old_open = CoverageRow {
            day: d26,
            state: CoverageState::Partial(CoverageReason::Open),
            fetched_at: t,
        };
        let c2 = classify_day(&src, 0, d28, d26, Some(cov_old_open), false, false);
        assert_eq!(c2.state, DayState::Incomplete);
        assert_eq!(c2.class, DayClass::Gap(ExcludeReason::Incomplete));
        assert!(c2.include_stored_value && !c2.counts_for_activity);

        // Row 2: settling 3 days ago with lag_s=86400 (window=1 day before today) -> incomplete
        let cov_old_settle = CoverageRow {
            day: d25,
            state: CoverageState::Partial(CoverageReason::Settling),
            fetched_at: t,
        };
        let c2b = classify_day(&src, 86400, d28, d25, Some(cov_old_settle), false, false);
        assert_eq!(c2b.state, DayState::Incomplete);

        // Row 3: pending inside lag window
        let cov_pend = CoverageRow {
            day: d28,
            state: CoverageState::Partial(CoverageReason::Pending),
            fetched_at: t,
        };
        let c3 = classify_day(&src, 0, d28, d28, Some(cov_pend), false, false);
        assert_eq!(c3.state, DayState::Pending);
        assert_eq!(c3.class, DayClass::Pending);
        assert!(!c3.include_stored_value);

        // Row 4: settling inside lag window
        let cov_settle = CoverageRow {
            day: d28,
            state: CoverageState::Partial(CoverageReason::Settling),
            fetched_at: t,
        };
        let c4 = classify_day(&src, 86400, d28, d28, Some(cov_settle), false, false);
        assert_eq!(c4.state, DayState::Settling);
        assert_eq!(c4.class, DayClass::Provisional(ProvisionalReason::Settling));
        assert!(c4.include_stored_value && !c4.counts_for_activity);

        // Row 5: open on today
        let cov_open = CoverageRow {
            day: d28,
            state: CoverageState::Partial(CoverageReason::Open),
            fetched_at: t,
        };
        let c5 = classify_day(&src, 0, d28, d28, Some(cov_open), false, false);
        assert_eq!(c5.state, DayState::Open);
        assert!(c5.counts_for_activity && c5.include_stored_value && !c5.absent_is_zero);

        // Row 6: complete + estimated
        let cov_comp = CoverageRow {
            day: d27,
            state: CoverageState::Complete,
            fetched_at: t,
        };
        let c6 = classify_day(&src, 0, d28, d27, Some(cov_comp), true, false);
        assert_eq!(c6.state, DayState::Estimated);
        assert_eq!(c6.class, DayClass::Covered { estimated: true });
        assert!(c6.counts_for_activity);

        // Row 7: complete
        let c7 = classify_day(&src, 0, d28, d27, Some(cov_comp), false, false);
        assert_eq!(c7.state, DayState::Complete);
        assert!(c7.absent_is_zero && c7.counts_for_activity);
    }
}
