//! PostgreSQL storage layer for `insights_collector` and `insights_config` (Contract B §3.2–§3.3).
//!
//! - Never runs migrations and never connects as the database owner.
//! - Parses effective connection settings and validates the exact required role BEFORE
//!   making any TCP connection, then keeps server-side `current_user` check as defense-in-depth.
//! - Bounds individual connection attempts and never prints database URLs or passwords in logs.
//! - Serializes config sync against fetched commits (`CONFIG_SYNC_LOCK_KEY`) and
//!   bill edits against fixed posting (`BILL_ADVISORY_LOCK_KEY`).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;
use std::str::FromStr;
use std::time::Duration;

use time::{Date, OffsetDateTime};
use tokio_postgres::{Client, Config as PgConfig, GenericClient, NoTls, Transaction};
use tracing::{info, warn};
use url::Url;

use crate::adapters::CommitStatsCache;
use crate::clock::{
    end_of_day_utc, format_date, format_rfc3339, local_date, parse_date, parse_rfc3339, sub_days,
};
use crate::config::InsightsConfig;
use crate::redact::redact_error;
use crate::types::{
    DayOutcome, EventRow, FetchError, FetchedBatch, ObservationRow, PriceRow, SourceId,
};

/// Advisory lock key shared by `sync-config` and fixed-bill posting (§3.3).
pub const BILL_ADVISORY_LOCK_KEY: i64 = 7310018;

/// Advisory lock key serializing `sync-config` against fetched run commits so a
/// newly added repository or source disablement cannot be clobbered by an in-flight run.
pub const CONFIG_SYNC_LOCK_KEY: i64 = 7310019;

/// Default bounded startup wait (§1 A11): 60 tries × 10 s.
pub const DEFAULT_MAX_STARTUP_ATTEMPTS: usize = 60;
pub const DEFAULT_STARTUP_RETRY_DELAY: Duration = Duration::from_secs(10);
pub const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Copy)]
pub struct StartupOptions {
    pub max_attempts: usize,
    pub retry_delay: Duration,
    pub connect_timeout: Duration,
}

impl Default for StartupOptions {
    fn default() -> Self {
        Self {
            max_attempts: DEFAULT_MAX_STARTUP_ATTEMPTS,
            retry_delay: DEFAULT_STARTUP_RETRY_DELAY,
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("configuration error: {0}")]
    Config(String),
    #[error("wrong database role: expected '{expected}', got '{actual}'")]
    WrongRole { expected: String, actual: String },
    #[error("database not ready after {attempts} attempts: {reason}")]
    StartupTimeout { attempts: usize, reason: String },
    #[error("stale configuration plan: {0}")]
    StaleConfig(String),
    #[error("collection incomplete: {0}")]
    Incomplete(String),
    #[error("database error: {0}")]
    Database(String),
}

impl StoreError {
    fn from_pg(err: tokio_postgres::Error) -> Self {
        let msg = if let Some(db) = err.as_db_error() {
            format!("{} ({})", db.message(), db.code().code())
        } else {
            "postgresql driver error".to_owned()
        };
        Self::Database(msg)
    }
}

/// Resolve a database URL from either an environment variable or a `*_FILE` environment variable.
/// Empty strings count as absent. Validates syntax, non-empty password, and required role
/// BEFORE any network connection is attempted.
pub fn resolve_database_url(
    url_env: &str,
    file_env: &str,
    expected_role: &str,
) -> Result<String, StoreError> {
    let raw = match std::env::var(file_env) {
        Ok(path) if !path.trim().is_empty() => fs::read_to_string(Path::new(path.trim()))
            .map_err(|_| StoreError::Config(format!("{file_env} could not be read")))?
            .trim()
            .to_owned(),
        _ => match std::env::var(url_env) {
            Ok(v) if !v.trim().is_empty() => v.trim().to_owned(),
            _ => {
                return Err(StoreError::Config(format!(
                    "{url_env} (or {file_env}) is required and must be non-empty"
                )));
            }
        },
    };

    validate_database_url_for_role(&raw, expected_role, url_env)?;
    Ok(raw)
}

/// Validate PostgreSQL URL syntax, non-empty password, and exact effective user role
/// BEFORE opening any TCP socket.
pub fn validate_database_url_for_role(
    raw: &str,
    expected_role: &str,
    label: &str,
) -> Result<(), StoreError> {
    if raw.trim().is_empty() {
        return Err(StoreError::Config(format!("{label} must not be empty")));
    }
    let parsed_url = Url::parse(raw)
        .map_err(|_| StoreError::Config(format!("{label} is not a valid PostgreSQL URL")))?;
    if !matches!(parsed_url.scheme(), "postgres" | "postgresql") {
        return Err(StoreError::Config(format!(
            "{label} must use the postgres:// or postgresql:// scheme"
        )));
    }

    // Parse with tokio_postgres::Config so query parameters (e.g. ?user=postgres&password=...)
    // are also evaluated identically to the actual driver.
    let pg_cfg = PgConfig::from_str(raw)
        .map_err(|_| StoreError::Config(format!("{label} is not a valid PostgreSQL config")))?;

    let effective_user = pg_cfg.get_user().unwrap_or("");
    if effective_user != expected_role {
        return Err(StoreError::WrongRole {
            expected: expected_role.to_owned(),
            actual: if effective_user.is_empty() {
                "<unset>".to_owned()
            } else {
                effective_user.to_owned()
            },
        });
    }

    let has_pw = pg_cfg.get_password().is_some_and(|pw| !pw.is_empty());
    if !has_pw {
        return Err(StoreError::Config(format!(
            "{label} has an empty or missing password"
        )));
    }
    Ok(())
}

/// Validate basic URL + password (used by tests checking empty password rejection).
pub fn validate_database_url(raw: &str, label: &str) -> Result<(), StoreError> {
    if raw.trim().is_empty() {
        return Err(StoreError::Config(format!("{label} must not be empty")));
    }
    let parsed_url = Url::parse(raw)
        .map_err(|_| StoreError::Config(format!("{label} is not a valid PostgreSQL URL")))?;
    if !matches!(parsed_url.scheme(), "postgres" | "postgresql") {
        return Err(StoreError::Config(format!(
            "{label} must use the postgres:// or postgresql:// scheme"
        )));
    }
    let pg_cfg = PgConfig::from_str(raw)
        .map_err(|_| StoreError::Config(format!("{label} is not a valid PostgreSQL config")))?;
    if !pg_cfg.get_password().is_some_and(|pw| !pw.is_empty()) {
        return Err(StoreError::Config(format!(
            "{label} has an empty or missing password"
        )));
    }
    Ok(())
}

/// Connect to PostgreSQL as `expected_role`, waiting politely for the database,
/// login readiness, and `activity.source` schema existence (§1 A11, §3.2).
///
/// Rejects wrong roles BEFORE any TCP connection is attempted, bounds every connect
/// attempt with `connect_timeout`, and never prints database URLs or passwords in logs.
pub async fn connect_as_role(
    url: &str,
    expected_role: &str,
    opts: StartupOptions,
) -> Result<Client, StoreError> {
    // 1. Pre-connect validation (rejects wrong role or empty password with ZERO TCP contact).
    validate_database_url_for_role(url, expected_role, "database URL")?;
    let pg_cfg = PgConfig::from_str(url)
        .map_err(|_| StoreError::Config("invalid PostgreSQL config".to_owned()))?;
    let pw_secret: Vec<String> = pg_cfg
        .get_password()
        .and_then(|b| std::str::from_utf8(b).ok())
        .map(|s| vec![s.to_owned()])
        .unwrap_or_default();
    let secret_refs: Vec<&str> = pw_secret.iter().map(String::as_str).collect();

    let max_attempts = opts.max_attempts.max(1);

    for attempt in 1..=max_attempts {
        let connect_res =
            tokio::time::timeout(opts.connect_timeout, tokio_postgres::connect(url, NoTls)).await;
        match connect_res {
            Ok(Ok((client, connection))) => {
                tokio::spawn(async move {
                    if let Err(err) = connection.await {
                        warn!(error = %redact_error(&err.to_string(), &[]), "postgres connection closed");
                    }
                });

                // 2. Server-side defense-in-depth role check.
                let row = client
                    .query_one("SELECT current_user::text", &[])
                    .await
                    .map_err(StoreError::from_pg)?;
                let actual: String = row.get(0);
                if actual != expected_role {
                    return Err(StoreError::WrongRole {
                        expected: expected_role.to_owned(),
                        actual,
                    });
                }

                // 3. Wait for migration 0007 (`activity.source`).
                let reg_row = client
                    .query_one("SELECT to_regclass('activity.source') IS NOT NULL", &[])
                    .await
                    .map_err(StoreError::from_pg)?;
                let schema_exists: bool = reg_row.get(0);
                if schema_exists {
                    info!(role = %actual, "connected to Insights database");
                    return Ok(client);
                }

                if attempt == max_attempts {
                    return Err(StoreError::StartupTimeout {
                        attempts: max_attempts,
                        reason: "schema activity.source does not exist".to_owned(),
                    });
                }
                warn!(
                    role = %expected_role,
                    attempt,
                    max_attempts,
                    "waiting for Insights schema (activity.source not yet present)"
                );
            }
            Ok(Err(err)) => {
                let reason = if let Some(db) = err.as_db_error() {
                    format!("database login rejected ({})", db.code().code())
                } else {
                    redact_error("database connection attempt failed", &secret_refs)
                };
                if attempt == max_attempts {
                    return Err(StoreError::StartupTimeout {
                        attempts: max_attempts,
                        reason,
                    });
                }
                warn!(
                    role = %expected_role,
                    attempt,
                    max_attempts,
                    reason = %reason,
                    "waiting for Insights database login"
                );
            }
            Err(_) => {
                let reason = "database connection attempt timed out".to_owned();
                if attempt == max_attempts {
                    return Err(StoreError::StartupTimeout {
                        attempts: max_attempts,
                        reason,
                    });
                }
                warn!(
                    role = %expected_role,
                    attempt,
                    max_attempts,
                    "waiting for Insights database (connect timeout)"
                );
            }
        }

        tokio::time::sleep(opts.retry_delay).await;
    }

    Err(StoreError::StartupTimeout {
        attempts: max_attempts,
        reason: "exhausted startup attempts".to_owned(),
    })
}

/// Source state row read from `activity.source`.
#[derive(Debug, Clone)]
pub struct SourceRow {
    pub id: SourceId,
    pub configured: bool,
    pub interval_s: i32,
    pub lag_s: i32,
    pub estimated: bool,
    pub cursor: Option<serde_json::Value>,
    pub backfill_cursor: Option<serde_json::Value>,
    pub last_attempt_at: Option<OffsetDateTime>,
    pub last_success_at: Option<OffsetDateTime>,
    pub last_failure_at: Option<OffsetDateTime>,
    pub last_incomplete_at: Option<OffsetDateTime>,
    pub next_attempt_at: Option<OffsetDateTime>,
    pub data_as_of: Option<OffsetDateTime>,
    pub covered_through: Option<Date>,
}

/// Market holding read by price adapters (`yahoo`, `coingecko`) from `wealth.holding`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MarketHolding {
    pub id: String,
    pub symbol: String,
    pub ccy: String,
    pub price_source: String,
    pub opened_on: Date,
    pub closed_on: Option<Date>,
}

