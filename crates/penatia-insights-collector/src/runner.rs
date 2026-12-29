//! Collection runner: scheduling, due-source selection, live-first collection with
//! bounded historical catch-up, bounded stale-repo re-fetch, scoped backfill checkpointing,
//! non-blocking per-source locking, backoff/jitter, and cancellation-aware shutdown
//! (Contract §1 A10, §3.3, §6.2).

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::time::{Duration, Instant};

use rand::RngExt;
use reqwest::Client;
use serde_json::json;
use time::{Date, Duration as TimeDuration, OffsetDateTime};
use tokio::sync::watch;
use tracing::{error, info, warn};

use crate::adapters::{Adapter, AdapterContext, PrReviewsCache, ProviderEndpoints, adapter_for};
use crate::clock::{Clock, format_date, local_date, parse_date, sub_days};
use crate::config::InsightsConfig;
use crate::http::RetryPolicy;
use crate::redact::redact_error;
use crate::store::{CollectorStore, ExpectedPlan, SourceRow, StoreError, WriteMode};
use crate::types::{
    DayBasis, DayOutcome, ErrorKind, FetchError, FetchWindow, FetchedBatch, SourceId,
};

/// Maximum number of historical stale GitHub days caught up per hourly live run (Fable #11).
pub const MAX_STALE_GITHUB_DAYS_PER_RUN: usize = 7;

/// Longest wait taken from a provider header; protects the date arithmetic.
const MAX_RETRY_AFTER_S: u64 = 366 * 86_400;

/// Runner tuning parameters.
#[derive(Debug, Clone, Copy)]
pub struct RunnerOptions {
    /// Maximum jitter added to scheduled next_attempt_at (at most 60 s; 0 in testbed).
    pub max_jitter_s: u64,
    /// Wake-up interval for the scheduler loop (60 s in production).
    pub poll_interval: Duration,
    /// HTTP retry policy for transient failures.
    pub retry: RetryPolicy,
    /// How long a backfill that has given up its lock waits for a due scheduled run to take
    /// over. Longer than `poll_interval`, so that a running collector notices the slot.
    pub backfill_yield: Duration,
}

impl Default for RunnerOptions {
    fn default() -> Self {
        Self {
            max_jitter_s: 60,
            poll_interval: Duration::from_secs(60),
            retry: RetryPolicy::default(),
            backfill_yield: Duration::from_secs(90),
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
        // A new AWS run is a new billed request, so AWS waits for its daily slot.
        _ if source == SourceId::Aws && err.retry_after_s.is_none() => next_slot,
        ErrorKind::Auth => next_slot,
        ErrorKind::RateLimited | ErrorKind::Upstream if err.retry_after_s.is_some() => {
            let ra = err.retry_after_s.unwrap_or(0).min(MAX_RETRY_AFTER_S) as i64;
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
        // Only used after AWS paged the long request; as long as the live window, which fits.
        SourceId::Aws => 7,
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

/// Release the source lock. A statement that was cancelled while it waited in PostgreSQL still
/// occupies the connection, so the wait is bounded; closing the connection frees the lock too.
async fn release_lock(store: &CollectorStore, source: SourceId) {
    let _ = tokio::time::timeout(Duration::from_secs(2), store.unlock_source(source)).await;
}

/// Run a single live collection pass for `source`.
///
/// The per-source lock is not waited for: when a backfill of the same source holds it, the run
/// is skipped instead of failing on the role's statement timeout. See [`run_once_locked`].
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
    release_lock(store, source).await;
    res
}

/// Delay before the second request of an AWS day while older days are still open. Every run
/// sends at most one billed request, so older days are fetched by a follow-up run.
const AWS_FOLLOW_UP_DELAY: TimeDuration = TimeDuration::minutes(5);

/// Values shared by every write of one live run.
struct RunScope<'a> {
    source: SourceId,
    now_utc: OffsetDateTime,
    /// Taken together with `now_utc`; turns a `Retry-After` received later in the run into an
    /// absolute time.
    started: Instant,
    local_offset: i32,
    next_slot: OffsetDateTime,
    plan: &'a ExpectedPlan,
    secrets: &'a [&'a str],
    max_jitter_s: u64,
}

impl RunScope<'_> {
    /// Record a failed run (§3.3 #2) with the retry time that fits the error.
    async fn fail(
        &self,
        store: &mut CollectorStore,
        err: &FetchError,
    ) -> Result<RunOutcome, StoreError> {
        let mut timed = err.clone();
        if let Some(deadline) = err.retry_deadline {
            let from_start = deadline.saturating_duration_since(self.started);
            timed.retry_after_s = Some(from_start.as_millis().div_ceil(1000) as u64);
        }
        let next_try = compute_failure_next_attempt(
            self.source,
            &timed,
            self.now_utc,
            self.local_offset,
            self.max_jitter_s,
        );
        store
            .record_failure(self.source, err, self.secrets, self.now_utc, next_try)
            .await?;
        Ok(RunOutcome::Failed)
    }

