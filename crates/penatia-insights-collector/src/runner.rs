//! Collection runner: scheduling, due-source selection, live-first collection with
//! bounded historical catch-up, bounded stale-repo re-fetch, scoped backfill checkpointing,
//! non-blocking per-source locking, backoff/jitter, and cancellation-aware shutdown
//! (Contract §1 A10, §3.3, §6.2).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rand::RngExt;
use reqwest::Client;
use serde_json::json;
use time::{Date, Duration as TimeDuration, OffsetDateTime};
use tokio::sync::watch;
use tracing::{error, info, warn};

use crate::adapters::{AdapterContext, CommitStatsCache, ProviderEndpoints, adapter_for};
use crate::clock::{Clock, format_date, local_date, parse_date, sub_days};
use crate::config::InsightsConfig;
use crate::http::RetryPolicy;
use crate::redact::redact_error;
use crate::store::{CollectorStore, ExpectedRepoPlan, SourceRow, StoreError, WriteMode};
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
    SkippedLocked,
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

fn new_commit_stats_cache() -> CommitStatsCache {
    Arc::new(Mutex::new(HashMap::new()))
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

/// Run a single live collection pass for `source` with non-blocking per-source locking.
///
/// - Uses `try_lock_source` so an overlapping manual backfill causes a clean skip rather
///   than a 30-second statement timeout failure (Fable R2-4).
/// - ALWAYS collects and commits the current live re-fetch window ending today FIRST so an
///   old incomplete/failing chunk can never block current data (Fable R2-1).
/// - Performs oldest-first historical catch-up (fresh install or downtime > refetch window)
///   after the live window, throttling stuck old chunks to at most one retry per day and
///   never moving `last_success_at` when the overall run ends incomplete.
/// - Records stale repository plan refusals and DB write failures in `activity.source`.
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
    if !store.try_lock_source(source).await? {
        info!(
            source = source.as_str(),
            "source lock held by another run; skipping cleanly"
        );
        return Ok(RunOutcome::SkippedLocked);
    }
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
    // Record a visible failure in `activity.source` on refusal (Fable R2-4).
    let expected_repo_plan = if source == SourceId::Github {
        let visible = store.load_visible_repos().await?;
        let db_ids: BTreeSet<String> = visible.iter().map(|r| r.id.clone()).collect();
        let cfg_repos = config.resolved_github_repos().map_err(StoreError::Config)?;
        let cfg_ids: BTreeSet<String> = cfg_repos.into_iter().map(|r| r.id).collect();
        if db_ids != cfg_ids {
            let msg = "local insights.toml GitHub repository set differs from synced activity.repo; run sync-config".to_owned();
            let err = FetchError::upstream(None, msg.clone());
            let _ = store
                .record_failure(source, &err, &secret_refs, now_utc, next_slot)
                .await;
            return Err(StoreError::StaleConfig(msg));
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
    let today_str = format_date(today);
    let open_prior_days = if source == SourceId::CoinGecko {
        store
            .load_open_prior_days(SourceId::CoinGecko, today)
            .await?
    } else {
        Vec::new()
    };

    let commit_stats_cache = new_commit_stats_cache();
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
        commit_stats_cache: commit_stats_cache.clone(),
    };

    let is_fresh =
        row.last_success_at.is_none() && row.cursor.is_none() && row.covered_through.is_none();
    let live_win = live_window(source, now_utc, local_offset);
    let live_from = live_win.from;

    // Single-request fresh initial collection for AWS (90 d in 1 billed request, falling back
    // to 7 d live window if paged, R2-1 item 4) and OpenRouter (all 30 d returned in 1 GET).
    if is_fresh && matches!(source, SourceId::Aws | SourceId::OpenRouter) {
        let init_start = source.initial_start_date(today);
        let init_win = FetchWindow {
            from: init_start,
            to: today,
            now_utc,
            local_offset_minutes: local_offset,
            is_backfill: false,
        };
        match adapter.fetch(&ctx, init_win, None).await {
            Ok(batch) if !batch.incomplete => {
                return commit_or_record_write_error(
                    store,
                    source,
                    &batch,
                    now_utc,
                    local_offset,
                    next_slot,
                    WriteMode::LiveFinal,
                    expected_repo_plan.as_ref(),
                    None,
                    &secret_refs,
                    opts.max_jitter_s,
                )
                .await;
            }
            Ok(_paged_batch) if source == SourceId::Aws => {
                // R2-1 item 4: AWS 90-day live answer was paged (`NextPageToken`). Fall back to
                // the 7-day live window so recent days are collected and stored immediately,
                // while keeping `last_success_at` unmoved and recording `last_incomplete_at`.
                warn!(
                    source = "aws",
                    "90-day initial Cost Explorer response was paged; falling back to 7-day live window"
                );
                let throttled_cursor = json!({
                    "last_day": format_date(sub_days(init_start, 1)),
                    "retry_day": today_str,
                });
                match adapter.fetch(&ctx, live_win, None).await {
                    Ok(live_batch) => {
                        let res = commit_or_record_write_error(
                            store,
                            source,
                            &live_batch,
                            now_utc,
                            local_offset,
                            next_slot,
                            WriteMode::LiveDeferred,
                            expected_repo_plan.as_ref(),
                            Some(Some(&throttled_cursor)),
                            &secret_refs,
                            opts.max_jitter_s,
                        )
                        .await?;
                        if res == RunOutcome::Failed {
                            return Ok(RunOutcome::Failed);
                        }
                        store
                            .record_incomplete_status(
                                source,
                                now_utc,
                                next_slot,
                                Some(&throttled_cursor),
                            )
                            .await?;
                        return Ok(RunOutcome::Incomplete);
                    }
                    Err(err) if err.cancelled => return Ok(RunOutcome::Cancelled),
                    Err(err) => {
                        let next_try = compute_failure_next_attempt(
                            source,
                            &err,
                            now_utc,
                            local_offset,
                            opts.max_jitter_s,
                        );
                        store
                            .record_failure(source, &err, &secret_refs, now_utc, next_try)
                            .await?;
                        return Ok(RunOutcome::Failed);
                    }
                }
            }
            Ok(batch) => {
                return commit_or_record_write_error(
                    store,
                    source,
                    &batch,
                    now_utc,
                    local_offset,
                    next_slot,
                    WriteMode::LiveFinal,
                    expected_repo_plan.as_ref(),
                    None,
                    &secret_refs,
                    opts.max_jitter_s,
                )
                .await;
            }
            Err(err) if err.cancelled => return Ok(RunOutcome::Cancelled),
            Err(err) => {
                let next_try = compute_failure_next_attempt(
                    source,
                    &err,
                    now_utc,
                    local_offset,
                    opts.max_jitter_s,
                );
                store
                    .record_failure(source, &err, &secret_refs, now_utc, next_try)
                    .await?;
                return Ok(RunOutcome::Failed);
            }
        }
    }

    // Determine whether older history needs catch-up (fresh install OR cursor behind live_from).
    let catchup_start: Option<Date> = if is_fresh {
        let init_start = source.initial_start_date(today);
        (init_start < live_from).then_some(init_start)
    } else if let Some(last_str) = row
        .cursor
        .as_ref()
        .and_then(|c| c.get("last_day"))
        .and_then(|v| v.as_str())
        && let Ok(cursor_last) = parse_date(last_str)
        && let Some(resume_day) = cursor_last.next_day()
        && resume_day < live_from
    {
        let floored = resume_day.max(source.backfill_floor_date(today));
        (floored < live_from).then_some(floored)
    } else {
        None
    };

    let has_stale_github = if source == SourceId::Github {
        !store.stale_github_days_with_new_repos().await?.is_empty()
    } else {
        false
    };
    let has_catchup = catchup_start.is_some();
    let defer_live_final = has_catchup || has_stale_github;
    let live_mode = if defer_live_final {
        WriteMode::LiveDeferred
    } else {
        WriteMode::LiveFinal
    };
    let live_cursor_override = if defer_live_final {
        Some(row.cursor.as_ref())
    } else {
        None
    };

    // PHASE 1: ALWAYS fetch and commit the current live re-fetch window ending today FIRST (R2-1)!
    let mut cur_cursor = row.cursor.clone();
    match adapter.fetch(&ctx, live_win, row.cursor.as_ref()).await {
        Ok(live_batch) => {
            let outcome = commit_or_record_write_error(
                store,
                source,
                &live_batch,
                now_utc,
                local_offset,
                next_slot,
                live_mode,
                expected_repo_plan.as_ref(),
                live_cursor_override,
                &secret_refs,
                opts.max_jitter_s,
            )
            .await?;
            match outcome {
                RunOutcome::Failed => return Ok(RunOutcome::Failed),
                RunOutcome::Incomplete => return Ok(RunOutcome::Incomplete),
                _ => {
                    if !defer_live_final && live_batch.next_cursor.is_some() {
                        cur_cursor = live_batch.next_cursor;
                    }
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

    // PHASE 2: Bounded historical catch-up oldest-first from `catchup_start` up to `live_from - 1`.
    // Today's data is ALREADY committed; an old incomplete/failing chunk never blocks today
    // and never advances `last_success_at` (Fable R2-1).
    let mut overall_incomplete = false;
    if let Some(catchup_from) = catchup_start {
        let already_retried_today = row
            .cursor
            .as_ref()
            .and_then(|c| c.get("retry_day"))
            .and_then(|v| v.as_str())
            == Some(today_str.as_str());

        if already_retried_today {
            info!(
                source = source.as_str(),
                "skipping already-retried incomplete historical chunk until next day; live window committed"
            );
            store
                .record_incomplete_status(source, now_utc, next_slot, row.cursor.as_ref())
                .await?;
            return Ok(RunOutcome::Incomplete);
        }

        let catchup_end = sub_days(live_from, 1);
        let chunk_days = live_chunk_days(source);
        let mut cur_start = catchup_from;

        while cur_start <= catchup_end {
            if *cancel.borrow() {
                return Ok(RunOutcome::Cancelled);
            }
            let cur_end = (cur_start + TimeDuration::days(chunk_days - 1)).min(catchup_end);
            let is_last_chunk = cur_end >= catchup_end;
            let chunk_win = FetchWindow {
                from: cur_start,
                to: cur_end,
                now_utc,
                local_offset_minutes: local_offset,
                is_backfill: false,
            };

            match adapter.fetch(&ctx, chunk_win, cur_cursor.as_ref()).await {
                Ok(batch) => {
                    if batch.incomplete {
                        let completed_day = batch
                            .first_uncertified_day
                            .map(|d| sub_days(d, 1))
                            .unwrap_or_else(|| sub_days(cur_start, 1));
                        let throttled_cursor = json!({
                            "last_day": format_date(completed_day),
                            "retry_day": today_str,
                        });
                        let res = commit_or_record_write_error(
                            store,
                            source,
                            &batch,
                            now_utc,
                            local_offset,
                            next_slot,
                            WriteMode::LiveDeferred,
                            expected_repo_plan.as_ref(),
                            Some(Some(&throttled_cursor)),
                            &secret_refs,
                            opts.max_jitter_s,
                        )
                        .await?;
                        if res == RunOutcome::Failed {
                            return Ok(RunOutcome::Failed);
                        }
                        overall_incomplete = true;
                        break;
                    }

                    let (mode, next_cur) = if is_last_chunk {
                        (
                            WriteMode::LiveFinal,
                            json!({ "last_day": format_date(today) }),
                        )
                    } else {
                        (
                            WriteMode::LiveDeferred,
                            json!({ "last_day": format_date(cur_end) }),
                        )
                    };
                    let res = commit_or_record_write_error(
                        store,
                        source,
                        &batch,
                        now_utc,
                        local_offset,
                        next_slot,
                        mode,
                        expected_repo_plan.as_ref(),
                        Some(Some(&next_cur)),
                        &secret_refs,
                        opts.max_jitter_s,
                    )
                    .await?;
                    if res == RunOutcome::Failed {
                        return Ok(RunOutcome::Failed);
                    }
                    cur_cursor = Some(next_cur);
                }
                Err(err) if err.cancelled => {
                    return Ok(RunOutcome::Cancelled);
                }
                Err(err) => {
                    // Live window is already committed; record failure and throttle retries of
                    // this stuck old chunk to once per day without moving `last_success_at`.
                    let throttled_cursor = json!({
                        "last_day": format_date(sub_days(cur_start, 1)),
                        "retry_day": today_str,
                    });
                    let _ = store.update_live_cursor(source, &throttled_cursor).await;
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
                        from = %format_date(cur_start),
                        to = %format_date(cur_end),
                        "historical catch-up chunk failed; live window already committed"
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
    }

    // PHASE 3: Bounded stale-repo catch-up for GitHub AFTER live window & catch-up (Fable #11).
    if !overall_incomplete && source == SourceId::Github && !*cancel.borrow() {
        let stale_entries = store.stale_github_days_with_new_repos().await?;
        let bounded: Vec<(Date, Vec<String>)> = stale_entries
            .iter()
            .filter(|(d, _)| *d <= today)
            .take(MAX_STALE_GITHUB_DAYS_PER_RUN)
            .cloned()
            .collect();

        if !bounded.is_empty() {
            let stale_throttled_today = cur_cursor
                .as_ref()
                .and_then(|c| c.get("stale_retry_day"))
                .and_then(|v| v.as_str())
                == Some(today_str.as_str());

            if stale_throttled_today {
                info!(
                    source = "github",
                    "skipping already-retried incomplete stale-repo chunk until next day; live window committed"
                );
                store
                    .record_incomplete_status(
                        SourceId::Github,
                        now_utc,
                        next_slot,
                        cur_cursor.as_ref(),
                    )
                    .await?;
                overall_incomplete = true;
            } else {
                let stale_day_set: BTreeSet<Date> = bounded.iter().map(|(d, _)| *d).collect();
                let new_repo_ids: BTreeSet<String> = bounded
                    .iter()
                    .flat_map(|(_, repos)| repos.iter().cloned())
                    .collect();
                let min_stale = *stale_day_set.iter().next().expect("non-empty");
                let max_stale = *stale_day_set.iter().next_back().expect("non-empty");
                let more_stale_remain =
                    stale_entries.iter().filter(|(d, _)| *d <= today).count() > bounded.len();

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
                    commit_stats_cache,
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
                        merge_batch.days.retain(|(d, _)| stale_day_set.contains(d));
                        let mut next_cur = cur_cursor
                            .clone()
                            .unwrap_or_else(|| json!({ "last_day": format_date(today) }));
                        if merge_batch.incomplete {
                            if let Some(obj) = next_cur.as_object_mut() {
                                obj.insert("stale_retry_day".to_owned(), json!(today_str));
                            }
                            overall_incomplete = true;
                        } else if let Some(obj) = next_cur.as_object_mut() {
                            obj.remove("stale_retry_day");
                            obj.insert("last_day".to_owned(), json!(format_date(today)));
                        }
                        let mode = if merge_batch.incomplete || more_stale_remain {
                            WriteMode::LiveDeferred
                        } else {
                            WriteMode::LiveFinal
                        };
                        store
                            .write_fetched_run(
                                SourceId::Github,
                                &merge_batch,
                                now_utc,
                                local_offset,
                                next_slot,
                                mode,
                                None,
                                expected_repo_plan.as_ref(),
                                Some(Some(&next_cur)),
                            )
                            .await?;
                        info!(
                            source = "github",
                            stale_days = merge_batch.days.len(),
                            incomplete = merge_batch.incomplete,
                            "bounded stale-repo catch-up chunk committed"
                        );
                    }
                    Err(err) if err.cancelled => {
                        return Ok(RunOutcome::Cancelled);
                    }
                    Err(err) => {
                        let mut throttled = cur_cursor
                            .clone()
                            .unwrap_or_else(|| json!({ "last_day": format_date(today) }));
                        if let Some(obj) = throttled.as_object_mut() {
                            obj.insert("stale_retry_day".to_owned(), json!(today_str));
                        }
                        let _ = store.update_live_cursor(SourceId::Github, &throttled).await;
                        let next_try = compute_failure_next_attempt(
                            SourceId::Github,
                            &err,
                            now_utc,
                            local_offset,
                            opts.max_jitter_s,
                        );
                        warn!(
                            source = "github",
                            kind = err.kind.as_str(),
                            "bounded stale-repo catch-up failed; live data already committed"
                        );
                        store
                            .record_failure(SourceId::Github, &err, &secret_refs, now_utc, next_try)
                            .await?;
                        return Ok(RunOutcome::Failed);
                    }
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

#[allow(clippy::too_many_arguments)]
async fn commit_or_record_write_error(
    store: &mut CollectorStore,
    source: SourceId,
    batch: &crate::types::FetchedBatch,
    now_utc: OffsetDateTime,
    local_offset: i32,
    next_slot: OffsetDateTime,
    mode: WriteMode,
    expected_repo_plan: Option<&ExpectedRepoPlan>,
    override_cursor: Option<Option<&serde_json::Value>>,
    secret_refs: &[&str],
    max_jitter_s: u64,
) -> Result<RunOutcome, StoreError> {
    match store
        .write_fetched_run(
            source,
            batch,
            now_utc,
            local_offset,
            next_slot,
            mode,
            None,
            expected_repo_plan,
            override_cursor,
        )
        .await
    {
        Ok(()) => {
            info!(
                source = source.as_str(),
                days = batch.days.len(),
                incomplete = batch.incomplete,
                "collection chunk committed"
            );
            Ok(if batch.incomplete {
                RunOutcome::Incomplete
            } else {
                RunOutcome::Succeeded
            })
        }
        Err(StoreError::StaleConfig(msg)) => {
            let err = FetchError::upstream(None, msg.clone());
            let _ = store
                .record_failure(source, &err, secret_refs, now_utc, next_slot)
                .await;
            Err(StoreError::StaleConfig(msg))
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
                max_jitter_s,
            );
            warn!(
                source = source.as_str(),
                error = %redact_error(&write_fetch_err.message, secret_refs),
                "collection write failed; recording failure to prevent tight retry loop"
            );
            store
                .record_failure(source, &write_fetch_err, secret_refs, now_utc, next_try)
                .await?;
            Ok(RunOutcome::Failed)
        }
    }
}

/// Run a chunked backfill oldest-window-first for `source` over `[from, to]`.
///
/// - Uses non-blocking `try_lock_source` per source (Fable R2-4).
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
    if !store.try_lock_source(source).await? {
        return Err(StoreError::Config(format!(
            "source '{}' is currently locked by another run",
            source.as_str()
        )));
    }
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
        commit_stats_cache: new_commit_stats_cache(),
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
                    WriteMode::Backfill,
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
                WriteMode::Backfill,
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
/// - Propagates/logs DB offset read errors rather than silently substituting +08:00 (Fable R2-4).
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
                let local_offset = match store.load_local_utc_offset_minutes().await {
                    Ok(v) => v,
                    Err(err) => {
                        error!(error = %err, "failed to load local_utc_offset_minutes; skipping scheduler tick");
                        continue;
                    }
                };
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
