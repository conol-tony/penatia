//! Collection runner: scheduling, due-source selection, single-run execution,
//! backfill chunking, backoff/jitter, and clean SIGTERM shutdown (Contract §1 A10, §6.2).

use std::time::Duration;

use rand::RngExt;
use reqwest::Client;
use time::{Date, Duration as TimeDuration, OffsetDateTime};
use tracing::{error, info, warn};

use crate::adapters::{AdapterContext, ProviderEndpoints, adapter_for};
use crate::clock::{Clock, format_date, local_date, parse_date, sub_days};
use crate::config::InsightsConfig;
use crate::http::RetryPolicy;
use crate::store::{CollectorStore, SourceRow, StoreError};
use crate::types::{DayBasis, ErrorKind, FetchError, FetchWindow, SourceId};

/// Runner tuning parameters.
#[derive(Debug, Clone, Copy)]
pub struct RunnerOptions {
    /// Maximum jitter added to scheduled next_attempt_at (at most 60 s; 0 in testbed).
    pub max_jitter_s: u64,
    /// Wake-up interval for the scheduler loop (60 s in production).
    pub poll_interval: Duration,
    /// HTTP retry policy for transient failures.
    pub retry: RetryPolicy,
}

impl Default for RunnerOptions {
    fn default() -> Self {
        Self {
            max_jitter_s: 60,
            poll_interval: Duration::from_secs(60),
            retry: RetryPolicy::default(),
        }
    }
}

/// Outcome of attempting one source run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunOutcome {
    SkippedUnconfigured,
    Succeeded,
    Incomplete,
    Failed,
}

/// Decide which configured sources are due at `now_utc`.
pub fn due_sources(sources: &[SourceRow], now_utc: OffsetDateTime) -> Vec<SourceId> {
    sources
        .iter()
        .filter(|s| s.configured && s.next_attempt_at.is_none_or(|t| t <= now_utc))
        .map(|s| s.id)
        .collect()
}

/// Compute next scheduled attempt time for a source after a successful or auth-failed run.
pub fn compute_next_slot(
    source: SourceId,
    now_utc: OffsetDateTime,
    max_jitter_s: u64,
) -> OffsetDateTime {
    let base = source.next_slot_after(now_utc);
    let jitter = if max_jitter_s == 0 {
        0
    } else {
        rand::rng().random_range(0..=max_jitter_s) as i64
    };
    base + TimeDuration::seconds(jitter)
}

/// Compute next attempt time after a failed run (§6.2 step 5).
///
/// - Auth errors (401/403, missing credentials): do not retry until the next scheduled slot.
/// - Rate-limited with `Retry-After`: wait at least `retry_after_s`, capped at the next slot.
/// - Transient network/upstream/parse failures: retry after backoff (5 min + jitter),
///   never later than the next scheduled slot.
pub fn compute_failure_next_attempt(
    source: SourceId,
    err: &FetchError,
    now_utc: OffsetDateTime,
    max_jitter_s: u64,
) -> OffsetDateTime {
    let next_slot = compute_next_slot(source, now_utc, max_jitter_s);
    match err.kind {
        ErrorKind::Auth => next_slot,
        ErrorKind::RateLimited => {
            if let Some(ra) = err.retry_after_s {
                let candidate = now_utc + TimeDuration::seconds(ra as i64);
                candidate.min(next_slot)
            } else {
                let jitter = if max_jitter_s == 0 {
                    0
                } else {
                    rand::rng().random_range(0..=max_jitter_s) as i64
                };
                (now_utc + TimeDuration::minutes(5) + TimeDuration::seconds(jitter)).min(next_slot)
            }
        }
        ErrorKind::Network | ErrorKind::Upstream | ErrorKind::Parse => {
            let jitter = if max_jitter_s == 0 {
                0
            } else {
                rand::rng().random_range(0..=max_jitter_s) as i64
            };
            (now_utc + TimeDuration::minutes(5) + TimeDuration::seconds(jitter)).min(next_slot)
        }
    }
}

/// Compute the `[from, to]` fetch window for a live run of `source`.
pub fn live_window(
    source: SourceId,
    now_utc: OffsetDateTime,
    local_offset_minutes: i32,
) -> FetchWindow {
    let today = match source.day_basis() {
        DayBasis::Utc => now_utc.date(),
        DayBasis::Local => local_date(now_utc, local_offset_minutes),
    };
    let span = (source.refetch_days() - 1).max(0);
    let from = sub_days(today, span);
    FetchWindow {
        from,
        to: today,
        now_utc,
        local_offset_minutes,
        is_backfill: false,
    }
}