    /// Commit one batch. A refused plan or a database write error is recorded in
    /// `activity.source`, so the source is not fetched again every 60 seconds.
    async fn commit(
        &self,
        store: &mut CollectorStore,
        batch: &FetchedBatch,
        mode: WriteMode,
        override_cursor: Option<Option<&serde_json::Value>>,
    ) -> Result<RunOutcome, StoreError> {
        let written = store
            .write_fetched_run(
                self.source,
                batch,
                self.now_utc,
                self.local_offset,
                self.next_slot,
                mode,
                None,
                Some(self.plan),
                override_cursor,
            )
            .await;
        match written {
            Ok(()) => {
                info!(
                    source = self.source.as_str(),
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
                let _ = self
                    .fail(store, &FetchError::upstream(None, msg.clone()))
                    .await;
                Err(StoreError::StaleConfig(msg))
            }
            Err(err) => {
                let err = FetchError::upstream(None, format!("database commit failed: {err}"));
                warn!(
                    source = self.source.as_str(),
                    error = %redact_error(&err.message, self.secrets),
                    "collection write failed; recording failure to prevent tight retry loop"
                );
                self.fail(store, &err).await
            }
        }
    }
}

/// True when the error concerns the requested days (the provider refused or garbled this one
/// answer) and other days may still be fetched. Rate limits, network and credential errors
/// concern the whole provider and end the run.
fn is_window_specific(err: &FetchError) -> bool {
    matches!(err.kind, ErrorKind::Parse | ErrorKind::Upstream) && err.retry_after_s.is_none()
}

fn history_gap_text(first_open: Date) -> String {
    format!(
        "day {} is uncertified; it and other open older days are requested again, newer days are collected",
        format_date(first_open)
    )
}

/// Oldest day this source collects by itself. CoinGecko starts with its first run, so its
/// history begins at the first stored day.
async fn history_floor(
    store: &CollectorStore,
    source: SourceId,
    today: Date,
) -> Result<Date, StoreError> {
    let floor = source.backfill_floor_date(today);
    if source != SourceId::CoinGecko {
        return Ok(floor);
    }
    Ok(store
        .first_covered_day(source)
        .await?
        .map_or(floor, |day| day.min(floor)))
}

/// Read what this run will vouch for: repositories, market holdings and the local day boundary.
/// Every commit compares it again under the config lock.
async fn capture_plan(
    store: &CollectorStore,
    config: &InsightsConfig,
    source: SourceId,
    local_offset: i32,
) -> Result<ExpectedPlan, StoreError> {
    let mut plan = ExpectedPlan::default();
    match source {
        SourceId::Github => {
            let visible = store.load_visible_repos().await?;
            let cfg_ids: BTreeSet<String> = config
                .resolved_github_repos()
                .map_err(StoreError::Config)?
                .into_iter()
                .map(|r| r.id)
                .collect();
            let repos: BTreeMap<String, OffsetDateTime> =
                visible.into_iter().map(|r| (r.id, r.added_at)).collect();
            if !repos.keys().eq(cfg_ids.iter()) {
                return Err(StoreError::StaleConfig(
                    "local insights.toml GitHub repository set differs from synced activity.repo; run sync-config".to_owned(),
                ));
            }
            plan.repos = Some(repos);
        }
        SourceId::Yahoo => plan.holdings = Some(store.load_market_holdings("yahoo").await?),
        SourceId::CoinGecko => {
            plan.holdings = Some(store.load_market_holdings("coingecko").await?);
        }
        _ => {}
    }
    if source.day_basis() == DayBasis::Local {
        plan.local_offset_minutes = Some(local_offset);
    }
    Ok(plan)
}

fn cursor_day(cursor: Option<&serde_json::Value>, key: &str) -> Option<Date> {
    cursor?
        .get(key)?
        .as_str()
        .and_then(|text| parse_date(text).ok())
}

/// Group uncertified days into request windows of at most `chunk_days`, oldest first.
///
/// With `with_neighbours` a gap is widened by one day on each side inside `[from, to]`: an answer
/// that holds the neighbours but not the gap proves that the provider replied and left the day out.
fn history_windows(
    days: &[Date],
    from: Date,
    to: Date,
    chunk_days: i64,
    with_neighbours: bool,
) -> Vec<(Date, Date)> {
    let mut groups: Vec<(Date, Date)> = Vec::new();
    for &day in days {
        match groups.last_mut() {
            Some((_, end)) if end.next_day() == Some(day) => *end = day,
            _ => groups.push((day, day)),
        }
    }
    let mut windows = Vec::new();
    for (start, end) in groups {
        let (mut cur, end) = if with_neighbours {
            (
                sub_days(start, 1).max(from),
                end.next_day().unwrap_or(end).min(to),
            )
        } else {
            (start, end)
        };
        while cur <= end {
            let chunk_end = (cur + TimeDuration::days(chunk_days - 1)).min(end);
            windows.push((cur, chunk_end));
            match chunk_end.next_day() {
                Some(next) => cur = next,
                None => break,
            }
        }
    }
    windows
}

/// Run one live pass while the source lock is held.
///
/// 1. The re-fetch window ending today is fetched and committed first.
/// 2. Older days without complete coverage follow, oldest first. A window that cannot be
///    certified stays an open gap, the pass continues behind it, and the gap is requested
///    again at most once per day.
/// 3. Days fetched before a repository was added are fetched again for that repository.
///
/// Every window is one transaction, so a day is stored only with its own coverage row. The
/// outcome of the run is written last: success needs every requested day and leaves no open
/// day behind, a failure names the days that failed, and both never carry the same instant.
///
/// The cursor keeps `last_day` before the first uncertified day, plus:
/// `retry_day` (day of the last finished pass over older days), `resume_from` (where an
/// unfinished pass continues), `paged` and `live_day` (AWS paged its long answer; day of the
/// last stored live window), and `stale_retry_day` / `stale_after` (the pass of step 3).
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
    let started = Instant::now();
    let local_offset = store.load_local_utc_offset_minutes().await?;
    let next_slot = compute_next_slot(source, now_utc, local_offset, opts.max_jitter_s);

