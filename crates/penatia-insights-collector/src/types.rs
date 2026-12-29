//! Core domain types shared by adapters, runner, and store (Contract §3.3, §6.2, §8.2).

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::time::Instant;

use time::{Date, Duration, Month, OffsetDateTime, PrimitiveDateTime, Time, UtcOffset};

use crate::clock::sub_days;

/// The nine collector source identifiers in catalogue order (§2.3, §3.3, §8.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum SourceId {
    Github,
    Anthropic,
    OpenAi,
    OpenRouter,
    Aws,
    Fixed,
    Fx,
    Yahoo,
    CoinGecko,
}

impl SourceId {
    pub const ALL: [Self; 9] = [
        Self::Github,
        Self::Anthropic,
        Self::OpenAi,
        Self::OpenRouter,
        Self::Aws,
        Self::Fixed,
        Self::Fx,
        Self::Yahoo,
        Self::CoinGecko,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Github => "github",
            Self::Anthropic => "anthropic",
            Self::OpenAi => "openai",
            Self::OpenRouter => "openrouter",
            Self::Aws => "aws",
            Self::Fixed => "fixed",
            Self::Fx => "fx",
            Self::Yahoo => "yahoo",
            Self::CoinGecko => "coingecko",
        }
    }

    /// Unique PostgreSQL advisory lock key per source (serializes overlapping live/backfill runs).
    pub fn advisory_lock_key(self) -> i64 {
        let idx = match self {
            Self::Github => 1,
            Self::Anthropic => 2,
            Self::OpenAi => 3,
            Self::OpenRouter => 4,
            Self::Aws => 5,
            Self::Fixed => 6,
            Self::Fx => 7,
            Self::Yahoo => 8,
            Self::CoinGecko => 9,
        };
        7310020 + idx
    }

    pub fn parse(s: &str) -> Result<Self, String> {
        match s {
            "github" => Ok(Self::Github),
            "anthropic" => Ok(Self::Anthropic),
            "openai" => Ok(Self::OpenAi),
            "openrouter" => Ok(Self::OpenRouter),
            "aws" => Ok(Self::Aws),
            "fixed" => Ok(Self::Fixed),
            "fx" => Ok(Self::Fx),
            "yahoo" => Ok(Self::Yahoo),
            "coingecko" => Ok(Self::CoinGecko),
            _ => Err(format!("unknown source '{s}'")),
        }
    }

    pub fn day_basis(self) -> DayBasis {
        match self {
            Self::Fx | Self::Yahoo | Self::CoinGecko => DayBasis::Local,
            _ => DayBasis::Utc,
        }
    }

    /// Default schedule interval in seconds (§3.3).
    pub fn default_interval_s(self) -> i32 {
        match self {
            Self::Github | Self::Anthropic | Self::OpenAi => 3600,
            Self::OpenRouter
            | Self::Aws
            | Self::Fixed
            | Self::Fx
            | Self::Yahoo
            | Self::CoinGecko => 86400,
        }
    }

    /// Default lag window in seconds (§3.3).
    pub fn default_lag_s(self) -> i32 {
        match self {
            Self::Anthropic | Self::OpenRouter => 86400,
            _ => 0,
        }
    }

    /// Whether observations from this source are estimated by default.
    pub fn default_estimated(self) -> bool {
        matches!(self, Self::Aws)
    }

    /// Default note stored in `activity.source.note`.
    pub fn default_note(self) -> Option<&'static str> {
        match self {
            Self::Github => None,
            Self::Anthropic => Some("Settles in about 4 h, up to 24 h"),
            Self::OpenAi => Some("Daily cost buckets, UTC"),
            Self::OpenRouter => Some("Today is pending until the UTC day closes"),
            Self::Aws => Some("Estimated until the month is invoiced"),
            Self::Fixed => Some("Posted on the charge date, from config"),
            Self::Fx | Self::Yahoo | Self::CoinGecko => None,
        }
    }

    /// Re-fetch window in days for scheduled runs (§6.2).
    pub fn refetch_days(self) -> i64 {
        match self {
            Self::Github | Self::OpenRouter | Self::Aws | Self::Fx | Self::Yahoo => 7,
            Self::Anthropic | Self::OpenAi => 3,
            Self::CoinGecko => 1,
            Self::Fixed => 400,
        }
    }

    /// Maximum initial backfill depth in days (§6.2).
    pub fn max_backfill_days(self) -> i64 {
        match self {
            Self::Github | Self::Anthropic | Self::OpenAi | Self::Fx | Self::Yahoo => 365,
            Self::OpenRouter => 30,
            Self::Aws => 90,
            Self::CoinGecko => 1,
            Self::Fixed => 400,
        }
    }

    /// Inclusive start date for automatic initial collection on a fresh source (§6.2, design §4).
    ///
    /// - GitHub, OpenAI, FX, Yahoo: 365 days inclusive (`today - 364 ..= today`)
    /// - Anthropic: up to 365 days inclusive, never before `2026-01-01`
    /// - OpenRouter: 30 published days (`today - 30 ..= today - 1`) plus pending `today`
    /// - AWS: 90 days inclusive (`today - 89 ..= today`)
    /// - CoinGecko: from first run (`today ..= today`)
    /// - Fixed: earliest bill start capped at 400 days back
    pub fn initial_start_date(self, today: Date) -> Date {
        match self {
            Self::Github | Self::OpenAi | Self::Fx | Self::Yahoo => sub_days(today, 364),
            Self::Anthropic => {
                let floor =
                    Date::from_calendar_date(2026, Month::January, 1).expect("valid floor date");
                sub_days(today, 364).max(floor)
            }
            Self::OpenRouter => sub_days(today, 30),
            Self::Aws => sub_days(today, 89),
            Self::CoinGecko => today,
            Self::Fixed => sub_days(today, 400),
        }
    }

    /// Earliest date permitted for backfill relative to `today` (inclusive).
    pub fn backfill_floor_date(self, today: Date) -> Date {
        self.initial_start_date(today)
    }

    /// Whether this source triggers `wealth.rebuild_snapshots` when it writes or deletes prices/rates.
    pub fn affects_wealth_snapshots(self) -> bool {
        matches!(self, Self::Fx | Self::Yahoo | Self::CoinGecko)
    }

    /// Compute the next scheduled UTC slot strictly after `after_utc`, anchoring market
    /// sources (`fx` 06:30 local, `yahoo` & `coingecko` 07:00 local) to `local_offset_minutes`
    /// (§1 A10, §8.2).
    pub fn next_slot_after_with_offset(
        self,
        after_utc: OffsetDateTime,
        local_offset_minutes: i32,
    ) -> OffsetDateTime {
        let next_sec = after_utc.replace_nanosecond(0).unwrap_or(after_utc) + Duration::seconds(1);
        match self {
            Self::Github | Self::Anthropic | Self::OpenAi => {
                let target_min = match self {
                    Self::Github => 5,
                    Self::Anthropic | Self::OpenAi => 2,
                    _ => unreachable!(),
                };
                let base_hour = PrimitiveDateTime::new(
                    next_sec.date(),
                    Time::from_hms(next_sec.hour(), target_min, 0).expect("valid time"),
                )
                .assume_utc();
                if base_hour >= next_sec {
                    base_hour
                } else {
                    base_hour + Duration::hours(1)
                }
            }
            Self::Fixed | Self::OpenRouter | Self::Aws => {
                let (h, m) = match self {
                    Self::Fixed => (0, 0),
                    Self::OpenRouter | Self::Aws => (1, 0),
                    _ => unreachable!(),
                };
                let today_slot = PrimitiveDateTime::new(
                    next_sec.date(),
                    Time::from_hms(h, m, 0).expect("valid time"),
                )
                .assume_utc();
                if today_slot >= next_sec {
                    today_slot
                } else {
                    today_slot + Duration::days(1)
                }
            }
            Self::Fx | Self::Yahoo | Self::CoinGecko => {
                let (local_h, local_m) = match self {
                    Self::Fx => (6, 30),
                    Self::Yahoo | Self::CoinGecko => (7, 0),
                    _ => unreachable!(),
                };
                let offset = UtcOffset::from_whole_seconds(local_offset_minutes * 60)
                    .unwrap_or(UtcOffset::UTC);
                let next_local = next_sec.to_offset(offset);
                let today_local_slot = PrimitiveDateTime::new(
                    next_local.date(),
                    Time::from_hms(local_h, local_m, 0).expect("valid time"),
                )
                .assume_offset(offset)
                .to_offset(UtcOffset::UTC);
                if today_local_slot >= next_sec {
                    today_local_slot
                } else {
                    today_local_slot + Duration::days(1)
                }
            }
        }
    }

    /// Convenience wrapper using the default `+08:00` (480 min) offset.
    pub fn next_slot_after(self, after_utc: OffsetDateTime) -> OffsetDateTime {
        self.next_slot_after_with_offset(after_utc, 480)
    }
}

