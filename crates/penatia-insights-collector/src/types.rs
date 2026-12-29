//! Core domain types shared by adapters, runner, and store (Contract §3.3, §6.2, §8.2).

use std::fmt;

use time::{Date, OffsetDateTime};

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

    /// Whether this source triggers `wealth.rebuild_snapshots` when it writes prices/rates.
    pub fn affects_wealth_snapshots(self) -> bool {
        matches!(self, Self::Fx | Self::Yahoo | Self::CoinGecko)
    }

    /// Compute the next scheduled UTC slot strictly after `after_utc` (§8.2).
    ///
    /// - Hourly sources (`github` at `:05`, `anthropic` & `openai` at `:02`)
    /// - Daily sources (`fixed` 00:00Z, `openrouter` & `aws` 01:00Z, `fx` 22:30Z, `yahoo` & `coingecko` 23:00Z)
    pub fn next_slot_after(self, after_utc: OffsetDateTime) -> OffsetDateTime {
        use time::{Duration, PrimitiveDateTime, Time};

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
            Self::Fixed
            | Self::OpenRouter
            | Self::Aws
            | Self::Fx
            | Self::Yahoo
            | Self::CoinGecko => {
                let (h, m) = match self {
                    Self::Fixed => (0, 0),
                    Self::OpenRouter | Self::Aws => (1, 0),
                    Self::Fx => (22, 30),
                    Self::Yahoo | Self::CoinGecko => (23, 0),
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
        }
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
    pub retry_after_s: Option<u64>,
}

impl FetchError {
    pub fn auth(status: Option<i32>, message: impl Into<String>) -> Self {
        Self {
            kind: ErrorKind::Auth,
            http_status: status,
            message: message.into(),
            retry_after_s: None,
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
        }
    }

    pub fn network(message: impl Into<String>) -> Self {
        Self {
            kind: ErrorKind::Network,
            http_status: None,
            message: message.into(),
            retry_after_s: None,
        }
    }

    pub fn upstream(status: Option<i32>, message: impl Into<String>) -> Self {
        Self {
            kind: ErrorKind::Upstream,
            http_status: status,
            message: message.into(),
            retry_after_s: None,
        }
    }

    pub fn parse(message: impl Into<String>) -> Self {
        Self {
            kind: ErrorKind::Parse,
            http_status: None,
            message: message.into(),
            retry_after_s: None,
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
    /// Provider reported incomplete results or omitted a required slice for this day.
    /// Existing `complete` coverage stays untouched; otherwise certified slices are upserted
    /// and coverage is set to `partial`/`incomplete`.
    Incomplete {
        certified_observations: Vec<ObservationRow>,
        certified_events: Vec<EventRow>,
        certified_prices: Vec<PriceRow>,
    },
}

/// A complete staged result returned by an adapter before any database write.
#[derive(Debug, Clone)]
pub struct FetchedBatch {
    pub days: Vec<(Date, DayOutcome)>,
    /// Additional events (for example refreshed still-open older PRs) upserted without
    /// altering coverage for their opening day.
    pub extra_events: Vec<EventRow>,
    /// Price rows dated outside the coverage window (e.g. a carried trading day's close).
    pub extra_prices: Vec<PriceRow>,
    /// Observations whose date falls outside the coverage window (if any).
    pub extra_observations: Vec<ObservationRow>,
    /// Next cursor (dates and page numbers only; never URLs or credentials).
    pub next_cursor: Option<serde_json::Value>,
    pub data_as_of: Option<OffsetDateTime>,
    pub incomplete: bool,
    pub first_uncertified_day: Option<Date>,
}

impl FetchedBatch {
    pub fn new() -> Self {
        Self {
            days: Vec::new(),
            extra_events: Vec::new(),
            extra_prices: Vec::new(),
            extra_observations: Vec::new(),
            next_cursor: None,
            data_as_of: None,
            incomplete: false,
            first_uncertified_day: None,
        }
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
    use crate::clock::{format_rfc3339, parse_rfc3339};

    #[test]
    fn default_slots_match_contract_8_2() {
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
        let t3 = parse_rfc3339("2026-12-27T22:30:00Z").unwrap();
        assert_eq!(
            format_rfc3339(SourceId::Fx.next_slot_after(t3)),
            "2026-12-28T22:30:00Z"
        );
        let t4 = parse_rfc3339("2026-12-27T23:00:00Z").unwrap();
        assert_eq!(
            format_rfc3339(SourceId::Yahoo.next_slot_after(t4)),
            "2026-12-28T23:00:00Z"
        );
    }
}