    // Fixed bills use their own serialized posting transaction (§3.3).
    if source == SourceId::Fixed {
        let mut cancel = cancel.clone();
        tokio::select! {
            posted = store.post_fixed_bills(now_utc, next_slot, None) => {
                info!(source = "fixed", posted = posted?, "fixed bill posting complete");
                return Ok(RunOutcome::Succeeded);
            }
            // Dropping the transaction rolls it back.
            _ = cancel.wait_for(|stop| *stop) => return Ok(RunOutcome::Cancelled),
        }
    }

    let adapter = adapter_for(source)
        .ok_or_else(|| StoreError::Config(format!("no adapter registered for {source}")))?;

    let mounted_secrets = config.collect_mounted_secrets();
    let secret_refs: Vec<&str> = mounted_secrets.iter().map(String::as_str).collect();

    let plan = match capture_plan(store, config, source, local_offset).await {
        Ok(plan) => plan,
        Err(StoreError::StaleConfig(msg)) => {
            let err = FetchError::upstream(None, msg.clone());
            let _ = store
                .record_failure(source, &err, &secret_refs, now_utc, next_slot)
                .await;
            return Err(StoreError::StaleConfig(msg));
        }
        Err(err) => return Err(err),
    };
    let scope = RunScope {
        source,
        now_utc,
        started,
        local_offset,
        next_slot,
        plan: &plan,
        secrets: &secret_refs,
        max_jitter_s: opts.max_jitter_s,
    };
    let market_holdings = plan.holdings.clone().unwrap_or_default();