impl fmt::Display for SourceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DayBasis {
    Utc,
    Local,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorKind {
    Auth,
    RateLimited,
    Network,
    Upstream,
    Parse,
}

impl ErrorKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auth => "auth",
            Self::RateLimited => "rate_limited",
            Self::Network => "network",
            Self::Upstream => "upstream",
            Self::Parse => "parse",
        }
    }

    pub fn is_retryable(self) -> bool {
        matches!(self, Self::RateLimited | Self::Network | Self::Upstream)
    }
}

/// Failure returned by an adapter fetch.
#[derive(Debug, Clone, thiserror::Error)]
#[error("{kind:?} (status={http_status:?}): {message}")]
pub struct FetchError {
    pub kind: ErrorKind,
    pub http_status: Option<i32>,
    pub message: String,
    /// Provider wait in seconds, counted from the moment the response arrived.
    pub retry_after_s: Option<u64>,
    /// The same wait as a fixed point in time, so that work done before the error is recorded
    /// does not shorten it.
    pub retry_deadline: Option<Instant>,
    pub cancelled: bool,
}

fn retry_deadline(wait_s: u64) -> Option<Instant> {
    Instant::now().checked_add(std::time::Duration::from_secs(wait_s))
}

impl FetchError {
    /// Attach a provider wait that starts now.
    pub fn with_retry_after(mut self, wait_s: Option<u64>) -> Self {
        self.retry_after_s = wait_s;
        self.retry_deadline = wait_s.and_then(retry_deadline);
        self
    }