/// Active repo row read from `activity.repo`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveRepoRow {
    pub id: String,
    pub added_at: OffsetDateTime,
}

/// Controls which `activity.source` columns `write_fetched_run` updates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteMode {
    /// The whole live run is this one batch: data and run outcome commit together (§3.3 #3, #4).
    LiveFinal,
    /// The live window of a run that still has older days to fetch. Commits data and progress;
    /// the outcome is written afterwards by [`CollectorStore::finish_live_run`].
    LiveDeferred,
    /// Older days fetched after the live window. Like `LiveDeferred`, but never touches
    /// `data_as_of`, which describes the newest data.
    History,
    /// Explicit `backfill` command: owns ONLY `backfill_cursor` (§3.3 #5).
    Backfill,
}

/// What a run asked the provider for, captured before fetching. Every commit compares it again
/// under `CONFIG_SYNC_LOCK_KEY`, so that a config change during the fetch cannot stamp
/// repositories, holdings or local days as collected that the answer never covered.
#[derive(Debug, Clone, Default)]
pub struct ExpectedPlan {
    /// Visible GitHub repositories with their `added_at`.
    pub repos: Option<BTreeMap<String, OffsetDateTime>>,
    /// Market holdings of the price source being fetched.
    pub holdings: Option<Vec<MarketHolding>>,
    /// Local day boundary, for sources with local days.
    pub local_offset_minutes: Option<i32>,
}

/// Database handle for the `insights_collector` role.
pub struct CollectorStore {
    client: Client,
    commit_stats_cache: CommitStatsCache,
}

impl CollectorStore {
    pub async fn connect(url: &str, opts: StartupOptions) -> Result<Self, StoreError> {
        let client = connect_as_role(url, "insights_collector", opts).await?;
        Ok(Self {
            client,
            commit_stats_cache: CommitStatsCache::default(),
        })
    }

    /// In-memory GitHub commit statistics, kept for the life of the process: the numbers of a
    /// SHA never change, so hourly runs need not request them again.
    pub fn commit_stats_cache(&self) -> CommitStatsCache {
        self.commit_stats_cache.clone()
    }

    pub fn client(&self) -> &Client {
        &self.client
    }

    /// Try to acquire the per-source session advisory lock without blocking; returns true if acquired.
    pub async fn try_lock_source(&self, source: SourceId) -> Result<bool, StoreError> {
        let row = self
            .client
            .query_one(
                "SELECT pg_try_advisory_lock($1)",
                &[&source.advisory_lock_key()],
            )
            .await
            .map_err(StoreError::from_pg)?;
        Ok(row.get(0))
    }

    /// Release the per-source session advisory lock.
    pub async fn unlock_source(&self, source: SourceId) -> Result<(), StoreError> {
        let _ = self
            .client
            .execute(
                "SELECT pg_advisory_unlock($1)",
                &[&source.advisory_lock_key()],
            )
            .await;
        Ok(())
    }