/// Run a single live collection pass for `source`.
///
/// Never makes any outbound request if `activity.source.configured` is false.
pub async fn run_once(
    store: &mut CollectorStore,
    http: &Client,
    config: &InsightsConfig,
    endpoints: &ProviderEndpoints,
    clock: &dyn Clock,
    opts: RunnerOptions,
    source: SourceId,
) -> Result<RunOutcome, StoreError> {
    let row = store.load_source(source).await?;
    if !row.configured {
        info!(
            source = source.as_str(),
            "source is not configured; skipping"
        );
        return Ok(RunOutcome::SkippedUnconfigured);
    }

    let now_utc = clock.now_utc();
    let local_offset = store.load_local_utc_offset_minutes().await?;
    let next_slot = compute_next_slot(source, now_utc, opts.max_jitter_s);

    // Fixed bills use their own serialized posting transaction (§3.3).
    if source == SourceId::Fixed {
        let posted = store.post_fixed_bills(now_utc, next_slot, None).await?;
        info!(source = "fixed", posted, "fixed bill posting complete");
        return Ok(RunOutcome::Succeeded);
    }

    let adapter = adapter_for(source)
        .ok_or_else(|| StoreError::Config(format!("no adapter registered for {source}")))?;

    let market_holdings = match source {
        SourceId::Yahoo => store.load_market_holdings("yahoo").await?,
        SourceId::CoinGecko => store.load_market_holdings("coingecko").await?,
        _ => Vec::new(),
    };
    let (open_github_prs, stale_github_days) = if source == SourceId::Github {
        (
            store.load_open_github_prs().await?,
            store.stale_github_days_for_new_repos().await?,
        )
    } else {
        (Vec::new(), Vec::new())
    };

    let ctx = AdapterContext {
        http,
        config,
        endpoints,
        retry: opts.retry,
        market_holdings,
        open_github_prs,
        stale_github_days,
    };

    let window = live_window(source, now_utc, local_offset);
    match adapter.fetch(&ctx, window, row.cursor.as_ref()).await {
        Ok(batch) => {
            let outcome = if batch.incomplete {
                RunOutcome::Incomplete
            } else {
                RunOutcome::Succeeded
            };
            store
                .write_fetched_run(
                    source,
                    &batch,
                    now_utc,
                    local_offset,
                    next_slot,
                    false,
                    None,
                )
                .await?;
            info!(
                source = source.as_str(),
                days = batch.days.len(),
                incomplete = batch.incomplete,
                "collection run committed"
            );
            Ok(outcome)
        }
        Err(err) => {
            let next_try = compute_failure_next_attempt(source, &err, now_utc, opts.max_jitter_s);
            warn!(
                source = source.as_str(),
                kind = err.kind.as_str(),
                status = ?err.http_status,
                "collection run failed; staged data discarded"
            );
            store
                .record_failure(source, &err, &[], now_utc, next_try)
                .await?;
            Ok(RunOutcome::Failed)
        }
    }
}

/// Run a chunked backfill oldest-window-first for `source` over `[from, to]`.
///
/// Resumes from `backfill_cursor` if present and inside `[from, to]`.
/// Never modifies `last_success_at`, `last_failure_at`, `last_incomplete_at`,
/// `data_as_of`, `cursor`, or `covered_through` (§3.3 #5).
#[allow(clippy::too_many_arguments)]
pub async fn run_backfill(
    store: &mut CollectorStore,
    http: &Client,
    config: &InsightsConfig,
    endpoints: &ProviderEndpoints,
    clock: &dyn Clock,
    opts: RunnerOptions,
    source: SourceId,
    from: Date,
    to: Date,
) -> Result<(), StoreError> {
    let row = store.load_source(source).await?;
    if !row.configured {
        return Err(StoreError::Config(format!(
            "source '{}' is not configured",
            source.as_str()
        )));
    }

    let now_utc = clock.now_utc();
    let local_offset = store.load_local_utc_offset_minutes().await?;
    let today = match source.day_basis() {
        DayBasis::Utc => now_utc.date(),
        DayBasis::Local => local_date(now_utc, local_offset),
    };
    let max_depth = source.max_backfill_days();
    let earliest_allowed = sub_days(today, max_depth);
    let eff_from = from.max(earliest_allowed);
    let eff_to = to.min(today);

    if eff_from > eff_to {
        info!(
            source = source.as_str(),
            from = %format_date(from),
            to = %format_date(to),
            "backfill window is empty after source depth bounds"
        );
        return Ok(());
    }

    if source == SourceId::Fixed {
        let next_slot = compute_next_slot(source, now_utc, opts.max_jitter_s);
        let posted = store
            .post_fixed_bills(now_utc, next_slot, Some((eff_from, eff_to)))
            .await?;
        info!(
            source = "fixed",
            from = %format_date(eff_from),
            to = %format_date(eff_to),
            posted,
            "fixed backfill complete"
        );
        return Ok(());
    }

    let adapter = adapter_for(source)
        .ok_or_else(|| StoreError::Config(format!("no adapter registered for {source}")))?;

    // Resume after backfill_cursor.last_day if it lies inside [eff_from, eff_to].
    let mut cur_start = eff_from;
    if let Some(last_str) = row
        .backfill_cursor
        .as_ref()
        .and_then(|c| c.get("last_day"))
        .and_then(|v| v.as_str())
        && let Ok(last_day) = parse_date(last_str)
        && last_day >= eff_from
        && last_day < eff_to
        && let Some(next_d) = last_day.next_day()
    {
        cur_start = next_d;
    }

    let market_holdings = match source {
        SourceId::Yahoo => store.load_market_holdings("yahoo").await?,
        SourceId::CoinGecko => store.load_market_holdings("coingecko").await?,
        _ => Vec::new(),
    };

    let chunk_days: i64 = match source {
        SourceId::Anthropic => 31,
        SourceId::OpenRouter => 30,
        SourceId::Aws => 90,
        SourceId::OpenAi => 31,
        SourceId::Github => 7,
        SourceId::Fx | SourceId::Yahoo | SourceId::CoinGecko => 31,
        SourceId::Fixed => 400,
    };

    let ctx = AdapterContext {
        http,
        config,
        endpoints,
        retry: opts.retry,
        market_holdings,
        open_github_prs: Vec::new(),
        stale_github_days: Vec::new(),
    };

    let next_slot = compute_next_slot(source, now_utc, opts.max_jitter_s);
    while cur_start <= eff_to {
        let cur_end = (cur_start + TimeDuration::days(chunk_days - 1)).min(eff_to);
        let window = FetchWindow {
            from: cur_start,
            to: cur_end,
            now_utc,
            local_offset_minutes: local_offset,
            is_backfill: true,
        };
        let batch = adapter
            .fetch(&ctx, window, row.backfill_cursor.as_ref())
            .await
            .map_err(|e| {
                error!(
                    source = source.as_str(),
                    kind = e.kind.as_str(),
                    from = %format_date(cur_start),
                    to = %format_date(cur_end),
                    "backfill chunk failed"
                );
                StoreError::Database(format!(
                    "backfill failed ({}): {}",
                    e.kind.as_str(),
                    e.message
                ))
            })?;

        store
            .write_fetched_run(
                source,
                &batch,
                now_utc,
                local_offset,
                next_slot,
                true,
                Some((cur_start, cur_end)),
            )
            .await?;

        info!(
            source = source.as_str(),
            from = %format_date(cur_start),
            to = %format_date(cur_end),
            "backfill chunk committed"
        );

        cur_start = match cur_end.next_day() {
            Some(n) => n,
            None => break,
        };
    }

    Ok(())
}