    pub fn auth(status: Option<i32>, message: impl Into<String>) -> Self {
        Self {
            kind: ErrorKind::Auth,
            http_status: status,
            message: message.into(),
            retry_after_s: None,
            retry_deadline: None,
            cancelled: false,
        }
    }

    pub fn rate_limited(
        status: Option<i32>,
        retry_after_s: Option<u64>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            kind: ErrorKind::RateLimited,
            http_status: status,
            message: message.into(),
            retry_after_s,
            retry_deadline: retry_after_s.and_then(retry_deadline),
            cancelled: false,
        }
    }

    pub fn network(message: impl Into<String>) -> Self {
        Self {
            kind: ErrorKind::Network,
            http_status: None,
            message: message.into(),
            retry_after_s: None,
            retry_deadline: None,
            cancelled: false,
        }
    }

    pub fn upstream(status: Option<i32>, message: impl Into<String>) -> Self {
        Self {
            kind: ErrorKind::Upstream,
            http_status: status,
            message: message.into(),
            retry_after_s: None,
            retry_deadline: None,
            cancelled: false,
        }
    }

    pub fn parse(message: impl Into<String>) -> Self {
        Self {
            kind: ErrorKind::Parse,
            http_status: None,
            message: message.into(),
            retry_after_s: None,
            retry_deadline: None,
            cancelled: false,
        }
    }

    pub fn cancelled() -> Self {
        Self {
            kind: ErrorKind::Network,
            http_status: None,
            message: "collection cancelled by shutdown signal".to_owned(),
            retry_after_s: None,
            retry_deadline: None,
            cancelled: true,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PartialReason {
    Open,
    Settling,
    Pending,
    Incomplete,
}

impl PartialReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Settling => "settling",
            Self::Pending => "pending",
            Self::Incomplete => "incomplete",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CoverageState {
    Complete,
    Partial(PartialReason),
}

impl CoverageState {
    pub fn state_str(self) -> &'static str {
        match self {
            Self::Complete => "complete",
            Self::Partial(_) => "partial",
        }
    }

    pub fn reason_str(self) -> Option<&'static str> {
        match self {
            Self::Complete => None,
            Self::Partial(r) => Some(r.as_str()),
        }
    }
}