    /// Read all source rows in catalogue order.
    pub async fn load_sources(&self) -> Result<Vec<SourceRow>, StoreError> {
        let rows = self
            .client
            .query(
                "SELECT id, configured, interval_s, lag_s, estimated, \
                        cursor::text, backfill_cursor::text, \
                        to_char(last_attempt_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.US\"Z\"'), \
                        to_char(last_success_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.US\"Z\"'), \
                        to_char(last_failure_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.US\"Z\"'), \
                        to_char(last_incomplete_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.US\"Z\"'), \
                        to_char(next_attempt_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.US\"Z\"'), \
                        to_char(data_as_of AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.US\"Z\"'), \
                        covered_through::text \
                 FROM activity.source \
                 ORDER BY sort",
                &[],
            )
            .await
            .map_err(StoreError::from_pg)?;

        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let id_str: String = row.get(0);
            let id = SourceId::parse(&id_str).map_err(StoreError::Database)?;
            let cursor_s: Option<String> = row.get(5);
            let backfill_s: Option<String> = row.get(6);
            let cursor = cursor_s
                .as_deref()
                .map(serde_json::from_str)
                .transpose()
                .map_err(|_| StoreError::Database("invalid cursor json".to_owned()))?;
            let backfill_cursor = backfill_s
                .as_deref()
                .map(serde_json::from_str)
                .transpose()
                .map_err(|_| StoreError::Database("invalid backfill_cursor json".to_owned()))?;

            let parse_opt_ts = |col: usize| -> Result<Option<OffsetDateTime>, StoreError> {
                let v: Option<String> = row.get(col);
                v.as_deref()
                    .map(parse_rfc3339)
                    .transpose()
                    .map_err(StoreError::Database)
            };
            let covered_s: Option<String> = row.get(13);
            let covered_through = covered_s
                .as_deref()
                .map(parse_date)
                .transpose()
                .map_err(StoreError::Database)?;

            out.push(SourceRow {
                id,
                configured: row.get(1),
                interval_s: row.get(2),
                lag_s: row.get(3),
                estimated: row.get(4),
                cursor,
                backfill_cursor,
                last_attempt_at: parse_opt_ts(7)?,
                last_success_at: parse_opt_ts(8)?,
                last_failure_at: parse_opt_ts(9)?,
                last_incomplete_at: parse_opt_ts(10)?,
                next_attempt_at: parse_opt_ts(11)?,
                data_as_of: parse_opt_ts(12)?,
                covered_through,
            });
        }
        Ok(out)
    }

    pub async fn load_source(&self, id: SourceId) -> Result<SourceRow, StoreError> {
        let all = self.load_sources().await?;
        all.into_iter().find(|s| s.id == id).ok_or_else(|| {
            StoreError::Database(format!(
                "source '{}' missing from activity.source",
                id.as_str()
            ))
        })
    }

    /// Read configured `local_utc_offset_minutes` from `activity.setting` (fallback 480).
    pub async fn load_local_utc_offset_minutes(&self) -> Result<i32, StoreError> {
        query_local_offset(&self.client).await
    }

    /// Read visible repositories from `activity.repo`.
    pub async fn load_visible_repos(&self) -> Result<Vec<ActiveRepoRow>, StoreError> {
        query_visible_repos(&self.client).await
    }

    /// Find existing coverage days for `github` whose `fetched_at` is older than a visible repo's `added_at` (§3.3),
    /// returning each stale day together with the list of visible repo IDs whose `added_at > fetched_at`.
    pub async fn stale_github_days_with_new_repos(
        &self,
    ) -> Result<Vec<(Date, Vec<String>)>, StoreError> {
        let rows = self
            .client
            .query(
                "SELECT c.day::text, array_agg(r.id ORDER BY r.id) \
                 FROM activity.coverage c \
                 JOIN activity.repo r ON NOT r.hidden AND r.added_at > c.fetched_at \
                 WHERE c.source = 'github' \
                 GROUP BY c.day \
                 ORDER BY c.day ASC",
                &[],
            )
            .await
            .map_err(StoreError::from_pg)?;
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let s: String = row.get(0);
            let repos: Vec<String> = row.get(1);
            out.push((parse_date(&s).map_err(StoreError::Database)?, repos));
        }
        Ok(out)
    }

    /// Find existing coverage days for `github` whose `fetched_at` is older than a visible repo's `added_at` (§3.3).
    pub async fn stale_github_days_for_new_repos(&self) -> Result<Vec<Date>, StoreError> {
        Ok(self
            .stale_github_days_with_new_repos()
            .await?
            .into_iter()
            .map(|(d, _)| d)
            .collect())
    }

    /// Older days that still need fetching, oldest first: days in `[floor, to]` whose coverage row
    /// is not `complete`, and days from `uncollected_from` on without any coverage row.
    pub async fn load_open_days(
        &self,
        source: SourceId,
        floor: Date,
        uncollected_from: Option<Date>,
        to: Date,
    ) -> Result<Vec<Date>, StoreError> {
        let rows = self
            .client
            .query(
                "SELECT g::date::text \
                 FROM generate_series($2::text::date, $3::text::date, interval '1 day') AS g \
                 LEFT JOIN activity.coverage c ON c.source = $1 AND c.day = g::date \
                 WHERE c.state <> 'complete' \
                    OR (c.state IS NULL AND g::date >= $4::text::date) \
                 ORDER BY g",
                &[
                    &source.as_str(),
                    &format_date(floor),
                    &format_date(to),
                    &uncollected_from.map(format_date),
                ],
            )
            .await
            .map_err(StoreError::from_pg)?;
        rows.iter()
            .map(|r| parse_date(r.get(0)).map_err(StoreError::Database))
            .collect()
    }

    /// Oldest day with a coverage row for `source`.
    pub async fn first_covered_day(&self, source: SourceId) -> Result<Option<Date>, StoreError> {
        let day: Option<String> = self
            .client
            .query_one(
                "SELECT min(day)::text FROM activity.coverage WHERE source = $1",
                &[&source.as_str()],
            )
            .await
            .map_err(StoreError::from_pg)?
            .get(0);
        day.as_deref()
            .map(parse_date)
            .transpose()
            .map_err(StoreError::Database)
    }

    /// Load open PR numbers for GitHub so older still-open PRs can be refreshed (§6.2).
    pub async fn load_open_github_prs(&self) -> Result<Vec<(String, u64)>, StoreError> {
        let rows = self
            .client
            .query(
                "SELECT entity, (attrs->>'number')::bigint \
                 FROM activity.event \
                 WHERE source = 'github' \
                   AND kind = 'pull_request' \
                   AND attrs->>'state' = 'open' \
                   AND attrs->>'number' ~ '^[1-9][0-9]*$'",
                &[],
            )
            .await
            .map_err(StoreError::from_pg)?;
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let entity: String = row.get(0);
            let num: i64 = row.get(1);
            if num > 0 {
                out.push((entity, num as u64));
            }
        }
        Ok(out)
    }

    /// Load market holdings for a given price source (`yahoo` or `coingecko`) from `wealth.holding`.
    pub async fn load_market_holdings(
        &self,
        price_source: &str,
    ) -> Result<Vec<MarketHolding>, StoreError> {
        query_market_holdings(&self.client, price_source).await
    }

    /// Dedicated posting transaction for `fixed` bills (§3.3).
    pub async fn post_fixed_bills(
        &mut self,
        at_utc: OffsetDateTime,
        next_attempt_at: OffsetDateTime,
        backfill_range: Option<(Date, Date)>,
    ) -> Result<usize, StoreError> {
        let utc_today = at_utc.date();
        let at_str = format_rfc3339(at_utc);
        let next_str = format_rfc3339(next_attempt_at);

        let tx = self
            .client
            .transaction()
            .await
            .map_err(StoreError::from_pg)?;
        // First statement at READ COMMITTED: serialize against sync-config.
        tx.execute(
            "SELECT pg_advisory_xact_lock($1)",
            &[&BILL_ADVISORY_LOCK_KEY],
        )
        .await
        .map_err(StoreError::from_pg)?;

        // Re-check source activation under the lock.
        let active: bool = tx
            .query_one(
                "SELECT configured FROM activity.source WHERE id = 'fixed'",
                &[],
            )
            .await
            .map_err(StoreError::from_pg)?
            .get(0);
        if !active {
            return Err(StoreError::StaleConfig(
                "fixed source was disabled concurrently".to_owned(),
            ));
        }

        let (from_day, to_day) = match backfill_range {
            Some((from, to)) => {
                let bounded_to = to.min(utc_today);
                if from > bounded_to {
                    tx.commit().await.map_err(StoreError::from_pg)?;
                    return Ok(0);
                }
                (from, bounded_to)
            }
            None => {
                let min_row = tx
                    .query_one(
                        "SELECT MIN(starts_on)::text FROM activity.bill WHERE starts_on <= $1::text::date",
                        &[&format_date(utc_today)],
                    )
                    .await
                    .map_err(StoreError::from_pg)?;
                let min_start: Option<String> = min_row.get(0);
                let earliest_allowed = sub_days(utc_today, 400);
                let from = match min_start {
                    Some(s) => parse_date(&s)
                        .map_err(StoreError::Database)?
                        .max(earliest_allowed),
                    None => utc_today,
                };
                (from, utc_today)
            }
        };

        let from_str = format_date(from_day);
        let to_str = format_date(to_day);

        let charges = tx
            .query(
                "SELECT bill_id, day::text, amount::text \
                 FROM activity.bill_schedule($1::text::date, $2::text::date)",
                &[&from_str, &to_str],
            )
            .await
            .map_err(StoreError::from_pg)?;

        let mut inserted = 0usize;
        for row in &charges {
            let bill_id: String = row.get(0);
            let day_str: String = row.get(1);
            let amount_str: String = row.get(2);
            let n = tx
                .execute(
                    "INSERT INTO activity.observation \
                         (source, metric, entity, day, value, unit, estimated, fetched_at) \
                     VALUES ('fixed', 'cost', $1, $2::text::date, $3::text::numeric, 'USD', false, $4::text::timestamptz) \
                     ON CONFLICT (source, metric, entity, day) DO NOTHING",
                    &[&bill_id, &day_str, &amount_str, &at_str],
                )
                .await
                .map_err(StoreError::from_pg)?;
            inserted += n as usize;
        }

        tx.execute(
            "INSERT INTO activity.coverage (source, day, state, reason, fetched_at) \
             SELECT 'fixed', g::date, 'complete', NULL, $3::text::timestamptz \
             FROM generate_series($1::text::date, $2::text::date, interval '1 day') AS g \
             ON CONFLICT (source, day) DO NOTHING",
            &[&from_str, &to_str, &at_str],
        )
        .await
        .map_err(StoreError::from_pg)?;

        if backfill_range.is_none() {
            let covered_str = format_date(utc_today);
            tx.execute(
                "UPDATE activity.source \
                 SET last_attempt_at = $1::text::timestamptz, \
                     last_success_at = $1::text::timestamptz, \
                     last_failure_at = NULL, \
                     last_error_kind = NULL, \
                     last_error_status = NULL, \
                     last_error = NULL, \
                     next_attempt_at = $2::text::timestamptz, \
                     data_as_of = $1::text::timestamptz, \
                     covered_through = GREATEST(COALESCE(covered_through, $3::text::date), $3::text::date) \
                 WHERE id = 'fixed'",
                &[&at_str, &next_str, &covered_str],
            )
            .await
            .map_err(StoreError::from_pg)?;
        }

        tx.commit().await.map_err(StoreError::from_pg)?;
        Ok(inserted)
    }

    /// Commit a staged fetched-source batch in a single transaction (§3.3 Outcomes 3, 4, 5).
    ///
    /// Acquires `CONFIG_SYNC_LOCK_KEY` and revalidates source activation and [`ExpectedPlan`]
    /// before writing so concurrent config changes cannot corrupt coverage.
    #[allow(clippy::too_many_arguments)]
    pub async fn write_fetched_run(
        &mut self,
        source: SourceId,
        batch: &FetchedBatch,
        at_utc: OffsetDateTime,
        local_offset_minutes: i32,
        next_attempt_at: OffsetDateTime,
        mode: WriteMode,
        backfill_span: Option<(Date, Date)>,
        expected_plan: Option<&ExpectedPlan>,
        override_cursor: Option<Option<&serde_json::Value>>,
    ) -> Result<(), StoreError> {
        let is_backfill = mode == WriteMode::Backfill;
        let source_str = source.as_str();
        let at_str = format_rfc3339(at_utc);
        let next_str = format_rfc3339(next_attempt_at);
        let local_today = local_date(at_utc, local_offset_minutes);

        let tx = self
            .client
            .transaction()
            .await
            .map_err(StoreError::from_pg)?;

        // Serialize against sync-config and verify activation + repo plan before writing.
        tx.execute("SELECT pg_advisory_xact_lock($1)", &[&CONFIG_SYNC_LOCK_KEY])
            .await
            .map_err(StoreError::from_pg)?;

        let active: bool = tx
            .query_one(
                "SELECT configured FROM activity.source WHERE id = $1",
                &[&source_str],
            )
            .await
            .map_err(StoreError::from_pg)?
            .get(0);
        if !active {
            return Err(StoreError::StaleConfig(format!(
                "source '{source_str}' is no longer configured in database"
            )));
        }

        if let Some(plan) = expected_plan {
            verify_plan_tx(&tx, source, plan).await?;
        }

        let mut earliest_wealth_day: Option<Date> = None;
        let mut latest_covered_day: Option<Date> = None;

        for (day, outcome) in &batch.days {
            let day_str = format_date(*day);
            match outcome {
                DayOutcome::Certified {
                    coverage,
                    observations,
                    events,
                    prices,
                } => {
                    let deleted_obs = tx
                        .execute(
                            "DELETE FROM activity.observation WHERE source = $1 AND day = $2::text::date",
                            &[&source_str, &day_str],
                        )
                        .await
                        .map_err(StoreError::from_pg)?;

                    // If an FX rate row was deleted on a certified day, snapshots from this day
                    // onward must be rebuilt even if no new rate is inserted for this day!
                    if source == SourceId::Fx && deleted_obs > 0 {
                        track_min_day(&mut earliest_wealth_day, *day);
                    }

                    tx.execute(
                        "DELETE FROM activity.coverage WHERE source = $1 AND day = $2::text::date",
                        &[&source_str, &day_str],
                    )
                    .await
                    .map_err(StoreError::from_pg)?;

                    for obs in observations {
                        upsert_observation_tx(&tx, source_str, obs, &at_str).await?;
                        if source == SourceId::Fx && obs.metric == "rate" {
                            track_min_day(&mut earliest_wealth_day, obs.day);
                        }
                    }

                    for ev in events {
                        upsert_event_tx(&tx, source_str, ev, &at_str).await?;
                    }

                    for px in prices {
                        put_price_tx(&tx, px, &at_str).await?;
                        track_min_day(&mut earliest_wealth_day, px.day);
                    }

                    tx.execute(
                        "INSERT INTO activity.coverage (source, day, state, reason, fetched_at) \
                         VALUES ($1, $2::text::date, $3, $4, $5::text::timestamptz)",
                        &[
                            &source_str,
                            &day_str,
                            &coverage.state_str(),
                            &coverage.reason_str(),
                            &at_str,
                        ],
                    )
                    .await
                    .map_err(StoreError::from_pg)?;

                    latest_covered_day = Some(latest_covered_day.map_or(*day, |l| l.max(*day)));
                }
                DayOutcome::SettlingIfNotComplete => {
                    let existing = tx
                        .query_opt(
                            "SELECT state FROM activity.coverage WHERE source = $1 AND day = $2::text::date",
                            &[&source_str, &day_str],
                        )
                        .await
                        .map_err(StoreError::from_pg)?;
                    let is_already_complete = existing
                        .as_ref()
                        .map(|r| r.get::<_, String>(0) == "complete")
                        .unwrap_or(false);
                    if !is_already_complete {
                        tx.execute(
                            "INSERT INTO activity.coverage (source, day, state, reason, fetched_at) \
                             VALUES ($1, $2::text::date, 'partial', 'settling', $3::text::timestamptz) \
                             ON CONFLICT (source, day) DO UPDATE \
                             SET state = 'partial', reason = 'settling', fetched_at = EXCLUDED.fetched_at",
                            &[&source_str, &day_str, &at_str],
                        )
                        .await
                        .map_err(StoreError::from_pg)?;
                        latest_covered_day = Some(latest_covered_day.map_or(*day, |l| l.max(*day)));
                    }
                }
                DayOutcome::MergeCertifiedEntities {
                    entities,
                    observations,
                    events,
                } => {
                    tx.execute(
                        "DELETE FROM activity.observation \
                         WHERE source = $1 AND day = $2::text::date AND entity = ANY($3)",
                        &[&source_str, &day_str, entities],
                    )
                    .await
                    .map_err(StoreError::from_pg)?;
                    for obs in observations {
                        upsert_observation_tx(&tx, source_str, obs, &at_str).await?;
                    }
                    for ev in events {
                        upsert_event_tx(&tx, source_str, ev, &at_str).await?;
                    }
                    tx.execute(
                        "UPDATE activity.coverage SET fetched_at = $3::text::timestamptz \
                         WHERE source = $1 AND day = $2::text::date",
                        &[&source_str, &day_str, &at_str],
                    )
                    .await
                    .map_err(StoreError::from_pg)?;
                }
                DayOutcome::MergeIncompleteEntities {
                    certified_observations,
                    certified_events,
                } => {
                    for obs in certified_observations {
                        upsert_observation_tx(&tx, source_str, obs, &at_str).await?;
                    }
                    for ev in certified_events {
                        upsert_event_tx(&tx, source_str, ev, &at_str).await?;
                    }
                    // Preserve any already-`complete` coverage row (and its older `fetched_at`)
                    // so a failed catch-up for a newly added repository never downgrades
                    // previously certified repositories to `partial`/`incomplete` (Fable R2-4).
                    let existing = tx
                        .query_opt(
                            "SELECT state FROM activity.coverage WHERE source = $1 AND day = $2::text::date",
                            &[&source_str, &day_str],
                        )
                        .await
                        .map_err(StoreError::from_pg)?;
                    let is_already_complete = existing
                        .as_ref()
                        .map(|r| r.get::<_, String>(0) == "complete")
                        .unwrap_or(false);
                    if !is_already_complete {
                        tx.execute(
                            "INSERT INTO activity.coverage (source, day, state, reason, fetched_at) \
                             VALUES ($1, $2::text::date, 'partial', 'incomplete', $3::text::timestamptz) \
                             ON CONFLICT (source, day) DO UPDATE \
                             SET state = 'partial', reason = 'incomplete', fetched_at = EXCLUDED.fetched_at",
                            &[&source_str, &day_str, &at_str],
                        )
                        .await
                        .map_err(StoreError::from_pg)?;
                    }
                }
                DayOutcome::Incomplete {
                    certified_observations,
                    certified_events,
                    certified_prices,
                } => {
                    let existing = tx
                        .query_opt(
                            "SELECT state FROM activity.coverage WHERE source = $1 AND day = $2::text::date",
                            &[&source_str, &day_str],
                        )
                        .await
                        .map_err(StoreError::from_pg)?;
                    let is_already_complete = existing
                        .as_ref()
                        .map(|r| r.get::<_, String>(0) == "complete")
                        .unwrap_or(false);

                    if !is_already_complete {
                        for obs in certified_observations {
                            upsert_observation_tx(&tx, source_str, obs, &at_str).await?;
                            if source == SourceId::Fx && obs.metric == "rate" {
                                track_min_day(&mut earliest_wealth_day, obs.day);
                            }
                        }

                        for ev in certified_events {
                            upsert_event_tx(&tx, source_str, ev, &at_str).await?;
                        }

                        for px in certified_prices {
                            put_price_tx(&tx, px, &at_str).await?;
                            track_min_day(&mut earliest_wealth_day, px.day);
                        }

                        tx.execute(
                            "INSERT INTO activity.coverage (source, day, state, reason, fetched_at) \
                             VALUES ($1, $2::text::date, 'partial', 'incomplete', $3::text::timestamptz) \
                             ON CONFLICT (source, day) DO UPDATE \
                             SET state = 'partial', reason = 'incomplete', fetched_at = EXCLUDED.fetched_at",
                            &[&source_str, &day_str, &at_str],
                        )
                        .await
                        .map_err(StoreError::from_pg)?;

                        latest_covered_day = Some(latest_covered_day.map_or(*day, |l| l.max(*day)));
                    }
                }
            }
        }

        for obs in &batch.extra_observations {
            upsert_observation_tx(&tx, source_str, obs, &at_str).await?;
            if source == SourceId::Fx && obs.metric == "rate" {
                track_min_day(&mut earliest_wealth_day, obs.day);
            }
        }

        for ev in &batch.extra_events {
            upsert_event_tx(&tx, source_str, ev, &at_str).await?;
        }

        for px in &batch.extra_prices {
            put_price_tx(&tx, px, &at_str).await?;
            track_min_day(&mut earliest_wealth_day, px.day);
        }

        // Rebuild wealth snapshots after price or FX runs (§3.3).
        if source.affects_wealth_snapshots() {
            let rebuild_range = if is_backfill {
                backfill_span.map(|(f, t)| {
                    let from = earliest_wealth_day.map_or(f, |e| e.min(f));
                    let to = t.max(local_today);
                    (from, to)
                })
            } else {
                earliest_wealth_day.map(|from| (from, local_today))
            };
            if let Some((from, to)) = rebuild_range
                && from <= to
            {
                let from_s = format_date(from);
                let to_s = format_date(to);
                tx.execute(
                    "SELECT wealth.rebuild_snapshots($1::text::date, $2::text::date)",
                    &[&from_s, &to_s],
                )
                .await
                .map_err(StoreError::from_pg)?;
            }
        }

        let effective_cursor: Option<&serde_json::Value> = match override_cursor {
            Some(opt) => opt,
            None => batch.next_cursor.as_ref(),
        };
        let cursor_json = effective_cursor
            .map(serde_json::to_string)
            .transpose()
            .map_err(|_| StoreError::Database("cursor serialization error".to_owned()))?;

        // A removed rate must also take back its freshness, so FX reports the newest stored rate.
        let data_as_of = if source == SourceId::Fx && !is_backfill {
            newest_fx_rate_day_tx(&tx)
                .await?
                .map(|day| end_of_day_utc(day, local_offset_minutes).min(at_utc))
        } else {
            batch.data_as_of
        };
        let exact_data_as_of = source == SourceId::Fx;

        if mode == WriteMode::Backfill {
            // Backfill owns ONLY backfill_cursor (§3.3 #5).
            tx.execute(
                "UPDATE activity.source SET backfill_cursor = $2::text::jsonb WHERE id = $1",
                &[&source_str, &cursor_json],
            )
            .await
            .map_err(StoreError::from_pg)?;
        } else if mode == WriteMode::LiveFinal && !batch.incomplete {
            // Outcome 3: Complete live run.
            let data_as_of_str = data_as_of.map(format_rfc3339);
            let covered_str = latest_covered_day.map(format_date);
            tx.execute(
                "UPDATE activity.source \
                 SET last_attempt_at = $2::text::timestamptz, \
                     last_success_at = $2::text::timestamptz, \
                     last_failure_at = NULL, \
                     last_error_kind = NULL, \
                     last_error_status = NULL, \
                     last_error = NULL, \
                     next_attempt_at = $3::text::timestamptz, \
                     data_as_of = CASE WHEN $7 THEN $4::text::timestamptz \
                         ELSE COALESCE($4::text::timestamptz, data_as_of) END, \
                     covered_through = CASE \
                         WHEN $5::text::date IS NULL THEN covered_through \
                         WHEN covered_through IS NULL THEN $5::text::date \
                         ELSE GREATEST(covered_through, $5::text::date) \
                     END, \
                     cursor = COALESCE($6::text::jsonb, cursor) \
                 WHERE id = $1",
                &[
                    &source_str,
                    &at_str,
                    &next_str,
                    &data_as_of_str,
                    &covered_str,
                    &cursor_json,
                    &exact_data_as_of,
                ],
            )
            .await
            .map_err(StoreError::from_pg)?;
        } else if matches!(mode, WriteMode::LiveDeferred | WriteMode::History) {
            // Data and progress only; `finish_live_run` or `record_failure` writes the outcome.
            let data_as_of_str = data_as_of
                .filter(|_| {
                    exact_data_as_of || (mode == WriteMode::LiveDeferred && !batch.incomplete)
                })
                .map(format_rfc3339);
            let covered_str = latest_covered_day.map(format_date);
            tx.execute(
                "UPDATE activity.source \
                 SET last_attempt_at = $2::text::timestamptz, \
                     next_attempt_at = $3::text::timestamptz, \
                     data_as_of = CASE WHEN $7 THEN $4::text::timestamptz \
                         ELSE COALESCE($4::text::timestamptz, data_as_of) END, \
                     covered_through = GREATEST(covered_through, $5::text::date), \
                     cursor = COALESCE($6::text::jsonb, cursor) \
                 WHERE id = $1",
                &[
                    &source_str,
                    &at_str,
                    &next_str,
                    &data_as_of_str,
                    &covered_str,
                    &cursor_json,
                    &exact_data_as_of,
                ],
            )
            .await
            .map_err(StoreError::from_pg)?;
        } else {
            // Outcome 4: Incomplete (never advances `last_success_at` or `data_as_of`).
            // Record the uncertified gap visibly in `last_error` alongside `last_incomplete_at`.
            let covered_str = latest_covered_day.map(format_date);
            let gap_msg = match batch.first_uncertified_day {
                Some(d) => format!(
                    "day {} could not be certified complete (uncertified gap)",
                    format_date(d)
                ),
                None => {
                    "one or more days could not be certified complete (uncertified gap)".to_owned()
                }
            };
            tx.execute(
                "UPDATE activity.source \
                 SET last_attempt_at = $2::text::timestamptz, \
                     last_incomplete_at = $2::text::timestamptz, \
                     last_error_kind = NULL, \
                     last_error_status = NULL, \
                     last_error = $6, \
                     next_attempt_at = $3::text::timestamptz, \
                     covered_through = CASE \
                         WHEN $4::text::date IS NULL THEN covered_through \
                         WHEN covered_through IS NULL THEN $4::text::date \
                         ELSE GREATEST(covered_through, $4::text::date) \
                     END, \
                     cursor = COALESCE($5::text::jsonb, cursor) \
                 WHERE id = $1",
                &[
                    &source_str,
                    &at_str,
                    &next_str,
                    &covered_str,
                    &cursor_json,
                    &gap_msg,
                ],
            )
            .await
            .map_err(StoreError::from_pg)?;
        }

        tx.commit().await.map_err(StoreError::from_pg)?;
        Ok(())
    }

    /// Write the outcome of a live run whose data was committed in several parts.
    ///
    /// `gap = None` is a complete run (§3.3 #3). `gap = Some(text)` is an incomplete run (§3.3 #4):
    /// `last_success_at` and `data_as_of` do not move and `text` names the open gap.
    pub async fn finish_live_run(
        &mut self,
        source: SourceId,
        at_utc: OffsetDateTime,
        next_attempt_at: OffsetDateTime,
        cursor: &serde_json::Value,
        gap: Option<&str>,
    ) -> Result<(), StoreError> {
        let cursor_json = serde_json::to_string(cursor)
            .map_err(|_| StoreError::Database("cursor serialization error".to_owned()))?;
        let outcome_columns = if gap.is_some() {
            "last_incomplete_at = $2::text::timestamptz"
        } else {
            "last_success_at = $2::text::timestamptz, last_failure_at = NULL"
        };
        self.client
            .execute(
                &format!(
                    "UPDATE activity.source \
                     SET last_attempt_at = $2::text::timestamptz, \
                         next_attempt_at = $3::text::timestamptz, \
                         cursor = $4::text::jsonb, \
                         last_error_kind = NULL, \
                         last_error_status = NULL, \
                         last_error = $5, \
                         {outcome_columns} \
                     WHERE id = $1"
                ),
                &[
                    &source.as_str(),
                    &format_rfc3339(at_utc),
                    &format_rfc3339(next_attempt_at),
                    &cursor_json,
                    &gap,
                ],
            )
            .await
            .map_err(StoreError::from_pg)?;
        Ok(())
    }

    /// Update only `activity.source.cursor` (progress of older days when the run itself failed).
    pub async fn update_live_cursor(
        &mut self,
        source: SourceId,
        cursor: &serde_json::Value,
    ) -> Result<(), StoreError> {
        let source_str = source.as_str();
        let cursor_json = serde_json::to_string(cursor)
            .map_err(|_| StoreError::Database("cursor serialization error".to_owned()))?;
        self.client
            .execute(
                "UPDATE activity.source SET cursor = $2::text::jsonb WHERE id = $1",
                &[&source_str, &cursor_json],
            )
            .await
            .map_err(StoreError::from_pg)?;
        Ok(())
    }

    /// Record a failed live run without touching observations, coverage, events,
    /// cursor, `data_as_of`, or `covered_through` (§3.3 Outcome 2).
    pub async fn record_failure(
        &mut self,
        source: SourceId,
        err: &FetchError,
        secrets: &[&str],
        at_utc: OffsetDateTime,
        next_attempt_at: OffsetDateTime,
    ) -> Result<(), StoreError> {
        let source_str = source.as_str();
        let at_str = format_rfc3339(at_utc);
        let next_str = format_rfc3339(next_attempt_at);
        let kind_str = err.kind.as_str();
        let redacted = redact_error(&err.message, secrets);

        self.client
            .execute(
                "UPDATE activity.source \
                 SET last_attempt_at = $2::text::timestamptz, \
                     last_failure_at = $2::text::timestamptz, \
                     next_attempt_at = $3::text::timestamptz, \
                     last_error_kind = $4, \
                     last_error_status = $5, \
                     last_error = $6 \
                 WHERE id = $1",
                &[
                    &source_str,
                    &at_str,
                    &next_str,
                    &kind_str,
                    &err.http_status,
                    &redacted,
                ],
            )
            .await
            .map_err(StoreError::from_pg)?;
        Ok(())
    }

    /// Explicitly invoke `wealth.rebuild_snapshots(from, to)` (`rebuild-snapshots` CLI command).
    pub async fn rebuild_snapshots(&self, from: Date, to: Date) -> Result<(), StoreError> {
        let from_s = format_date(from);
        let to_s = format_date(to);
        self.client
            .execute(
                "SELECT wealth.rebuild_snapshots($1::text::date, $2::text::date)",
                &[&from_s, &to_s],
            )
            .await
            .map_err(StoreError::from_pg)?;
        Ok(())
    }
}

