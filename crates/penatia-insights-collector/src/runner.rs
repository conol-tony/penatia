//! Collection runner: scheduling, due-source selection, automatic initial collection,
//! live cursor catch-up, bounded stale-repo re-fetch, scoped backfill checkpointing,
//! backoff/jitter, per-source locking, and cancellation-aware shutdown
//! (Contract §1 A10, §3.3, §6.2).

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::time::Duration;

use rand::RngExt;
use reqwest::Client;
use serde_json::json;
use time::{Date, Duration as TimeDuration, OffsetDateTime};
use tokio::sync::watch;
use tracing::{error, info, warn};

use crate::adapters::{AdapterContext, ProviderEndpoints, adapter_for};
use crate::clock::{Clock, format_date, local_date, parse_date, sub_days};
use crate::config::InsightsConfig;
use crate::http::RetryPolicy;
use crate::redact::redact_error;
use crate::store::{CollectorStore, ExpectedRepoPlan, SourceRow, StoreError};
use crate::types::{DayBasis, ErrorKind, FetchError, FetchWindow, SourceId};

/// Maximum number of historical stale GitHub days caught up per hourly live run (Fable #11).
pub const MAX_STALE_GITHUB_DAYS_PER_RUN: usize = 7;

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
    Cancelled,
}

fn random_jitter(max_jitter_s: u64) -> TimeDuration {
    if max_jitter_s == 0 {
        TimeDuration::ZERO
    } else {
        TimeDuration::seconds(rand::rng().random_range(0..=max_jitter_s) as i64)
    }
}

/// Decide which configured sources are due at `now_utc`.
pub fn due_sources(sources: &[SourceRow], now_utc: OffsetDateTime) -> Vec<SourceId> {
    sources
        .iter()
        .filter(|s| s.configured && s.next_attempt_at.is_none_or(|t| t <= now_utc))
        .map(|s| s.id)
        .collect()
}

/// Compute next scheduled attempt time for a source anchored to `local_offset_minutes`.
pub fn compute_next_slot(
    source: SourceId,
    now_utc: OffsetDateTime,
    local_offset_minutes: i32,
    max_jitter_s: u64,
) -> OffsetDateTime {
    source.next_slot_after_with_offset(now_utc, local_offset_minutes) + random_jitter(max_jitter_s)
}

/// Compute next attempt time after a failed run (§6.2 step 5, Astra #12, Fable #6).
///
/// - Auth errors (401/non-rate-limited 403, missing credentials): wait until next scheduled slot.
/// - Rate-limited or 5xx with `Retry-After`: NEVER schedule earlier than `now + retry_after_s`;
///   pick the first scheduled slot at or after `now + retry_after_s` (plus jitter).
/// - Transient network/upstream/parse failures without `Retry-After`: retry after 5 min + jitter,
///   never later than the next scheduled slot.
pub fn compute_failure_next_attempt(
    source: SourceId,
    err: &FetchError,
    now_utc: OffsetDateTime,
    local_offset_minutes: i32,
    max_jitter_s: u64,
) -> OffsetDateTime {
    let next_slot = compute_next_slot(source, now_utc, local_offset_minutes, max_jitter_s);
    match err.kind {
        ErrorKind::Auth => next_slot,
        ErrorKind::RateLimited | ErrorKind::Upstream if err.retry_after_s.is_some() => {
            let ra = err.retry_after_s.unwrap_or(0) as i64;
            let deadline = now_utc + TimeDuration::seconds(ra);
            let slot_at_or_after = source.next_slot_after_with_offset(
                deadline - TimeDuration::seconds(1),
                local_offset_minutes,
            );
            slot_at_or_after + random_jitter(max_jitter_s)
        }
        ErrorKind::RateLimited | ErrorKind::Network | ErrorKind::Upstream | ErrorKind::Parse => {
            (now_utc + TimeDuration::minutes(5) + random_jitter(max_jitter_s)).min(next_slot)
        }
    }
}