/// One observation row staged in memory for `activity.observation`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObservationRow {
    pub metric: String,
    pub entity: String,
    pub day: Date,
    /// Exact decimal string passed into PostgreSQL as `$n::text::numeric`.
    pub value: String,
    pub unit: String,
    pub estimated: bool,
}

/// One event row staged in memory for `activity.event`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventRow {
    pub external_id: String,
    pub kind: String,
    pub entity: String,
    pub occurred_at: OffsetDateTime,
    pub title: Option<String>,
    pub url: Option<String>,
    pub attrs: serde_json::Value,
}

/// One fetched market price staged in memory for `wealth.put_price`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PriceRow {
    pub symbol: String,
    pub day: Date,
    pub source: String,
    /// Exact positive decimal string.
    pub value: String,
    pub ccy: String,
}

/// Outcome for a single day inside a staged fetch batch (§3.3).
#[derive(Debug, Clone)]
pub enum DayOutcome {
    /// Every slice for this day was certified whole (or explicitly awaiting publication inside lag).
    /// Replaces observations and coverage for this day.
    Certified {
        coverage: CoverageState,
        observations: Vec<ObservationRow>,
        events: Vec<EventRow>,
        prices: Vec<PriceRow>,
    },
    /// A closed day inside a source's settling lag whose bucket has not yet been published.
    /// Writes `partial`/`settling` if the day is not already `complete`, and protects any
    /// existing `complete` row from being overwritten or erased.
    SettlingIfNotComplete,
    /// Provider reported incomplete results or omitted a required slice for this day.
    /// Existing `complete` coverage stays untouched; otherwise certified slices are upserted
    /// and coverage is set to `partial`/`incomplete`.
    Incomplete {
        certified_observations: Vec<ObservationRow>,
        certified_events: Vec<EventRow>,
        certified_prices: Vec<PriceRow>,
    },
    /// Stale-day catch-up for newly added entities (repositories) on a day where other
    /// entities are already certified. Replaces observations only for `entities` and refreshes
    /// `activity.coverage.fetched_at`.
    MergeCertifiedEntities {
        entities: Vec<String>,
        observations: Vec<ObservationRow>,
        events: Vec<EventRow>,
    },
    /// Incomplete stale-day catch-up for newly added entities. A `complete` day stays untouched
    /// and due; otherwise certified slices are upserted and coverage is `partial`/`incomplete`.
    MergeIncompleteEntities {
        certified_observations: Vec<ObservationRow>,
        certified_events: Vec<EventRow>,
    },
}

impl DayOutcome {
    fn is_incomplete(&self) -> bool {
        matches!(
            self,
            Self::Incomplete { .. } | Self::MergeIncompleteEntities { .. }
        )
    }
}

/// A complete staged result returned by an adapter before any database write.
#[derive(Debug, Clone)]
pub struct FetchedBatch {
    pub days: Vec<(Date, DayOutcome)>,
    /// Additional events (for example refreshed still-open older PRs) upserted without
    /// altering coverage for their opening day.
    pub extra_events: Vec<EventRow>,
    /// Price rows dated outside the coverage window (never future).
    pub extra_prices: Vec<PriceRow>,
    /// Observations dated outside the coverage window (never future).
    pub extra_observations: Vec<ObservationRow>,
    pub data_as_of: Option<OffsetDateTime>,
    pub incomplete: bool,
    pub first_uncertified_day: Option<Date>,
    /// GitHub: repositories without a whole answer, by day.
    pub uncertified_entities: BTreeMap<Date, BTreeSet<String>>,
}

impl FetchedBatch {
    pub fn new() -> Self {
        Self {
            days: Vec::new(),
            extra_events: Vec::new(),
            extra_prices: Vec::new(),
            extra_observations: Vec::new(),
            data_as_of: None,
            incomplete: false,
            first_uncertified_day: None,
            uncertified_entities: BTreeMap::new(),
        }
    }
}