/// Compare the plan captured before the fetch with the current configuration.
async fn verify_plan_tx(
    tx: &Transaction<'_>,
    source: SourceId,
    plan: &ExpectedPlan,
) -> Result<(), StoreError> {
    if let Some(expected) = &plan.repos {
        let current: BTreeMap<String, OffsetDateTime> = query_visible_repos(tx)
            .await?
            .into_iter()
            .map(|repo| (repo.id, repo.added_at))
            .collect();
        if current != *expected {
            return Err(StoreError::StaleConfig(
                "visible GitHub repository set changed concurrently during fetch; aborting commit"
                    .to_owned(),
            ));
        }
    }
    if let Some(expected) = &plan.holdings
        && query_market_holdings(tx, source.as_str()).await? != *expected
    {
        return Err(StoreError::StaleConfig(format!(
            "market holdings of '{}' changed concurrently during fetch; aborting commit",
            source.as_str()
        )));
    }
    if let Some(expected) = plan.local_offset_minutes
        && query_local_offset(tx).await? != expected
    {
        return Err(StoreError::StaleConfig(
            "the local UTC offset changed concurrently during fetch; aborting commit".to_owned(),
        ));
    }
    Ok(())
}

/// Configured `local_utc_offset_minutes` (fallback 480).
async fn query_local_offset(db: &impl GenericClient) -> Result<i32, StoreError> {
    let row = db
        .query_opt(
            "SELECT value FROM activity.setting WHERE key = 'local_utc_offset_minutes'",
            &[],
        )
        .await
        .map_err(StoreError::from_pg)?;
    match row {
        Some(r) => {
            let v: String = r.get(0);
            v.trim()
                .parse::<i32>()
                .map_err(|_| StoreError::Database("invalid local_utc_offset_minutes".to_owned()))
        }
        None => Ok(480),
    }
}