/// Long-running scheduler loop (§1 A10, §6.2 step 5).
///
/// Wakes every `opts.poll_interval` (60 s by default), executes due configured sources
/// sequentially (one source's failure never stops the others), and exits cleanly on shutdown.
pub async fn run_loop<F>(
    store: &mut CollectorStore,
    http: &Client,
    config: &InsightsConfig,
    endpoints: &ProviderEndpoints,
    clock: &dyn Clock,
    opts: RunnerOptions,
    shutdown: F,
) -> Result<(), StoreError>
where
    F: std::future::Future<Output = ()>,
{
    tokio::pin!(shutdown);
    let mut ticker = tokio::time::interval(opts.poll_interval);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            _ = &mut shutdown => {
                info!("shutdown signal received; stopping collector loop cleanly");
                break;
            }
            _ = ticker.tick() => {
                let now_utc = clock.now_utc();
                let sources = store.load_sources().await?;
                let due = due_sources(&sources, now_utc);
                for source in due {
                    if let Err(err) = run_once(store, http, config, endpoints, clock, opts, source).await {
                        error!(source = source.as_str(), error = %err, "unexpected error while running source; continuing with other sources");
                    }
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::parse_rfc3339;

    fn make_row(id: SourceId, configured: bool, next_attempt_at: Option<&str>) -> SourceRow {
        SourceRow {
            id,
            configured,
            interval_s: id.default_interval_s(),
            lag_s: id.default_lag_s(),
            estimated: id.default_estimated(),
            cursor: None,
            backfill_cursor: None,
            last_attempt_at: None,
            last_success_at: None,
            last_failure_at: None,
            last_incomplete_at: None,
            next_attempt_at: next_attempt_at.map(|s| parse_rfc3339(s).unwrap()),
            data_as_of: None,
            covered_through: None,
        }
    }

    #[test]
    fn scheduler_picks_due_configured_sources_and_survives_restart() {
        let now = parse_rfc3339("2026-12-28T01:05:00Z").unwrap();
        let rows = vec![
            make_row(SourceId::Github, true, Some("2026-12-28T01:05:00Z")), // due now
            make_row(SourceId::Anthropic, true, None),                      // never run -> due
            make_row(SourceId::OpenAi, true, Some("2026-12-28T02:02:00Z")), // future -> not due
            make_row(SourceId::OpenRouter, false, None), // unconfigured -> skipped
            make_row(SourceId::Aws, true, Some("2026-12-28T01:00:00Z")), // overdue after restart -> due
        ];
        let due = due_sources(&rows, now);
        assert_eq!(
            due,
            vec![SourceId::Github, SourceId::Anthropic, SourceId::Aws]
        );
    }

    #[test]
    fn auth_error_waits_for_next_slot_without_retry() {
        let now = parse_rfc3339("2026-12-28T01:02:00Z").unwrap();
        let err = FetchError::auth(Some(401), "unauthorized");
        let next = compute_failure_next_attempt(SourceId::OpenAi, &err, now, 0);
        assert_eq!(next, parse_rfc3339("2026-12-28T02:02:00Z").unwrap());
    }
}