    let today = source_today(source, now_utc, local_offset);
    let live_ctx = AdapterContext {
        http,
        config,
        endpoints,
        retry: opts.retry,
        secrets: mounted_secrets.clone(),
        cancel: cancel.clone(),
        market_holdings: market_holdings.clone(),
        open_github_prs: if source == SourceId::Github {
            store.load_open_github_prs().await?
        } else {
            Vec::new()
        },
        github_repo_filter: None,
        commit_stats_cache: store.commit_stats_cache(),
        pr_reviews_cache: PrReviewsCache::default(),
    };
    // Older windows and re-fetches for new repositories skip the refresh of open pull requests:
    // the live window has just done it.
    let older_ctx = |repo_filter: Option<BTreeSet<String>>| AdapterContext {
        http,
        config,
        endpoints,
        retry: opts.retry,
        secrets: mounted_secrets.clone(),
        cancel: cancel.clone(),
        market_holdings: market_holdings.clone(),
        open_github_prs: Vec::new(),
        github_repo_filter: repo_filter,
        commit_stats_cache: live_ctx.commit_stats_cache.clone(),
        pr_reviews_cache: live_ctx.pr_reviews_cache.clone(),
    };

    let live_win = live_window(source, now_utc, local_offset);
    let window = |from: Date, to: Date| FetchWindow {
        from,
        to,
        ..live_win
    };

    // Older days that still need fetching: everything on a new installation, otherwise the days
    // after the cursor that never became complete.
    let is_fresh =
        row.last_success_at.is_none() && row.cursor.is_none() && row.covered_through.is_none();
    let old_cursor = if is_fresh {
        Some(json!({
            "last_day": format_date(sub_days(source.initial_start_date(today), 1)),
        }))
    } else {
        row.cursor.clone()
    };
    let history_end = sub_days(live_win.from, 1);
    let floor = history_floor(store, source, today).await?;
    let mut open_days: BTreeSet<Date> = store
        .load_open_days(
            source,
            floor,
            cursor_day(old_cursor.as_ref(), "last_day").and_then(Date::next_day),
            history_end,
        )
        .await?
        .into_iter()
        .collect();
    let open_before = open_days.len();
    let retried_today = cursor_day(old_cursor.as_ref(), "retry_day") == Some(today);
    let paged = old_cursor
        .as_ref()
        .and_then(|c| c.get("paged"))
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    // Days of the current pass over older days: nothing left once a pass has finished today.
    let mut resume_from = cursor_day(old_cursor.as_ref(), "resume_from");
    let pass_open = open_before > 0 && (resume_from.is_some() || !retried_today);

    // AWS bills each request and OpenRouter returns its whole history in one answer, so older
    // days and the live window go into a single request.
    if let Some(&from) = open_days.first()
        && matches!(source, SourceId::Aws | SourceId::OpenRouter)
        && !retried_today
        && !paged
    {
        let failed = match adapter.fetch(&live_ctx, window(from, today), None).await {
            Ok(batch) if source != SourceId::Aws || batch.certifies_any_day() => {
                return scope
                    .commit(store, &batch, WriteMode::LiveFinal, None)
                    .await;
            }
            Ok(_) => None,
            Err(err) if err.cancelled => return Ok(RunOutcome::Cancelled),
            Err(err) if source != SourceId::Aws || !is_window_specific(&err) => {
                return scope.fail(store, &err).await;
            }
            Err(err) => Some(err),
        };
        warn!(
            source = "aws",
            "the long Cost Explorer answer was paged or unusable; the live window and the older days follow in separate small runs"
        );
        let cursor = json!({
            "last_day": format_date(sub_days(from, 1)),
            "paged": true,
        });
        if let Some(err) = failed {
            // Tomorrow's run starts with the small live window.
            store.update_live_cursor(source, &cursor).await?;
            return scope.fail(store, &err).await;
        }
        let soon = now_utc + AWS_FOLLOW_UP_DELAY;
        store
            .finish_live_run(
                source,
                now_utc,
                soon,
                &cursor,
                Some(&history_gap_text(from)),
            )
            .await?;
        return Ok(RunOutcome::Incomplete);
    }
    let live_day = cursor_day(old_cursor.as_ref(), "live_day");
    let aws_history_turn = source == SourceId::Aws && paged && pass_open && live_day == Some(today);