async fn query_visible_repos(db: &impl GenericClient) -> Result<Vec<ActiveRepoRow>, StoreError> {
    let rows = db
        .query(
            "SELECT id, to_char(added_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.US\"Z\"') \
             FROM activity.repo \
             WHERE NOT hidden \
             ORDER BY id",
            &[],
        )
        .await
        .map_err(StoreError::from_pg)?;
    rows.iter()
        .map(|row| {
            let ts: String = row.get(1);
            Ok(ActiveRepoRow {
                id: row.get(0),
                added_at: parse_rfc3339(&ts).map_err(StoreError::Database)?,
            })
        })
        .collect()
}

async fn query_market_holdings(
    db: &impl GenericClient,
    price_source: &str,
) -> Result<Vec<MarketHolding>, StoreError> {
    let rows = db
        .query(
            "SELECT id, symbol, trim(ccy), price_source, opened_on::text, closed_on::text \
             FROM wealth.holding \
             WHERE kind = 'market' AND price_source = $1 \
             ORDER BY sort, id",
            &[&price_source],
        )
        .await
        .map_err(StoreError::from_pg)?;
    rows.iter()
        .map(|row| {
            let opened: String = row.get(4);
            let closed: Option<String> = row.get(5);
            Ok(MarketHolding {
                id: row.get(0),
                symbol: row.get(1),
                ccy: row.get(2),
                price_source: row.get(3),
                opened_on: parse_date(&opened).map_err(StoreError::Database)?,
                closed_on: closed
                    .as_deref()
                    .map(parse_date)
                    .transpose()
                    .map_err(StoreError::Database)?,
            })
        })
        .collect()
}