impl FetchedBatch {
    /// True when at least one day was answered in full.
    pub fn certifies_any_day(&self) -> bool {
        self.days
            .iter()
            .any(|(_, outcome)| matches!(outcome, DayOutcome::Certified { .. }))
    }

    /// Days without a whole answer.
    pub fn uncertified_days(&self) -> impl Iterator<Item = Date> + '_ {
        self.days
            .iter()
            .filter(|(_, outcome)| outcome.is_incomplete())
            .map(|(day, _)| *day)
    }

    /// Days with a whole answer.
    pub fn certified_days(&self) -> impl Iterator<Item = Date> + '_ {
        self.days
            .iter()
            .filter(|(_, outcome)| !outcome.is_incomplete())
            .map(|(day, _)| *day)
    }

    /// Drop the other days; only the days that are kept decide whether the batch is incomplete.
    /// An answer that calls itself incomplete without naming a day stays incomplete.
    pub fn keep_days(&mut self, keep: impl Fn(Date) -> bool) {
        let names_no_day = self.incomplete && self.uncertified_days().next().is_none();
        self.days.retain(|(day, _)| keep(*day));
        self.uncertified_entities.retain(|day, _| keep(*day));
        self.first_uncertified_day = self.uncertified_days().min();
        self.incomplete = names_no_day || self.first_uncertified_day.is_some();
    }
}

impl Default for FetchedBatch {
    fn default() -> Self {
        Self::new()
    }
}

/// Fetch window passed to an adapter.
#[derive(Debug, Clone, Copy)]
pub struct FetchWindow {
    pub from: Date,
    pub to: Date,
    pub now_utc: OffsetDateTime,
    pub local_offset_minutes: i32,
    pub is_backfill: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::{format_date, format_rfc3339, parse_date, parse_rfc3339};

    #[test]
    fn default_slots_match_contract_8_2_and_anchor_to_local_offset() {
        let t = parse_rfc3339("2026-12-28T01:05:00Z").unwrap();
        assert_eq!(
            format_rfc3339(SourceId::Github.next_slot_after(t)),
            "2026-12-28T02:05:00Z"
        );
        let t2 = parse_rfc3339("2026-12-28T01:02:00Z").unwrap();
        assert_eq!(
            format_rfc3339(SourceId::Anthropic.next_slot_after(t2)),
            "2026-12-28T02:02:00Z"
        );
        // +08:00: 06:30 SGT = 22:30Z, 07:00 SGT = 23:00Z.
        let t3 = parse_rfc3339("2026-12-27T22:30:00Z").unwrap();
        assert_eq!(
            format_rfc3339(SourceId::Fx.next_slot_after_with_offset(t3, 480)),
            "2026-12-28T22:30:00Z"
        );
        let t4 = parse_rfc3339("2026-12-27T23:00:00Z").unwrap();
        assert_eq!(
            format_rfc3339(SourceId::Yahoo.next_slot_after_with_offset(t4, 480)),
            "2026-12-28T23:00:00Z"
        );
        // -05:00 (-300 min): 06:30 EST = 11:30Z, 07:00 EST = 12:00Z.
        let t5 = parse_rfc3339("2026-12-28T10:00:00Z").unwrap();
        assert_eq!(
            format_rfc3339(SourceId::Fx.next_slot_after_with_offset(t5, -300)),
            "2026-12-28T11:30:00Z"
        );
        assert_eq!(
            format_rfc3339(SourceId::Yahoo.next_slot_after_with_offset(t5, -300)),
            "2026-12-28T12:00:00Z"
        );
    }

    #[test]
    fn initial_start_dates_match_depths_and_anthropic_floor() {
        let today = parse_date("2026-12-28").unwrap();
        assert_eq!(
            format_date(SourceId::Github.initial_start_date(today)),
            "2025-12-29"
        );
        assert_eq!(
            format_date(SourceId::Anthropic.initial_start_date(today)),
            "2026-01-01"
        );
        assert_eq!(
            format_date(SourceId::OpenRouter.initial_start_date(today)),
            "2026-11-28"
        );
        assert_eq!(
            format_date(SourceId::Aws.initial_start_date(today)),
            "2026-09-30"
        );
        assert_eq!(
            format_date(SourceId::CoinGecko.initial_start_date(today)),
            "2026-12-28"
        );
    }
}