    let has_stale_days =
        source == SourceId::Github && !store.stale_github_days_with_new_repos().await?.is_empty();
    let single_batch = open_days.is_empty() && !has_stale_days;

    // Step 1: the live window. Nothing older can prevent it.
    let live_fetch = if aws_history_turn {
        None
    } else {
        Some(
            adapter
                .fetch(&live_ctx, live_win, old_cursor.as_ref())
                .await,
        )
    };
    let live_batch = match live_fetch {
        None => FetchedBatch::new(), // stored by the previous run of today
        Some(Ok(batch)) => batch,
        Some(Err(err)) if err.cancelled => {
            info!(
                source = source.as_str(),
                "collection interrupted cleanly by shutdown signal"
            );
            return Ok(RunOutcome::Cancelled);
        }
        Some(Err(err)) => {
            warn!(
                source = source.as_str(),
                kind = err.kind.as_str(),
                status = ?err.http_status,
                "collection run failed; staged data discarded"
            );
            return scope.fail(store, &err).await;
        }
    };
    if single_batch {
        return scope
            .commit(store, &live_batch, WriteMode::LiveFinal, None)
            .await;
    }
    if !aws_history_turn
        && scope
            .commit(
                store,
                &live_batch,
                WriteMode::LiveDeferred,
                Some(old_cursor.as_ref()),
            )
            .await?
            == RunOutcome::Failed
    {
        return Ok(RunOutcome::Failed);
    }

    // Step 2: older days, oldest window first, continuing behind a window that stays open.
    let mut failure: Option<FetchError> = None;
    let mut provider_down = false;
    let mut retry_day = cursor_day(old_cursor.as_ref(), "retry_day");
    if pass_open && (source != SourceId::Aws || aws_history_turn) {
        let days: Vec<Date> = open_days.iter().copied().collect();
        let all = history_windows(
            &days,
            floor,
            history_end,
            live_chunk_days(source),
            matches!(source, SourceId::Anthropic | SourceId::OpenAi),
        );
        let resumed: Vec<(Date, Date)> = all
            .iter()
            .copied()
            .filter(|w| resume_from.is_some_and(|day| w.1 >= day))
            .collect();
        let mut todo = if !resumed.is_empty() {
            resumed
        } else if retried_today {
            Vec::new()
        } else {
            all
        };
        resume_from = None;
        if source == SourceId::Aws && todo.len() > 1 {
            resume_from = Some(todo[1].0);
            todo.truncate(1);
        }

        let ctx = older_ctx(None);
        for (win_from, win_to) in todo {
            if *cancel.borrow() {
                return Ok(RunOutcome::Cancelled);
            }
            match adapter.fetch(&ctx, window(win_from, win_to), None).await {
                Ok(batch) => {
                    if scope
                        .commit(store, &batch, WriteMode::History, Some(None))
                        .await?
                        == RunOutcome::Failed
                    {
                        return Ok(RunOutcome::Failed);
                    }
                    if batch.incomplete {
                        for (day, outcome) in &batch.days {
                            if matches!(outcome, DayOutcome::Certified { .. }) {
                                open_days.remove(day);
                            }
                        }
                    } else {
                        open_days.retain(|d| *d < win_from || *d > win_to);
                    }
                }
                Err(err) if err.cancelled => return Ok(RunOutcome::Cancelled),
                Err(mut err) => {
                    err.message = format!(
                        "days {} to {}: {}",
                        format_date(win_from),
                        format_date(win_to),
                        err.message
                    );
                    warn!(
                        source = source.as_str(),
                        kind = err.kind.as_str(),
                        from = %format_date(win_from),
                        to = %format_date(win_to),
                        "older days could not be fetched; the live window is already committed"
                    );
                    let stop = !is_window_specific(&err);
                    failure.get_or_insert(err);
                    if stop {
                        provider_down = true;
                        resume_from = Some(win_from);
                        break;
                    }
                }
            }
        }
        if resume_from.is_none() {
            retry_day = Some(today);
        }
    }