/// Compute the default re-fetch window for a live run of `source`.
pub fn live_window(
    source: SourceId,
    now_utc: OffsetDateTime,
    local_offset_minutes: i32,
) -> FetchWindow {
    let today = source_today(source, now_utc, local_offset_minutes);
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

pub fn source_today(source: SourceId, now_utc: OffsetDateTime, local_offset_minutes: i32) -> Date {
    match source.day_basis() {
        DayBasis::Utc => now_utc.date(),
        DayBasis::Local => local_date(now_utc, local_offset_minutes),
    }
}

fn live_chunk_days(source: SourceId) -> i64 {
    match source {
        SourceId::Anthropic | SourceId::OpenAi | SourceId::Github => 31,
        SourceId::OpenRouter => 31,
        SourceId::Aws => 90,
        SourceId::Fx | SourceId::Yahoo | SourceId::CoinGecko => 31,
        SourceId::Fixed => 400,
    }
}

fn backfill_chunk_days(source: SourceId) -> i64 {
    match source {
        SourceId::Github => 7,
        SourceId::Anthropic | SourceId::OpenAi => 31,
        SourceId::OpenRouter => 31,
        SourceId::Aws => 90,
        SourceId::Fx | SourceId::Yahoo | SourceId::CoinGecko => 31,
        SourceId::Fixed => 400,
    }
}

/// Reload and validate `insights.toml` from `config_path`, then execute one live run.
#[allow(clippy::too_many_arguments)]
pub async fn run_once_from_path(
    store: &mut CollectorStore,
    http: &Client,
    config_path: &Path,
    endpoints: &ProviderEndpoints,
    clock: &dyn Clock,
    opts: RunnerOptions,
    source: SourceId,
    cancel: &watch::Receiver<bool>,
) -> Result<RunOutcome, StoreError> {
    let (cfg, _warnings) = InsightsConfig::load_file(config_path).map_err(StoreError::Config)?;
    run_once(store, http, &cfg, endpoints, clock, opts, source, cancel).await
}

/// Run a single live collection pass for `source` with per-source advisory locking.
///
/// - Requires BOTH `activity.source.configured == true` AND `config.is_source_enabled(source)`.
/// - On a fresh source (no prior success, cursor, or coverage), performs automatic initial
///   collection from `source.initial_start_date(today)` through `today` oldest-first in chunks.
/// - On subsequent runs, consumes `cursor.last_day` to catch up downtime longer than the
///   re-fetch window, stopping at the first incomplete chunk.
/// - Validates GitHub's visible repository plan before fetching and revalidates at commit.
/// - Records DB write failures into `activity.source` so a broken write cannot cause a 60 s loop.
#[allow(clippy::too_many_arguments)]
pub async fn run_once(
    store: &mut CollectorStore,
    http: &Client,
    config: &InsightsConfig,
    endpoints: &ProviderEndpoints,
    clock: &dyn Clock,
    opts: RunnerOptions,
    source: SourceId,
    cancel: &watch::Receiver<bool>,
) -> Result<RunOutcome, StoreError> {
    store.lock_source(source).await?;
    let res = run_once_locked(store, http, config, endpoints, clock, opts, source, cancel).await;
    let _ = store.unlock_source(source).await;
    res
}

#[allow(clippy::too_many_arguments)]
async fn run_once_locked(
    store: &mut CollectorStore,
    http: &Client,
    config: &InsightsConfig,
    endpoints: &ProviderEndpoints,
    clock: &dyn Clock,
    opts: RunnerOptions,
    source: SourceId,
    cancel: &watch::Receiver<bool>,
) -> Result<RunOutcome, StoreError> {
    if *cancel.borrow() {
        return Ok(RunOutcome::Cancelled);
    }

    let row = store.load_source(source).await?;
    if !row.configured || !config.is_source_enabled(source) {
        info!(
            source = source.as_str(),
            db_configured = row.configured,
            local_enabled = config.is_source_enabled(source),
            "source is not active; skipping with zero outbound requests"
        );
        return Ok(RunOutcome::SkippedUnconfigured);
    }

    let now_utc = clock.now_utc();
    let local_offset = store.load_local_utc_offset_minutes().await?;
    let next_slot = compute_next_slot(source, now_utc, local_offset, opts.max_jitter_s);

    // Fixed bills use their own serialized posting transaction (§3.3).
    if source == SourceId::Fixed {
        let posted = store.post_fixed_bills(now_utc, next_slot, None).await?;
        info!(source = "fixed", posted, "fixed bill posting complete");
        return Ok(RunOutcome::Succeeded);
    }

    let adapter = adapter_for(source)
        .ok_or_else(|| StoreError::Config(format!("no adapter registered for {source}")))?;

    let mounted_secrets = config.collect_mounted_secrets();
    let secret_refs: Vec<&str> = mounted_secrets.iter().map(String::as_str).collect();

    // For GitHub, capture and verify the visible repository plan BEFORE fetching (Astra #4).
    let expected_repo_plan = if source == SourceId::Github {
        let visible = store.load_visible_repos().await?;
        let db_ids: BTreeSet<String> = visible.iter().map(|r| r.id.clone()).collect();
        let cfg_repos = config.resolved_github_repos().map_err(StoreError::Config)?;
        let cfg_ids: BTreeSet<String> = cfg_repos.into_iter().map(|r| r.id).collect();
        if db_ids != cfg_ids {
            return Err(StoreError::StaleConfig(
                "local insights.toml GitHub repository set differs from synced activity.repo; run sync-config"
                    .to_owned(),
            ));
        }
        let repos_map: BTreeMap<String, OffsetDateTime> =
            visible.into_iter().map(|r| (r.id, r.added_at)).collect();
        Some(ExpectedRepoPlan { repos: repos_map })
    } else {
        None
    };

    let market_holdings = match source {
        SourceId::Yahoo => store.load_market_holdings("yahoo").await?,
        SourceId::CoinGecko => store.load_market_holdings("coingecko").await?,
        _ => Vec::new(),
    };
    let open_github_prs = if source == SourceId::Github {
        store.load_open_github_prs().await?
    } else {
        Vec::new()
    };

    let today = source_today(source, now_utc, local_offset);
    let open_prior_days = if source == SourceId::CoinGecko {
        store
            .load_open_prior_days(SourceId::CoinGecko, today)
            .await?
    } else {
        Vec::new()
    };

    // Determine effective [start_day, today] range:
    // 1. Fresh source -> automatic initial collection from `initial_start_date(today)` (Astra #7, Fable #9).
    // 2. Existing source -> consume live cursor `last_day` if downtime exceeded refetch window (Astra #6).
    let is_fresh =
        row.last_success_at.is_none() && row.cursor.is_none() && row.covered_through.is_none();
    let default_start = sub_days(today, (source.refetch_days() - 1).max(0));
    let start_day = if is_fresh {
        source.initial_start_date(today)
    } else if let Some(last_str) = row
        .cursor
        .as_ref()
        .and_then(|c| c.get("last_day"))
        .and_then(|v| v.as_str())
        && let Ok(cursor_last) = parse_date(last_str)
        && let Some(resume_day) = cursor_last.next_day()
        && resume_day < default_start
    {
        resume_day.max(source.backfill_floor_date(today))
    } else {
        default_start
    };

    let ctx = AdapterContext {
        http,
        config,
        endpoints,
        retry: opts.retry,
        secrets: mounted_secrets.clone(),
        cancel: cancel.clone(),
        market_holdings,
        open_github_prs,
        open_prior_days,
        github_repo_filter: None,
    };

    let chunk_days = live_chunk_days(source);
    let mut cur_start = start_day;
    let mut cur_cursor = row.cursor.clone();
    let mut overall_incomplete = false;

    while cur_start <= today {
        if *cancel.borrow() {
            return Ok(RunOutcome::Cancelled);
        }
        let cur_end = (cur_start + TimeDuration::days(chunk_days - 1)).min(today);
        let window = FetchWindow {
            from: cur_start,
            to: cur_end,
            now_utc,
            local_offset_minutes: local_offset,
            is_backfill: false,
        };

        match adapter.fetch(&ctx, window, cur_cursor.as_ref()).await {
            Ok(batch) => {
                let write_res = store
                    .write_fetched_run(
                        source,
                        &batch,
                        now_utc,
                        local_offset,
                        next_slot,
                        false,
                        None,
                        expected_repo_plan.as_ref(),
                        None,
                    )
                    .await;

                match write_res {
                    Ok(()) => {
                        info!(
                            source = source.as_str(),
                            from = %format_date(cur_start),
                            to = %format_date(cur_end),
                            days = batch.days.len(),
                            incomplete = batch.incomplete,
                            "collection chunk committed"
                        );
                        if batch.incomplete {
                            // Stop at the first incomplete chunk so progress never skips unverified history.
                            overall_incomplete = true;
                            break;
                        }
                        if batch.next_cursor.is_some() {
                            cur_cursor = batch.next_cursor;
                        }
                    }
                    Err(StoreError::StaleConfig(msg)) => {
                        return Err(StoreError::StaleConfig(msg));
                    }
                    Err(err) => {
                        // Fable #3: record DB write failure so the source is NOT re-fetched every 60 s!
                        let write_fetch_err =
                            FetchError::upstream(None, format!("database commit failed: {err}"));
                        let next_try = compute_failure_next_attempt(
                            source,
                            &write_fetch_err,
                            now_utc,
                            local_offset,
                            opts.max_jitter_s,
                        );
                        warn!(
                            source = source.as_str(),
                            error = %redact_error(&write_fetch_err.message, &secret_refs),
                            "collection write failed; recording failure to prevent tight retry loop"
                        );
                        store
                            .record_failure(
                                source,
                                &write_fetch_err,
                                &secret_refs,
                                now_utc,
                                next_try,
                            )
                            .await?;
                        return Ok(RunOutcome::Failed);
                    }
                }
            }
            Err(err) if err.cancelled => {
                info!(
                    source = source.as_str(),
                    "collection interrupted cleanly by shutdown signal"
                );
                return Ok(RunOutcome::Cancelled);
            }
            Err(err) => {
                let next_try = compute_failure_next_attempt(
                    source,
                    &err,
                    now_utc,
                    local_offset,
                    opts.max_jitter_s,
                );
                warn!(
                    source = source.as_str(),
                    kind = err.kind.as_str(),
                    status = ?err.http_status,
                    "collection run failed; staged data discarded"
                );
                store
                    .record_failure(source, &err, &secret_refs, now_utc, next_try)
                    .await?;
                return Ok(RunOutcome::Failed);
            }
        }

        cur_start = match cur_end.next_day() {
            Some(n) => n,
            None => break,
        };
    }

    // Bounded stale-repo catch-up for GitHub AFTER the live window has been committed (Fable #11).
    if !overall_incomplete && source == SourceId::Github && !*cancel.borrow() {
        let stale_entries = store.stale_github_days_with_new_repos().await?;
        let bounded: Vec<(Date, Vec<String>)> = stale_entries
            .into_iter()
            .filter(|(d, _)| *d <= today)
            .take(MAX_STALE_GITHUB_DAYS_PER_RUN)
            .collect();

        if !bounded.is_empty() {
            let stale_day_set: BTreeSet<Date> = bounded.iter().map(|(d, _)| *d).collect();
            let new_repo_ids: BTreeSet<String> = bounded
                .iter()
                .flat_map(|(_, repos)| repos.iter().cloned())
                .collect();
            let min_stale = *stale_day_set.iter().next().expect("non-empty");
            let max_stale = *stale_day_set.iter().next_back().expect("non-empty");

            let merge_ctx = AdapterContext {
                http,
                config,
                endpoints,
                retry: opts.retry,
                secrets: mounted_secrets.clone(),
                cancel: cancel.clone(),
                market_holdings: Vec::new(),
                open_github_prs: Vec::new(),
                open_prior_days: Vec::new(),
                github_repo_filter: Some(new_repo_ids),
            };
            let stale_window = FetchWindow {
                from: min_stale,
                to: max_stale,
                now_utc,
                local_offset_minutes: local_offset,
                is_backfill: false,
            };

            match adapter.fetch(&merge_ctx, stale_window, None).await {
                Ok(mut merge_batch) => {
                    // Only touch days that actually had stale coverage rows (never create coverage on gap days).
                    merge_batch.days.retain(|(d, _)| stale_day_set.contains(d));
                    // Preserve live cursor (do not regress cursor to historical stale day).
                    let preserve_cursor = cur_cursor.as_ref();
                    store
                        .write_fetched_run(
                            SourceId::Github,
                            &merge_batch,
                            now_utc,
                            local_offset,
                            next_slot,
                            false,
                            None,
                            expected_repo_plan.as_ref(),
                            Some(preserve_cursor),
                        )
                        .await?;
                    info!(
                        source = "github",
                        stale_days = merge_batch.days.len(),
                        "bounded stale-repo catch-up chunk committed"
                    );
                }
                Err(err) if err.cancelled => {
                    return Ok(RunOutcome::Cancelled);
                }
                Err(err) => {
                    warn!(
                        source = "github",
                        kind = err.kind.as_str(),
                        "bounded stale-repo catch-up failed; live data already committed"
                    );
                }
            }
        }
    }

    Ok(if overall_incomplete {
        RunOutcome::Incomplete
    } else {
        RunOutcome::Succeeded
    })
}

/// Run a chunked backfill oldest-window-first for `source` over `[from, to]`.
///
/// - Serialized per source via advisory lock.
/// - Scopes `backfill_cursor` to `{"from", "to", "last_day"}`: resumes ONLY when the
///   requested effective range equals the stored range; clears `backfill_cursor` to `NULL`
///   when the final chunk completes (Astra #6, Fable #10).
/// - Stops immediately and returns `StoreError::Incomplete` on the first incomplete chunk
///   without advancing past unverified days.
/// - Never modifies `last_success_at`, `last_failure_at`, `last_incomplete_at`,
///   `data_as_of`, `cursor`, or `covered_through` (§3.3 #5).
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
    cancel: &watch::Receiver<bool>,
) -> Result<(), StoreError> {
    store.lock_source(source).await?;
    let res = run_backfill_locked(
        store, http, config, endpoints, clock, opts, source, from, to, cancel,
    )
    .await;
    let _ = store.unlock_source(source).await;
    res
}