/// Newest stored USD/SGD rate day, after this transaction's changes.
async fn newest_fx_rate_day_tx(tx: &Transaction<'_>) -> Result<Option<Date>, StoreError> {
    let day: Option<String> = tx
        .query_one(
            "SELECT max(day)::text FROM activity.observation \
             WHERE source = 'fx' AND metric = 'rate'",
            &[],
        )
        .await
        .map_err(StoreError::from_pg)?
        .get(0);
    day.as_deref()
        .map(parse_date)
        .transpose()
        .map_err(StoreError::Database)
}

fn track_min_day(slot: &mut Option<Date>, day: Date) {
    *slot = Some(slot.map_or(day, |e| e.min(day)));
}

async fn upsert_observation_tx(
    tx: &Transaction<'_>,
    source_str: &str,
    obs: &ObservationRow,
    fetched_at_str: &str,
) -> Result<(), StoreError> {
    let obs_day = format_date(obs.day);
    tx.execute(
        "INSERT INTO activity.observation \
             (source, metric, entity, day, value, unit, estimated, fetched_at) \
         VALUES ($1, $2, $3, $4::text::date, $5::text::numeric, $6, $7, $8::text::timestamptz) \
         ON CONFLICT (source, metric, entity, day) DO UPDATE \
         SET value = EXCLUDED.value, unit = EXCLUDED.unit, \
             estimated = EXCLUDED.estimated, fetched_at = EXCLUDED.fetched_at",
        &[
            &source_str,
            &obs.metric,
            &obs.entity,
            &obs_day,
            &obs.value,
            &obs.unit,
            &obs.estimated,
            &fetched_at_str,
        ],
    )
    .await
    .map_err(StoreError::from_pg)?;
    Ok(())
}