    // Step 3: days fetched before a repository was added, bounded per run.
    let mut stale_retry_day = cursor_day(old_cursor.as_ref(), "stale_retry_day");
    let mut stale_after = cursor_day(old_cursor.as_ref(), "stale_after");
    let mut stale_gap: Option<Date> = None;
    if source == SourceId::Github && !provider_down {
        let stale: Vec<(Date, Vec<String>)> = store
            .stale_github_days_with_new_repos()
            .await?
            .into_iter()
            .filter(|(day, _)| *day <= today)
            .collect();
        let has_later = stale
            .iter()
            .any(|(day, _)| stale_after.is_some_and(|after| *day > after));
        if stale_after.is_some() && !has_later && stale_retry_day != Some(today) {
            // Everything behind the open days is done: try the open days again.
            stale_after = None;
        }
        let todo: Vec<&(Date, Vec<String>)> = stale
            .iter()
            .filter(|(day, _)| stale_after.is_none_or(|after| *day > after))
            .take(MAX_STALE_GITHUB_DAYS_PER_RUN)
            .collect();
        if let (Some((first, _)), Some((last, _))) = (todo.first(), todo.last()) {
            let stale_days: BTreeSet<Date> = todo.iter().map(|(day, _)| *day).collect();
            let repos: BTreeSet<String> =
                todo.iter().flat_map(|(_, r)| r.iter().cloned()).collect();
            match adapter
                .fetch(&older_ctx(Some(repos)), window(*first, *last), None)
                .await
            {
                Ok(mut batch) => {
                    batch.days.retain(|(day, _)| stale_days.contains(day));
                    batch.incomplete = batch
                        .days
                        .iter()
                        .any(|(_, o)| matches!(o, DayOutcome::MergeIncompleteEntities { .. }));
                    if scope
                        .commit(store, &batch, WriteMode::History, Some(None))
                        .await?
                        == RunOutcome::Failed
                    {
                        return Ok(RunOutcome::Failed);
                    }
                    if batch.incomplete {
                        stale_after = Some(*last);
                        stale_retry_day = Some(today);
                    }
                }
                Err(err) if err.cancelled => return Ok(RunOutcome::Cancelled),
                Err(mut err) => {
                    err.message = format!(
                        "new repositories, days {} to {}: {}",
                        format_date(*first),
                        format_date(*last),
                        err.message
                    );
                    warn!(
                        source = "github",
                        kind = err.kind.as_str(),
                        "re-fetch for new repositories failed; the live window is already committed"
                    );
                    if is_window_specific(&err) {
                        stale_after = Some(*last);
                        stale_retry_day = Some(today);
                    } else {
                        provider_down = true;
                    }
                    failure.get_or_insert(err);
                }
            }
        }
    }
    if source == SourceId::Github {
        stale_gap = store
            .stale_github_days_with_new_repos()
            .await?
            .first()
            .map(|(day, _)| *day);
        if stale_gap.is_none() {
            stale_after = None;
        }
    }

    // Outcome of the whole run.
    let history_gap = open_days.first().copied();
    let live_gap = live_batch
        .incomplete
        .then(|| live_batch.first_uncertified_day.unwrap_or(live_win.from));
    let last_day = history_gap
        .or(live_gap)
        .map_or(today, |first_open| sub_days(first_open, 1));
    let mut cursor = json!({ "last_day": format_date(last_day) });
    for (key, day) in [
        ("retry_day", retry_day.filter(|_| history_gap.is_some())),
        ("resume_from", resume_from.filter(|_| history_gap.is_some())),
        (
            "stale_retry_day",
            stale_retry_day.filter(|_| stale_after.is_some()),
        ),
        ("stale_after", stale_after),
    ] {
        if let Some(day) = day {
            cursor[key] = json!(format_date(day));
        }
    }
    let mut next_attempt = next_slot;
    if paged && history_gap.is_some() {
        cursor["paged"] = json!(true);
        if live_gap.is_none() {
            cursor["live_day"] = json!(format_date(today));
            // A history window that certified nothing ends the day, so days AWS never answers
            // cost at most one extra request per day.
            let progressed = open_days.len() < open_before;
            if pass_open && (!aws_history_turn || (resume_from.is_some() && progressed)) {
                next_attempt = now_utc + AWS_FOLLOW_UP_DELAY;
            }
        }
    }