#[allow(clippy::too_many_arguments)]
async fn run_backfill_locked(
    store: &mut CollectorStore,
    http: &Client,
    config: &InsightsConfig,
    endpoints: &ProviderEndpoints,
    clock: &dyn Clock,
    opts: RunnerOptions,
    source: SourceId,
    from: Date,
    to: Date,
    cancel: &watch::Receiver<bool>,
) -> Result<(), StoreError> {
    let row = store.load_source(source).await?;
    if !row.configured || !config.is_source_enabled(source) {
        return Err(StoreError::Config(format!(
            "source '{}' is not configured and enabled",
            source.as_str()
        )));
    }

    let now_utc = clock.now_utc();
    let local_offset = store.load_local_utc_offset_minutes().await?;
    let today = source_today(source, now_utc, local_offset);
    let earliest_allowed = source.backfill_floor_date(today);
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
        let next_slot = compute_next_slot(source, now_utc, local_offset, opts.max_jitter_s);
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

    let mounted_secrets = config.collect_mounted_secrets();
    let secret_refs: Vec<&str> = mounted_secrets.iter().map(String::as_str).collect();

    let expected_repo_plan = if source == SourceId::Github {
        let visible = store.load_visible_repos().await?;
        let db_ids: BTreeSet<String> = visible.iter().map(|r| r.id.clone()).collect();
        let cfg_repos = config.resolved_github_repos().map_err(StoreError::Config)?;
        let cfg_ids: BTreeSet<String> = cfg_repos.into_iter().map(|r| r.id).collect();
        if db_ids != cfg_ids {
            return Err(StoreError::StaleConfig(
                "local insights.toml GitHub repository set differs from synced activity.repo; run sync-config"
                    .to_owned(),
            ));
        }
        Some(ExpectedRepoPlan {
            repos: visible.into_iter().map(|r| (r.id, r.added_at)).collect(),
        })
    } else {
        None
    };

    let eff_from_s = format_date(eff_from);
    let eff_to_s = format_date(eff_to);

    // Resume ONLY if backfill_cursor is scoped to the exact same [eff_from, eff_to] range
    // and its contiguous `last_day` lies in [eff_from, eff_to) (Astra #6, Fable #10).
    let mut cur_start = eff_from;
    let mut cur_bf_cursor: Option<serde_json::Value> = None;
    if let Some(ref c) = row.backfill_cursor {
        let stored_from = c.get("from").and_then(|v| v.as_str());
        let stored_to = c.get("to").and_then(|v| v.as_str());
        let stored_last = c
            .get("last_day")
            .and_then(|v| v.as_str())
            .and_then(|s| parse_date(s).ok());
        if stored_from == Some(eff_from_s.as_str())
            && stored_to == Some(eff_to_s.as_str())
            && let Some(last_day) = stored_last
            && last_day >= eff_from
            && last_day < eff_to
            && let Some(next_d) = last_day.next_day()
        {
            cur_start = next_d;
            cur_bf_cursor = Some(c.clone());
        }
    }

    let market_holdings = match source {
        SourceId::Yahoo => store.load_market_holdings("yahoo").await?,
        SourceId::CoinGecko => store.load_market_holdings("coingecko").await?,
        _ => Vec::new(),
    };

    let chunk_days = backfill_chunk_days(source);
    let ctx = AdapterContext {
        http,
        config,
        endpoints,
        retry: opts.retry,
        secrets: mounted_secrets.clone(),
        cancel: cancel.clone(),
        market_holdings,
        open_github_prs: Vec::new(),
        open_prior_days: Vec::new(),
        github_repo_filter: None,
    };

    let next_slot = compute_next_slot(source, now_utc, local_offset, opts.max_jitter_s);
    while cur_start <= eff_to {
        if *cancel.borrow() {
            return Err(StoreError::Incomplete(
                "backfill interrupted by shutdown signal".to_owned(),
            ));
        }

        let cur_end = (cur_start + TimeDuration::days(chunk_days - 1)).min(eff_to);
        let window = FetchWindow {
            from: cur_start,
            to: cur_end,
            now_utc,
            local_offset_minutes: local_offset,
            is_backfill: true,
        };
        let batch = adapter
            .fetch(&ctx, window, cur_bf_cursor.as_ref())
            .await
            .map_err(|e| {
                let safe = redact_error(&e.message, &secret_refs);
                error!(
                    source = source.as_str(),
                    kind = e.kind.as_str(),
                    from = %format_date(cur_start),
                    to = %format_date(cur_end),
                    "backfill chunk failed"
                );
                StoreError::Database(format!("backfill failed ({}): {safe}", e.kind.as_str()))
            })?;

        if batch.incomplete {
            // Compute contiguous completed day strictly before the first uncertified day.
            let new_checkpoint = batch
                .first_uncertified_day
                .map(|d| sub_days(d, 1))
                .filter(|&d| d >= eff_from)
                .map(|d| {
                    json!({
                        "from": eff_from_s,
                        "to": eff_to_s,
                        "last_day": format_date(d),
                    })
                });
            let cursor_to_write = new_checkpoint.as_ref().or(cur_bf_cursor.as_ref());
            store
                .write_fetched_run(
                    source,
                    &batch,
                    now_utc,
                    local_offset,
                    next_slot,
                    true,
                    Some((cur_start, cur_end)),
                    expected_repo_plan.as_ref(),
                    Some(cursor_to_write),
                )
                .await?;
            return Err(StoreError::Incomplete(format!(
                "backfill for '{}' stopped at incomplete chunk {}..={}",
                source.as_str(),
                format_date(cur_start),
                format_date(cur_end)
            )));
        }

        // Complete chunk: if this was the final chunk, clear `backfill_cursor` to NULL;
        // otherwise advance the range-scoped checkpoint to `cur_end`.
        let next_checkpoint = if cur_end >= eff_to {
            None
        } else {
            Some(json!({
                "from": eff_from_s,
                "to": eff_to_s,
                "last_day": format_date(cur_end),
            }))
        };

        store
            .write_fetched_run(
                source,
                &batch,
                now_utc,
                local_offset,
                next_slot,
                true,
                Some((cur_start, cur_end)),
                expected_repo_plan.as_ref(),
                Some(next_checkpoint.as_ref()),
            )
            .await?;

        info!(
            source = source.as_str(),
            from = %format_date(cur_start),
            to = %format_date(cur_end),
            "backfill chunk committed"
        );

        cur_bf_cursor = next_checkpoint;
        cur_start = match cur_end.next_day() {
            Some(n) => n,
            None => break,
        };
    }

    Ok(())
}