async fn put_price_tx(
    tx: &Transaction<'_>,
    px: &PriceRow,
    fetched_at_str: &str,
) -> Result<(), StoreError> {
    let px_day = format_date(px.day);
    tx.execute(
        "SELECT wealth.put_price($1, $2::text::date, $3, $4::text::numeric, $5, $6::text::timestamptz)",
        &[
            &px.symbol,
            &px_day,
            &px.source,
            &px.value,
            &px.ccy,
            &fetched_at_str,
        ],
    )
    .await
    .map_err(StoreError::from_pg)?;
    Ok(())
}

async fn upsert_event_tx(
    tx: &Transaction<'_>,
    source_str: &str,
    ev: &EventRow,
    fetched_at_str: &str,
) -> Result<(), StoreError> {
    let occ_str = format_rfc3339(ev.occurred_at);
    let attrs_str = serde_json::to_string(&ev.attrs)
        .map_err(|_| StoreError::Database("event attrs json serialization error".to_owned()))?;
    tx.execute(
        "INSERT INTO activity.event \
             (source, external_id, kind, entity, occurred_at, title, url, attrs, fetched_at) \
         VALUES ($1, $2, $3, $4, $5::text::timestamptz, $6, $7, $8::text::jsonb, $9::text::timestamptz) \
         ON CONFLICT (source, external_id) DO UPDATE \
         SET kind = EXCLUDED.kind, \
             entity = EXCLUDED.entity, \
             occurred_at = EXCLUDED.occurred_at, \
             title = EXCLUDED.title, \
             url = EXCLUDED.url, \
             attrs = EXCLUDED.attrs, \
             fetched_at = EXCLUDED.fetched_at",
        &[
            &source_str,
            &ev.external_id,
            &ev.kind,
            &ev.entity,
            &occ_str,
            &ev.title,
            &ev.url,
            &attrs_str,
            &fetched_at_str,
        ],
    )
    .await
    .map_err(StoreError::from_pg)?;
    Ok(())
}

/// Database handle for the `insights_config` role (`sync-config` only).
pub struct ConfigStore {
    client: Client,
}

impl ConfigStore {
    pub async fn connect(url: &str, opts: StartupOptions) -> Result<Self, StoreError> {
        let client = connect_as_role(url, "insights_config", opts).await?;
        Ok(Self { client })
    }

    pub fn client(&self) -> &Client {
        &self.client
    }