    if let Some(err) = failure {
        store.update_live_cursor(source, &cursor).await?;
        if provider_down {
            return scope.fail(store, &err).await;
        }
        // Only some older days failed; they wait for the next daily pass.
        store
            .record_failure(source, &err, &secret_refs, now_utc, next_slot)
            .await?;
        return Ok(RunOutcome::Failed);
    }
    let gap = match (history_gap, live_gap, stale_gap) {
        (Some(day), _, _) => Some(history_gap_text(day)),
        (None, Some(day), _) => Some(format!("day {} is uncertified", format_date(day))),
        (None, None, Some(day)) => Some(format!(
            "days from {} on are uncertified for newly added repositories; they are requested again",
            format_date(day)
        )),
        (None, None, None) => None,
    };
    store
        .finish_live_run(source, now_utc, next_attempt, &cursor, gap.as_deref())
        .await?;
    Ok(if gap.is_some() {
        RunOutcome::Incomplete
    } else {
        RunOutcome::Succeeded
    })
}

/// Run a chunked backfill oldest-window-first for `source` over `[from, to]`.
///
/// - Holds the source lock for one chunk at a time. Between chunks it lets a due scheduled run
///   of the same source go first, for at most `opts.backfill_yield` per scheduled slot.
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
    let earliest_allowed = history_floor(store, source, today).await?;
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
        lock_for_chunk(store, source, true, cancel).await?;
        let posted = store
            .post_fixed_bills(now_utc, next_slot, Some((eff_from, eff_to)))
            .await;
        release_lock(store, source).await;
        let posted = posted?;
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

    let plan = capture_plan(store, config, source, local_offset).await?;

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

    let chunk_days = backfill_chunk_days(source);
    let ctx = AdapterContext {
        http,
        config,
        endpoints,
        retry: opts.retry,
        secrets: mounted_secrets.clone(),
        cancel: cancel.clone(),
        market_holdings: plan.holdings.clone().unwrap_or_default(),
        open_github_prs: Vec::new(),
        github_repo_filter: None,
        commit_stats_cache: store.commit_stats_cache(),
        pr_reviews_cache: PrReviewsCache::default(),
    };

    let mut yielded_slot = None;
    while cur_start <= eff_to {
        lock_for_chunk(store, source, cur_start == eff_from, cancel).await?;
        let cur_end = (cur_start + TimeDuration::days(chunk_days - 1)).min(eff_to);
        let window = FetchWindow {
            from: cur_start,
            to: cur_end,
            now_utc,
            local_offset_minutes: local_offset,
            is_backfill: true,
        };
        let written = backfill_chunk(
            store,
            adapter.as_ref(),
            &ctx,
            window,
            &plan,
            (eff_from, eff_to),
            cur_bf_cursor.as_ref(),
        )
        .await;
        release_lock(store, source).await;
        cur_bf_cursor = written?;
        cur_start = match cur_end.next_day() {
            Some(n) => n,
            None => break,
        };
        if cur_start <= eff_to {
            yield_to_scheduled_run(store, clock, opts, source, &mut yielded_slot, cancel).await?;
        }
    }

    Ok(())
}

fn backfill_interrupted() -> StoreError {
    StoreError::Incomplete("backfill interrupted by shutdown signal".to_owned())
}