/// Long-running scheduler loop (§1 A10, §6.2 step 5).
///
/// - Reloads and validates `config_path` before every source run (Astra #4).
/// - Maintains an in-memory per-source backoff fallback so a DB write/recording failure
///   never turns into a 60 s provider request loop (Fable #3).
/// - Respects cancellation immediately both between ticks and during in-flight HTTP calls
///   (Astra #12, Fable #14).
#[allow(clippy::too_many_arguments)]
pub async fn run_loop(
    store: &mut CollectorStore,
    http: &Client,
    config_path: &Path,
    endpoints: &ProviderEndpoints,
    clock: &dyn Clock,
    opts: RunnerOptions,
    mut cancel: watch::Receiver<bool>,
) -> Result<(), StoreError> {
    let mut ticker = tokio::time::interval(opts.poll_interval);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut in_memory_backoff: BTreeMap<SourceId, OffsetDateTime> = BTreeMap::new();

    loop {
        if *cancel.borrow() {
            info!("shutdown signal received; stopping collector loop cleanly");
            break;
        }
        tokio::select! {
            _ = cancel.changed() => {
                if *cancel.borrow() {
                    info!("shutdown signal received; stopping collector loop cleanly");
                    break;
                }
            }
            _ = ticker.tick() => {
                let now_utc = clock.now_utc();
                let local_offset = store.load_local_utc_offset_minutes().await.unwrap_or(480);
                let sources = store.load_sources().await?;
                let due = due_sources(&sources, now_utc);
                for source in due {
                    if *cancel.borrow() {
                        info!("shutdown signal received between due sources; stopping cleanly");
                        return Ok(());
                    }
                    if in_memory_backoff.get(&source).is_some_and(|&until| until > now_utc) {
                        continue;
                    }
                    match run_once_from_path(
                        store,
                        http,
                        config_path,
                        endpoints,
                        clock,
                        opts,
                        source,
                        &cancel,
                    )
                    .await
                    {
                        Ok(RunOutcome::Cancelled) => {
                            info!("collector run cancelled cleanly by shutdown signal");
                            return Ok(());
                        }
                        Ok(_) => {
                            in_memory_backoff.remove(&source);
                        }
                        Err(err) => {
                            let backoff_until = compute_next_slot(source, now_utc, local_offset, opts.max_jitter_s);
                            in_memory_backoff.insert(source, backoff_until);
                            error!(
                                source = source.as_str(),
                                error = %err,
                                "error while running source; deferred in memory until next slot"
                            );
                        }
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
            make_row(SourceId::Github, true, Some("2026-12-28T01:05:00Z")),
            make_row(SourceId::Anthropic, true, None),
            make_row(SourceId::OpenAi, true, Some("2026-12-28T02:02:00Z")),
            make_row(SourceId::OpenRouter, false, None),
            make_row(SourceId::Aws, true, Some("2026-12-28T01:00:00Z")),
        ];
        let due = due_sources(&rows, now);
        assert_eq!(
            due,
            vec![SourceId::Github, SourceId::Anthropic, SourceId::Aws]
        );
    }

    #[test]
    fn auth_error_waits_for_next_slot_and_retry_after_is_never_shortened() {
        let now = parse_rfc3339("2026-12-28T01:01:00Z").unwrap();
        let auth = FetchError::auth(Some(401), "unauthorized");
        assert_eq!(
            compute_failure_next_attempt(SourceId::OpenAi, &auth, now, 480, 0),
            parse_rfc3339("2026-12-28T01:02:00Z").unwrap()
        );

        // Retry-After = 120 s crosses the 01:02:00Z slot -> must NOT schedule at 01:02:00Z!
        let rl = FetchError::rate_limited(Some(429), Some(120), "rate limited");
        let next = compute_failure_next_attempt(SourceId::OpenAi, &rl, now, 480, 0);
        assert!(next >= now + TimeDuration::seconds(120));
        assert_eq!(next, parse_rfc3339("2026-12-28T02:02:00Z").unwrap());

        // Retry-After = 3700 s crosses two slots -> must schedule at 03:02:00Z!
        let long_rl = FetchError::rate_limited(Some(429), Some(3700), "rate limited");
        let next_long = compute_failure_next_attempt(SourceId::OpenAi, &long_rl, now, 480, 0);
        assert!(next_long >= now + TimeDuration::seconds(3700));
        assert_eq!(next_long, parse_rfc3339("2026-12-28T03:02:00Z").unwrap());
    }
}