    /// Synchronize `insights.toml` into the database in one atomic transaction (§3.3, §6.2).
    pub async fn sync_config(
        &mut self,
        cfg: &InsightsConfig,
        at_utc: OffsetDateTime,
    ) -> Result<(), StoreError> {
        let offset_minutes = cfg.local_utc_offset_minutes().map_err(StoreError::Config)?;
        let utc_today = at_utc.date();
        let utc_today_str = format_date(utc_today);
        let local_today_str = format_date(local_date(at_utc, offset_minutes));
        let at_str = format_rfc3339(at_utc);
        let resolved_repos = cfg.resolved_github_repos().map_err(StoreError::Config)?;

        let tx = self
            .client
            .transaction()
            .await
            .map_err(StoreError::from_pg)?;

        // 1. Advisory locks (bill lock first, then config-sync lock) + bind bill_today.
        tx.execute(
            "SELECT pg_advisory_xact_lock($1)",
            &[&BILL_ADVISORY_LOCK_KEY],
        )
        .await
        .map_err(StoreError::from_pg)?;
        tx.execute("SELECT pg_advisory_xact_lock($1)", &[&CONFIG_SYNC_LOCK_KEY])
            .await
            .map_err(StoreError::from_pg)?;
        tx.execute(
            "SELECT set_config('penatia.bill_today', $1, true)",
            &[&utc_today_str],
        )
        .await
        .map_err(StoreError::from_pg)?;

        // 2. Settings.
        let offset_str = offset_minutes.to_string();
        tx.execute(
            "INSERT INTO activity.setting (key, value) VALUES ('local_utc_offset_minutes', $1) \
             ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value",
            &[&offset_str],
        )
        .await
        .map_err(StoreError::from_pg)?;

        // 3. Repositories: clear slots first so slot swaps never collide on unique index.
        tx.execute(
            "UPDATE activity.repo SET slot = NULL WHERE slot IS NOT NULL",
            &[],
        )
        .await
        .map_err(StoreError::from_pg)?;

        let mut active_repo_ids: Vec<String> = Vec::with_capacity(resolved_repos.len());
        // `added_at` is written once: a repository that is shown again keeps it (§6.2 step 4).
        for repo in &resolved_repos {
            active_repo_ids.push(repo.id.clone());
            tx.execute(
                "INSERT INTO activity.repo (id, name, slot, hidden, added_at) \
                 VALUES ($1, $2, $3, false, $4::text::timestamptz) \
                 ON CONFLICT (id) DO UPDATE \
                 SET name = EXCLUDED.name, \
                     slot = EXCLUDED.slot, \
                     hidden = false",
                &[&repo.id, &repo.name, &repo.slot, &at_str],
            )
            .await
            .map_err(StoreError::from_pg)?;
        }
        tx.execute(
            "UPDATE activity.repo SET hidden = true, slot = NULL WHERE NOT (id = ANY($1))",
            &[&active_repo_ids],
        )
        .await
        .map_err(StoreError::from_pg)?;

        // 4. Bills: closures & deletions BEFORE inserting successors (§3.3).
        let existing_rows = tx
            .query(
                "SELECT id, starts_on::text, ends_on::text FROM activity.bill",
                &[],
            )
            .await
            .map_err(StoreError::from_pg)?;

        let mut existing_bills: BTreeMap<(String, Date), Option<Date>> = BTreeMap::new();
        for r in existing_rows {
            let id: String = r.get(0);
            let s_str: String = r.get(1);
            let e_str: Option<String> = r.get(2);
            let starts = parse_date(&s_str).map_err(StoreError::Database)?;
            let ends = e_str
                .as_deref()
                .map(parse_date)
                .transpose()
                .map_err(StoreError::Database)?;
            existing_bills.insert((id, starts), ends);
        }

        let mut desired_keys: BTreeSet<(String, Date)> = BTreeSet::new();
        for b in &cfg.bills {
            let starts = parse_date(&b.starts_on).map_err(StoreError::Config)?;
            desired_keys.insert((b.id.clone(), starts));
        }

        for ((id, starts_on), cur_ends) in &existing_bills {
            if !desired_keys.contains(&(id.clone(), *starts_on)) {
                let starts_str = format_date(*starts_on);
                if *starts_on > utc_today {
                    tx.execute(
                        "DELETE FROM activity.bill WHERE id = $1 AND starts_on = $2::text::date",
                        &[id, &starts_str],
                    )
                    .await
                    .map_err(|e| {
                        StoreError::Database(format!(
                            "bill '{id}' ({starts_str}) removal rejected: {}",
                            StoreError::from_pg(e)
                        ))
                    })?;
                } else if cur_ends.is_none() || cur_ends.is_some_and(|e| e > utc_today) {
                    tx.execute(
                        "UPDATE activity.bill SET ends_on = $3::text::date WHERE id = $1 AND starts_on = $2::text::date",
                        &[id, &starts_str, &utc_today_str],
                    )
                    .await
                    .map_err(|e| {
                        StoreError::Database(format!(
                            "bill '{id}' ({starts_str}) end-dating rejected: {}",
                            StoreError::from_pg(e)
                        ))
                    })?;
                }
            }
        }

        for b in &cfg.bills {
            let starts = parse_date(&b.starts_on).map_err(StoreError::Config)?;
            if existing_bills.contains_key(&(b.id.clone(), starts)) {
                let starts_str = format_date(starts);
                let dom = i16::from(b.day_of_month);
                let moy = b.month_of_year.map(i16::from);
                tx.execute(
                    "UPDATE activity.bill \
                     SET name = $3, amount = $4::text::numeric, ccy = $5, interval = $6, \
                         day_of_month = $7, month_of_year = $8, ends_on = $9::text::date \
                     WHERE id = $1 AND starts_on = $2::text::date",
                    &[
                        &b.id,
                        &starts_str,
                        &b.name,
                        &b.amount,
                        &b.ccy,
                        &b.interval.as_str(),
                        &dom,
                        &moy,
                        &b.ends_on,
                    ],
                )
                .await
                .map_err(|e| {
                    StoreError::Database(format!(
                        "bill '{}' ({}) update rejected: {}",
                        b.id,
                        b.starts_on,
                        StoreError::from_pg(e)
                    ))
                })?;
            }
        }

        let mut new_bills: Vec<_> = cfg
            .bills
            .iter()
            .filter(|b| {
                parse_date(&b.starts_on)
                    .map(|s| !existing_bills.contains_key(&(b.id.clone(), s)))
                    .unwrap_or(false)
            })
            .collect();
        new_bills.sort_by(|a, b| a.starts_on.cmp(&b.starts_on));

        for b in new_bills {
            let dom = i16::from(b.day_of_month);
            let moy = b.month_of_year.map(i16::from);
            tx.execute(
                "INSERT INTO activity.bill \
                     (id, starts_on, name, amount, ccy, interval, day_of_month, month_of_year, ends_on) \
                 VALUES ($1, $2::text::date, $3, $4::text::numeric, $5, $6, $7, $8, $9::text::date)",
                &[
                    &b.id,
                    &b.starts_on,
                    &b.name,
                    &b.amount,
                    &b.ccy,
                    &b.interval.as_str(),
                    &dom,
                    &moy,
                    &b.ends_on,
                ],
            )
            .await
            .map_err(|e| {
                StoreError::Database(format!(
                    "bill '{}' ({}) insert rejected: {}",
                    b.id,
                    b.starts_on,
                    StoreError::from_pg(e)
                ))
            })?;
        }

        // 5. Budgets.
        for b in &cfg.budgets {
            tx.execute(
                "INSERT INTO activity.budget (scope, effective_from, amount, ccy) \
                 VALUES ($1, $2::text::date, $3::text::numeric, $4) \
                 ON CONFLICT (scope, effective_from) DO UPDATE \
                 SET amount = EXCLUDED.amount, ccy = EXCLUDED.ccy",
                &[&b.scope, &b.effective_from, &b.amount, &b.ccy],
            )
            .await
            .map_err(StoreError::from_pg)?;
        }

        // 6. Wealth accounts, holdings, positions.
        for a in &cfg.accounts {
            tx.execute(
                "INSERT INTO wealth.account (id, name, sort) VALUES ($1, $2, $3) \
                 ON CONFLICT (id) DO UPDATE SET name = EXCLUDED.name, sort = EXCLUDED.sort",
                &[&a.id, &a.name, &a.sort],
            )
            .await
            .map_err(StoreError::from_pg)?;
        }

        for h in &cfg.holdings {
            tx.execute(
                "INSERT INTO wealth.holding \
                     (id, account_id, name, class, ccy, liquid, kind, symbol, price_source, sort, opened_on, closed_on) \
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11::text::date, $12::text::date) \
                 ON CONFLICT (id) DO UPDATE \
                 SET account_id = EXCLUDED.account_id, name = EXCLUDED.name, class = EXCLUDED.class, \
                     ccy = EXCLUDED.ccy, liquid = EXCLUDED.liquid, kind = EXCLUDED.kind, \
                     symbol = EXCLUDED.symbol, price_source = EXCLUDED.price_source, \
                     sort = EXCLUDED.sort, opened_on = EXCLUDED.opened_on, closed_on = EXCLUDED.closed_on",
                &[
                    &h.id,
                    &h.account_id,
                    &h.name,
                    &h.class,
                    &h.ccy,
                    &h.liquid,
                    &h.kind,
                    &h.symbol,
                    &h.price_source,
                    &h.sort,
                    &h.opened_on,
                    &h.closed_on,
                ],
            )
            .await
            .map_err(StoreError::from_pg)?;
        }

        for p in &cfg.positions {
            tx.execute(
                "INSERT INTO wealth.position (holding_id, as_of, quantity, cost_total) \
                 VALUES ($1, $2::text::date, $3::text::numeric, $4::text::numeric) \
                 ON CONFLICT (holding_id, as_of) DO UPDATE \
                 SET quantity = EXCLUDED.quantity, cost_total = EXCLUDED.cost_total",
                &[&p.holding_id, &p.as_of, &p.quantity, &p.cost_total],
            )
            .await
            .map_err(StoreError::from_pg)?;
        }

        // 7. Source activation flags and metadata.
        for id in SourceId::ALL {
            let configured = cfg.is_source_activatable(id);
            let interval_s = id.default_interval_s();
            let lag_s = id.default_lag_s();
            let estimated = id.default_estimated();
            let note = id.default_note();
            tx.execute(
                "UPDATE activity.source \
                 SET configured = $2, interval_s = $3, lag_s = $4, estimated = $5, note = $6 \
                 WHERE id = $1",
                &[
                    &id.as_str(),
                    &configured,
                    &interval_s,
                    &lag_s,
                    &estimated,
                    &note,
                ],
            )
            .await
            .map_err(StoreError::from_pg)?;
        }

        // 8. Final statement of sync-config: refresh wealth snapshots (§3.2, §3.3).
        tx.execute(
            "SELECT wealth.refresh_after_config($1::text::date)",
            &[&local_today_str],
        )
        .await
        .map_err(StoreError::from_pg)?;

        tx.commit().await.map_err(StoreError::from_pg)?;
        Ok(())
    }
}

/// Helper to construct an `auth` failure when a required credential becomes unreadable after activation.
pub fn missing_credential_error(source: SourceId) -> FetchError {
    FetchError::auth(
        None,
        format!(
            "required credential file for {} is missing or unreadable; check mounted secrets",
            source.as_str()
        ),
    )
}