/// Take the source lock for one backfill chunk. The first chunk refuses at once when another run
/// holds it; later chunks wait for the scheduled run that went in between.
async fn lock_for_chunk(
    store: &CollectorStore,
    source: SourceId,
    first: bool,
    cancel: &watch::Receiver<bool>,
) -> Result<(), StoreError> {
    let mut cancel = cancel.clone();
    loop {
        if *cancel.borrow() {
            return Err(backfill_interrupted());
        }
        if store.try_lock_source(source).await? {
            return Ok(());
        }
        if first {
            return Err(StoreError::Config(format!(
                "source '{}' is currently locked by another run",
                source.as_str()
            )));
        }
        pause(Duration::from_millis(500), &mut cancel).await;
    }
}

async fn pause(delay: Duration, cancel: &mut watch::Receiver<bool>) {
    tokio::select! {
        _ = tokio::time::sleep(delay) => {}
        _ = cancel.wait_for(|stop| *stop) => {}
    }
}

/// Between chunks, while the lock is free: when a scheduled run is due, wait until it has moved
/// `next_attempt_at`. Each due slot is waited for once, so that a backfill also finishes when no
/// collector is running.
async fn yield_to_scheduled_run(
    store: &CollectorStore,
    clock: &dyn Clock,
    opts: RunnerOptions,
    source: SourceId,
    yielded_slot: &mut Option<OffsetDateTime>,
    cancel: &watch::Receiver<bool>,
) -> Result<(), StoreError> {
    let mut cancel = cancel.clone();
    let deadline = Instant::now() + opts.backfill_yield;
    let Some(slot) = store.load_source(source).await?.next_attempt_at else {
        return Ok(());
    };
    if slot > clock.now_utc() || *yielded_slot == Some(slot) {
        return Ok(());
    }
    *yielded_slot = Some(slot);
    info!(
        source = source.as_str(),
        "backfill pauses for the due scheduled run"
    );
    while Instant::now() < deadline && !*cancel.borrow() {
        if store.load_source(source).await?.next_attempt_at != Some(slot) {
            break;
        }
        pause(
            Duration::from_millis(500).min(opts.backfill_yield),
            &mut cancel,
        )
        .await;
    }
    Ok(())
}

/// Fetch and commit one backfill chunk; returns the checkpoint it stored.
async fn backfill_chunk(
    store: &mut CollectorStore,
    adapter: &dyn Adapter,
    ctx: &AdapterContext<'_>,
    window: FetchWindow,
    plan: &ExpectedPlan,
    (eff_from, eff_to): (Date, Date),
    old_checkpoint: Option<&serde_json::Value>,
) -> Result<Option<serde_json::Value>, StoreError> {
    let source = adapter.source();
    let checkpoint = |last_day: Date| {
        json!({
            "from": format_date(eff_from),
            "to": format_date(eff_to),
            "last_day": format_date(last_day),
        })
    };
    let batch = adapter
        .fetch(ctx, window, old_checkpoint)
        .await
        .map_err(|e| {
            let safe = redact_error(&e.message, &ctx.secret_refs(&[]));
            error!(
                source = source.as_str(),
                kind = e.kind.as_str(),
                from = %format_date(window.from),
                to = %format_date(window.to),
                "backfill chunk failed"
            );
            StoreError::Database(format!("backfill failed ({}): {safe}", e.kind.as_str()))
        })?;
    let new_checkpoint = if batch.incomplete {
        batch
            .first_uncertified_day
            .map(|d| sub_days(d, 1))
            .filter(|&d| d >= eff_from)
            .map(checkpoint)
            .or_else(|| old_checkpoint.cloned())
    } else if window.to >= eff_to {
        None
    } else {
        Some(checkpoint(window.to))
    };
    store
        .write_fetched_run(
            source,
            &batch,
            window.now_utc,
            window.local_offset_minutes,
            window.now_utc, // `next_attempt_at` is not written by a backfill
            WriteMode::Backfill,
            Some((window.from, window.to)),
            Some(plan),
            Some(new_checkpoint.as_ref()),
        )
        .await?;
    if batch.incomplete {
        return Err(StoreError::Incomplete(format!(
            "backfill for '{}' stopped at incomplete chunk {}..={}",
            source.as_str(),
            format_date(window.from),
            format_date(window.to)
        )));
    }
    info!(
        source = source.as_str(),
        from = %format_date(window.from),
        to = %format_date(window.to),
        "backfill chunk committed"
    );
    Ok(new_checkpoint)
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
