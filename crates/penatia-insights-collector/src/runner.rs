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
use tracing::{debug, error, info, warn};

use crate::adapters::{Adapter, AdapterContext, PrReviewsCache, ProviderEndpoints, adapter_for};
use crate::clock::{Clock, date_range_inclusive, format_date, local_date, parse_date, sub_days};
use crate::config::InsightsConfig;
use crate::http::RetryPolicy;
use crate::redact::{MAX_ERROR_CHARS, redact_error};
use crate::store::{
    CollectorStore, ExpectedPlan, LiveOutcome, OpenDayRepos, OutcomeTimes, RunStatus, SourceRow,
    StoreError, WriteMode,
};
use crate::types::{DayBasis, ErrorKind, FetchError, FetchWindow, FetchedBatch, SourceId};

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
    /// A price source without a holding: nothing was asked and nothing was recorded.
    SkippedNoHoldings,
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
/// - Any 403, also a rate limit: never before the next scheduled slot.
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
    let earliest = match err.kind {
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
    };
    if err.http_status == Some(403) {
        earliest.max(next_slot)
    } else {
        earliest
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

/// Reload and validate `insights.toml` from `config_path`, then execute one live run. A file that
/// is not valid is a refusal like one that is not synced: it is shown in the status, and the
/// source is due again at once.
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
    let now_utc = clock.now_utc();
    let loaded = InsightsConfig::load_file(config_path).and_then(|(cfg, _warnings)| {
        cfg.check_accepted_gaps(now_utc)?;
        Ok(cfg)
    });
    let cfg = match loaded {
        Ok(cfg) => cfg,
        Err(problem) => {
            let msg = format!("insights.toml is not valid: {problem}");
            // Another process that holds the lock writes the status of its own run.
            if store.try_lock_source(source).await? {
                if let Ok(row) = store.load_source(source).await {
                    let _ = record_refusal(store, &row, now_utc, &msg, &[]).await;
                }
                release_lock(store, source).await;
            }
            return Err(StoreError::StaleConfig(msg));
        }
    };
    run_once(store, http, &cfg, endpoints, clock, opts, source, cancel).await
}

/// Show in the status that the configuration does not allow a run. The open day and its
/// repositories stay in the text. It cost no request, so the source is due again at once: the
/// next pass or start looks again.
async fn record_refusal(
    store: &CollectorStore,
    row: &SourceRow,
    now_utc: OffsetDateTime,
    msg: &str,
    secrets: &[&str],
) -> Result<(), StoreError> {
    let mut err = FetchError::upstream(None, msg);
    if let Some((day, lacking)) = read_lacking(row.last_error.as_deref()) {
        err.message = append_open_day(&redact_error(&err.message, secrets), day, &lacking);
    }
    let status = RunStatus {
        outcome: LiveOutcome::Failed {
            error: &err,
            secrets,
        },
        cursor: None,
        next_attempt_at: now_utc,
        times: row.outcome_times(now_utc),
    };
    store.record_run_status(row.id, now_utc, &status).await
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
    config
        .check_accepted_gaps(clock.now_utc())
        .map_err(StoreError::Config)?;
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
    times: OutcomeTimes,
    plan: &'a ExpectedPlan,
    secrets: &'a [&'a str],
    max_jitter_s: u64,
}

impl RunScope<'_> {
    /// Record a failed run (§3.3 #2) with the retry time that fits the error. The cursor stays
    /// as the last stored chunk left it.
    async fn fail(
        &self,
        store: &CollectorStore,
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
        self.record_failure(store, err, next_try).await
    }

    async fn record_failure(
        &self,
        store: &CollectorStore,
        err: &FetchError,
        next_attempt_at: OffsetDateTime,
    ) -> Result<RunOutcome, StoreError> {
        let status = RunStatus {
            outcome: LiveOutcome::Failed {
                error: err,
                secrets: self.secrets,
            },
            cursor: None,
            next_attempt_at,
            times: self.times,
        };
        store
            .record_run_status(self.source, self.now_utc, &status)
            .await?;
        Ok(RunOutcome::Failed)
    }

    /// Commit one batch together with the outcome that `progress` has once it is stored: complete,
    /// or incomplete while a day is open. Returns that outcome, or `None` when the write failed
    /// and the run must end. A range that failed before keeps its days open, so such a batch is
    /// stored as incomplete, and the run records the failure once more at its end.
    ///
    /// A refused plan or a database write error is recorded in `activity.source`, so the source
    /// is not fetched again every 60 seconds.
    async fn commit(
        &self,
        store: &mut CollectorStore,
        batch: &FetchedBatch,
        progress: &mut Progress,
    ) -> Result<Option<RunOutcome>, StoreError> {
        let cursor = progress.cursor();
        // A run in which a range failed is no success, whatever is stored behind the failure.
        let gap = progress.gap().or_else(|| {
            progress
                .failure
                .as_ref()
                .map(|err| redact_error(&err.message, self.secrets))
        });
        let (outcome, result) = match &gap {
            Some(gap) => (LiveOutcome::Incomplete { gap }, RunOutcome::Incomplete),
            None => (
                LiveOutcome::Complete {
                    data_as_of: progress.data_as_of,
                },
                RunOutcome::Succeeded,
            ),
        };
        let written = store
            .write_fetched_run(
                self.source,
                batch,
                self.now_utc,
                self.local_offset,
                WriteMode::Live(RunStatus {
                    outcome,
                    cursor: Some(&cursor),
                    next_attempt_at: progress.next_attempt,
                    times: self.times,
                }),
                Some(self.plan),
            )
            .await;
        match written {
            Ok(()) => {
                progress.chunk_stored();
                info!(
                    source = self.source.as_str(),
                    days = batch.days.len(),
                    incomplete = batch.incomplete,
                    "collection chunk committed"
                );
                Ok(Some(result))
            }
            Err(StoreError::StaleConfig(msg)) => {
                // The next pass goes by the configuration that is synced now.
                let err = FetchError::upstream(None, msg.clone());
                let err = progress.with_open_day(err, self.secrets);
                let _ = self.record_failure(store, &err, self.now_utc).await;
                Err(StoreError::StaleConfig(msg))
            }
            Err(err) => {
                let err = FetchError::upstream(None, format!("database commit failed: {err}"));
                warn!(
                    source = self.source.as_str(),
                    error = %redact_error(&err.message, self.secrets),
                    "collection write failed; recording failure to prevent tight retry loop"
                );
                let err = progress.with_open_day(err, self.secrets);
                self.fail(store, &err).await?;
                Ok(None)
            }
        }
    }
}

/// What is still open while a live run stores one chunk after the other. It is brought up to date
/// before a chunk is written, so the chunk's transaction carries the outcome that is true once it
/// is stored.
struct Progress {
    today: Date,
    live_from: Date,
    /// Days before the live window that are neither complete nor accepted as a gap.
    open_days: BTreeSet<Date>,
    /// Days before the live window that are not complete and accepted as a gap.
    accepted: BTreeSet<Date>,
    /// First day of the live window without a whole answer.
    live_gap: Option<Date>,
    /// Days that lack repositories added later, with those repositories.
    stale: Vec<(Date, Vec<String>)>,
    /// GitHub: repositories that are known to lack a whole answer for an open day.
    lacking: BTreeMap<Date, Lacking>,
    /// The same for later runs of this process; only a GitHub run has it.
    known_lacking: Option<OpenDayRepos>,
    /// Open day and repositories as the database has them, without a chunk not stored yet.
    stored_open: Option<OpenDay>,
    retry_day: Option<Date>,
    resume_from: Option<Date>,
    stale_retry_day: Option<Date>,
    stale_after: Option<Date>,
    /// Last of the `stale` days that this run fetches.
    stale_turn: Option<Date>,
    paged_day: Option<Date>,
    live_day: Option<Date>,
    /// Freshness of the live window; stored only when nothing is left open.
    data_as_of: Option<OffsetDateTime>,
    next_attempt: OffsetDateTime,
    /// First range that failed although the run went on.
    failure: Option<FetchError>,
}

impl Progress {
    fn cursor(&self) -> serde_json::Value {
        let history_gap = self.open_days.first().copied();
        // An accepted day is not collected either: the position stays before it, so that it is
        // found again when it is no longer accepted.
        let last_day = history_gap
            .into_iter()
            .chain(self.accepted.first().copied())
            .min()
            .or(self.live_gap)
            .map_or(self.today, |first_open| sub_days(first_open, 1));
        let mut cursor = json!({ "last_day": format_date(last_day) });
        let of_history = |day: Option<Date>| day.filter(|_| history_gap.is_some());
        let of_stale = |day: Option<Date>| day.filter(|_| !self.stale.is_empty());
        for (key, day) in [
            ("retry_day", of_history(self.retry_day)),
            ("resume_from", of_history(self.resume_from)),
            ("paged_day", of_history(self.paged_day)),
            (
                "live_day",
                of_history(self.live_day.filter(|_| self.paged_day.is_some())),
            ),
            (
                "stale_retry_day",
                of_stale(self.stale_retry_day.filter(|_| self.stale_after.is_some())),
            ),
            ("stale_after", of_stale(self.stale_after)),
            ("stale_turn", of_stale(self.stale_turn)),
        ] {
            if let Some(day) = day {
                cursor[key] = json!(format_date(day));
            }
        }
        if !self.accepted.is_empty() {
            cursor["accepted_gaps"] = day_ranges(self.accepted.iter().copied())
                .into_iter()
                .map(|(from, to)| json!([format_date(from), format_date(to)]))
                .collect();
        }
        cursor
    }

    /// Text for the first open range, or `None` when every day of the source is stored.
    fn gap(&self) -> Option<String> {
        // The day and its repositories come first; the explanation only when there is room.
        let explained = |text: String, explanation: &str| {
            let full = format!("{text}; {explanation}");
            if full.chars().count() <= MAX_ERROR_CHARS {
                full
            } else {
                text
            }
        };
        if let Some(&day) = self.open_days.first() {
            return Some(explained(
                self.uncertified_text(day),
                "it and other open older days are requested again, newer days are collected",
            ));
        }
        if let Some(day) = self.live_gap {
            return Some(self.uncertified_text(day));
        }
        let (day, repos) = self.stale.first()?;
        let prefix = format!(
            "days from {} on are uncertified for newly added repositories: ",
            format_date(*day)
        );
        let added = Lacking {
            repos: repos.iter().cloned().collect(),
            unnamed: 0,
        };
        Some(explained(
            name_repos(&prefix, &added, MAX_ERROR_CHARS),
            "they are requested again",
        ))
    }

    fn uncertified_text(&self, day: Date) -> String {
        match self.lacking.get(&day).filter(|lacking| !lacking.is_empty()) {
            Some(lacking) => lacking_text(day, lacking, MAX_ERROR_CHARS),
            None => format!("day {} is uncertified", format_date(day)),
        }
    }

    /// First open day whose repositories are known. A day of the live window is in `lacking` only
    /// while it is open, also before the window is fetched. A day that only lacks repositories
    /// added later is taken when no day is open: it is complete for all others.
    fn open_with_repos(&self) -> Option<OpenDay> {
        let known = |day: Date| self.lacking.get(&day).filter(|open| !open.is_empty());
        let mut open = self
            .lacking
            .keys()
            .copied()
            .filter(|day| *day >= self.live_from || self.open_days.contains(day));
        if let Some((day, lacking)) = open.find_map(|day| Some((day, known(day)?))) {
            return Some(OpenDay {
                lacks_only_added: false,
                day,
                lacking: lacking.clone(),
            });
        }
        if !self.open_days.is_empty() || self.live_gap.is_some() {
            return None;
        }
        self.stale
            .iter()
            .find_map(|(day, _)| Some((*day, known(*day)?)))
            .map(|(day, lacking)| OpenDay {
                lacks_only_added: true,
                day,
                lacking: lacking.clone(),
            })
    }

    /// An error of a source with an open day names that day's repositories too. When a chunk could
    /// not be stored, what was open before it still is.
    fn with_open_day(&self, mut err: FetchError, secrets: &[&str]) -> FetchError {
        let open = match (self.stored_open.clone(), self.open_with_repos()) {
            (Some(stored), Some(now)) if stored.day == now.day => Some(OpenDay {
                lacking: stored.lacking.merged(now.lacking),
                ..now
            }),
            (stored, now) => stored
                .into_iter()
                .chain(now)
                .min_by_key(|open| (open.lacks_only_added, open.day)),
        };
        if let Some(open) = open {
            err.message = append_open_day(
                &redact_error(&err.message, secrets),
                open.day,
                &open.lacking,
            );
        }
        err
    }

    /// The chunk that was taken over last is in the database.
    fn chunk_stored(&mut self) {
        self.stored_open = self.open_with_repos();
        self.remember_lacking();
    }

    /// Take over an answer for `[from, to]`, which may reach from older days into the live window.
    /// Only a day that the answer certifies is closed.
    fn absorb(&mut self, batch: &FetchedBatch, to: Date) {
        let certified: BTreeSet<Date> = batch.certified_days().collect();
        self.open_days.retain(|day| !certified.contains(day));
        self.stale.retain(|(day, _)| !certified.contains(day));
        self.lacking.retain(|day, _| !certified.contains(day));
        for (day, repos) in &batch.uncertified_entities {
            let lacking = Lacking {
                repos: repos.clone(),
                unnamed: 0,
            };
            self.lacking.insert(*day, lacking);
        }
        if to >= self.live_from {
            let names_no_day = batch.incomplete && batch.uncertified_days().next().is_none();
            self.live_gap = date_range_inclusive(self.live_from, self.today)
                .into_iter()
                // An answer that calls itself incomplete without naming a day is never whole.
                .find(|day| names_no_day || !certified.contains(day));
            self.data_as_of = batch.data_as_of;
        }
    }

    fn remember_lacking(&self) {
        let Some(memory) = &self.known_lacking else {
            return;
        };
        let known = self
            .lacking
            .iter()
            .filter(|(_, lacking)| lacking.unnamed == 0)
            .map(|(day, lacking)| (*day, lacking.repos.clone()))
            .collect();
        *memory.lock().expect("no panic while locked") = known;
    }

    /// Take over an answer that concerns only `repos`, which were added later. It closes no day:
    /// what another repository lacks is still missing.
    fn absorb_added_repos(&mut self, batch: &FetchedBatch, repos: &BTreeSet<String>) {
        let certified: BTreeSet<Date> = batch.certified_days().collect();
        self.stale.retain(|(day, _)| !certified.contains(day));
        for (day, lacking) in &mut self.lacking {
            if certified.contains(day) {
                lacking.repos.retain(|repo| !repos.contains(repo));
            }
        }
        for (day, more) in &batch.uncertified_entities {
            if self.open_days.contains(day) && !self.lacking.contains_key(day) {
                // Others lack this day too, but which ones is not known: naming only the added
                // ones would look complete. The next request of the day names them all.
                continue;
            }
            self.lacking
                .entry(*day)
                .or_default()
                .repos
                .extend(more.iter().cloned());
        }
    }

    /// Choose the days that this run fetches for new repositories, bounded per run. The choice is
    /// stored with the live window, before the first of these requests.
    fn plan_stale_turn(&mut self) {
        let has_later = self
            .stale
            .iter()
            .any(|(day, _)| self.stale_after.is_some_and(|after| *day > after));
        if !has_later && self.stale_retry_day != Some(self.today) {
            // Everything behind the open days is done: try the open days again.
            self.stale_after = None;
        }
        self.stale_turn = self
            .stale
            .iter()
            .map(|(day, _)| *day)
            .filter(|day| self.stale_after.is_none_or(|after| *day > after))
            .take(MAX_STALE_GITHUB_DAYS_PER_RUN)
            .last();
    }

    /// The window before `next` is done with, whether it could be stored or not. The pass over
    /// older days ends with its last window.
    fn advance(&mut self, next: Option<Date>) {
        self.resume_from = next;
        if next.is_none() {
            self.retry_day = Some(self.today);
        }
    }

    /// The error that ends the run is its status and decides the next attempt. An earlier range
    /// that failed is named behind it; its error never carries a wait of its own.
    fn stop_with(&mut self, mut err: FetchError) -> FetchError {
        if let Some(earlier) = self.failure.take() {
            err.message = format!("{}; before that, {}", err.message, earlier.message);
        }
        err
    }
}

/// Say which days were requested.
fn name_days(mut err: FetchError, what: &str, from: Date, to: Date) -> FetchError {
    err.message = format!(
        "{what}days {} to {}: {}",
        format_date(from),
        format_date(to),
        err.message
    );
    err
}

/// True when the error concerns the requested days (the provider refused or garbled this one
/// answer) and other days may still be fetched. Rate limits, network and credential errors
/// concern the whole provider and end the run.
fn is_window_specific(err: &FetchError) -> bool {
    matches!(err.kind, ErrorKind::Parse | ErrorKind::Upstream) && err.retry_after_s.is_none()
}

/// Between an open day and its repositories in `last_error`; also read back, because a run that
/// does not request the day cannot know them otherwise.
const LACKING: &str = " is uncertified for ";

/// Characters of an error that stay in the status next to the repositories of an open day.
const MIN_ERROR_ROOM: usize = 90;

/// Repositories without a whole answer for a day.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Lacking {
    repos: BTreeSet<String>,
    /// Further ones that the status of an earlier process had no room to name.
    unnamed: usize,
}

/// The day that an error names, with its repositories.
#[derive(Debug, Clone)]
struct OpenDay {
    /// Complete for every repository that was configured when it was collected.
    lacks_only_added: bool,
    day: Date,
    lacking: Lacking,
}

impl Lacking {
    fn is_empty(&self) -> bool {
        self.repos.is_empty() && self.unnamed == 0
    }

    /// Everything that one of the two names, and no fewer repositories than either counts.
    fn merged(mut self, other: Self) -> Self {
        let count = (self.repos.len() + self.unnamed).max(other.repos.len() + other.unnamed);
        self.repos.extend(other.repos);
        self.unnamed = count.saturating_sub(self.repos.len());
        self
    }
}

/// `prefix` and the repositories in at most `room` characters: whole names, as many as fit, and
/// the number of the others.
fn name_repos(prefix: &str, lacking: &Lacking, room: usize) -> String {
    let names: Vec<&str> = lacking.repos.iter().map(String::as_str).collect();
    let text = |shown: usize| {
        let mut items: Vec<String> = names[..shown]
            .iter()
            .map(|name| (*name).to_owned())
            .collect();
        match names.len() - shown + lacking.unnamed {
            0 => {}
            more if shown == 0 => items.push(format!("{more} repositories")),
            more => items.push(format!("and {more} more")),
        }
        format!("{prefix}{}", items.join(", "))
    };
    (0..=names.len())
        .rev()
        .map(text)
        .find(|text| text.chars().count() <= room)
        .unwrap_or_else(|| text(0))
}

/// Open day and repositories that the last run wrote into `last_error`.
fn read_lacking(last_error: Option<&str>) -> Option<(Date, Lacking)> {
    let (before, after) = last_error?.rsplit_once(LACKING)?;
    let day = parse_date(before.get(before.len().checked_sub(10)?..)?).ok()?;
    let mut found = Lacking::default();
    for item in after.split(';').next()?.split(", ") {
        let number = item
            .strip_prefix("and ")
            .and_then(|rest| rest.strip_suffix(" more"))
            .or_else(|| item.strip_suffix(" repositories"));
        match number.and_then(|number| number.parse().ok()) {
            Some(more) => found.unnamed = more,
            None => {
                found.repos.insert(item.to_owned());
            }
        }
    }
    Some((day, found))
}

/// What earlier runs found out about the days that are still open, for the configured
/// repositories. The status has the names of one day, as far as they fit; `known` has those of
/// every day, but only in the process that found them. For the day of the status it counts only
/// when it is the same set.
fn named_repos(
    last_error: Option<&str>,
    configured: &BTreeMap<String, OffsetDateTime>,
    known: &BTreeMap<Date, BTreeSet<String>>,
    still_open: &BTreeSet<Date>,
) -> BTreeMap<Date, Lacking> {
    let mut out: BTreeMap<Date, Lacking> = known
        .iter()
        .map(|(day, repos)| {
            let lacking = Lacking {
                repos: repos.clone(),
                unnamed: 0,
            };
            (*day, lacking)
        })
        .collect();
    if let Some((day, found)) = read_lacking(last_error) {
        let is_same = out.get(&day).is_some_and(|all| {
            all.repos.len() == found.repos.len() + found.unnamed
                && all.repos.is_superset(&found.repos)
        });
        if !is_same {
            out.insert(day, found);
        }
    }
    out.retain(|day, lacking| {
        lacking.repos.retain(|repo| configured.contains_key(repo));
        lacking.unnamed = lacking.unnamed.min(configured.len() - lacking.repos.len());
        still_open.contains(day)
    });
    out
}

fn lacking_text(day: Date, lacking: &Lacking, room: usize) -> String {
    name_repos(&format!("day {}{LACKING}", format_date(day)), lacking, room)
}

/// Name the open day and its repositories behind an error, so that a later run can read them from
/// the status. A long error is cut to leave room for them.
fn append_open_day(message: &str, day: Date, lacking: &Lacking) -> String {
    let cut = |room: usize| message.chars().take(room).collect::<String>();
    let kept = cut(MIN_ERROR_ROOM).chars().count();
    let open = lacking_text(day, lacking, MAX_ERROR_CHARS - 2 - kept);
    let room = (MAX_ERROR_CHARS - 2).saturating_sub(open.chars().count());
    format!("{}; {open}", cut(room))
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

/// GitHub days that lack repositories added later. An accepted day before the live window is left
/// as it is.
async fn load_stale_days(
    store: &CollectorStore,
    config: &InsightsConfig,
    source: SourceId,
    live_from: Date,
) -> Result<Vec<(Date, Vec<String>)>, StoreError> {
    if source != SourceId::Github {
        return Ok(Vec::new());
    }
    let mut days = store.stale_github_days_with_new_repos().await?;
    days.retain(|(day, _)| *day >= live_from || !config.is_gap_accepted(source, *day));
    Ok(days)
}

/// Read what this run will vouch for: repositories, market holdings and the local day boundary.
/// Every commit compares it again under the config lock.
async fn capture_plan(
    store: &CollectorStore,
    config: &InsightsConfig,
    source: SourceId,
    local_offset: i32,
    is_backfill: bool,
) -> Result<ExpectedPlan, StoreError> {
    let mut plan = ExpectedPlan::default();
    if !is_backfill {
        let gaps = config.accepted_gaps_text(source);
        if store.load_accepted_gaps(source).await? != gaps {
            return Err(StoreError::StaleConfig(format!(
                "the accepted gaps of '{source}' in insights.toml differ from the synced ones; run sync-config"
            )));
        }
        plan.accepted_gaps = Some(gaps);
    }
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

/// Consecutive days as inclusive ranges; `days` are in ascending order.
fn day_ranges(days: impl Iterator<Item = Date>) -> Vec<(Date, Date)> {
    let mut ranges: Vec<(Date, Date)> = Vec::new();
    for day in days {
        match ranges.last_mut() {
            Some((_, end)) if end.next_day() == Some(day) => *end = day,
            _ => ranges.push((day, day)),
        }
    }
    ranges
}

/// The accepted ranges that the last stored chunk wrote into the cursor.
fn cursor_accepted_gaps(cursor: Option<&serde_json::Value>) -> Vec<(Date, Date)> {
    let day = |value: &serde_json::Value| value.as_str().and_then(|text| parse_date(text).ok());
    cursor
        .and_then(|cursor| cursor.get("accepted_gaps")?.as_array())
        .into_iter()
        .flatten()
        .filter_map(|range| Some((day(range.get(0)?)?, day(range.get(1)?)?)))
        .collect()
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
    let mut windows = Vec::new();
    for (start, end) in day_ranges(days.iter().copied()) {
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
/// Every window is one transaction that holds its data, its coverage, the cursor and the outcome
/// of the run so far: incomplete while anything is open, and complete (with the new `data_as_of`)
/// only in the transaction that closes the last open day. A run that is interrupted between two
/// windows has therefore already said what is missing. A window that fails writes the failure
/// columns only (§3.3 #2); when later windows of the run are stored, the failure is written again
/// at the end, so that it is the outcome of the run.
///
/// The cursor moves only with a stored window or an explicitly incomplete answer. It holds dates
/// only: `last_day` before the first day that is open or accepted as a gap, `accepted_gaps` (the
/// ranges of accepted days that are not complete), `resume_from` (where a pass over older days
/// continues), `retry_day` (day on which that pass was finished or, next to `resume_from`,
/// continued), `paged_day` and `live_day` (AWS: day on which its long answer proved too long, and
/// day of the last stored live window), and for step 3 `stale_after` / `stale_retry_day` (last
/// day passed over, and when) and `stale_turn` (last day the run was about to fetch).
///
/// A failure cannot note which windows it has passed. The next run infers it: when the last run
/// stored its live window and then ended with an unusable answer, it went through all windows
/// that the cursor still names.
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

    let plan = match capture_plan(store, config, source, local_offset, false).await {
        Ok(plan) => plan,
        Err(StoreError::StaleConfig(msg)) => {
            let _ = record_refusal(store, &row, now_utc, &msg, &secret_refs).await;
            return Err(StoreError::StaleConfig(msg));
        }
        Err(err) => return Err(err),
    };
    let scope = RunScope {
        source,
        now_utc,
        started,
        local_offset,
        times: row.outcome_times(now_utc),
        plan: &plan,
        secrets: &secret_refs,
        max_jitter_s: opts.max_jitter_s,
    };
    if plan.holdings.as_ref().is_some_and(Vec::is_empty) {
        // No request, so no outcome: the first holding still gets the whole initial history.
        // The next poll looks again.
        debug!(
            source = source.as_str(),
            "no holding uses this price source; skipping without a request"
        );
        return Ok(RunOutcome::SkippedNoHoldings);
    }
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
        run_pages_cache: store.run_pages_cache(),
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
        run_pages_cache: live_ctx.run_pages_cache.clone(),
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
    let old_day = |key: &str| cursor_day(old_cursor.as_ref(), key);
    let history_end = sub_days(live_win.from, 1);
    let floor = history_floor(store, source, today).await?;
    let (accepted, open_days): (BTreeSet<Date>, BTreeSet<Date>) = store
        .load_open_days(
            source,
            floor,
            old_day("last_day").and_then(Date::next_day),
            history_end,
        )
        .await?
        .into_iter()
        .partition(|day| config.is_gap_accepted(source, *day));
    if !accepted.is_empty() {
        let ranges: Vec<String> = day_ranges(accepted.iter().copied())
            .into_iter()
            .map(|(from, to)| format!("{} to {}", format_date(from), format_date(to)))
            .collect();
        info!(
            source = source.as_str(),
            days = accepted.len(),
            ranges = %ranges.join(", "),
            "days skipped because of an accepted gap"
        );
    }
    // An entry was removed: its days are due now, not with the next daily pass.
    let is_reopened = cursor_accepted_gaps(old_cursor.as_ref())
        .into_iter()
        .any(|(from, to)| open_days.range(from..=to).next().is_some());

    // Day of the last run if that run stored its live window and then ended with an unusable
    // answer for older days. It has then gone through every window it still had to fetch.
    // Only a refused configuration is due again at once; it says nothing about the provider.
    let last_failure = row.last_attempt_at.filter(|at| {
        row.last_failure_at.is_some()
            && row.last_failure_at > row.last_success_at.max(row.last_incomplete_at)
            && matches!(row.last_error_kind.as_deref(), Some("parse" | "upstream"))
            && row.next_attempt_at.is_some_and(|next| next > *at)
    });
    let passed_day = match last_failure.filter(|_| source != SourceId::Aws) {
        Some(at) => {
            let day = source_today(source, at, local_offset);
            (store.day_fetched_at(source, day).await? == Some(at)).then_some(day)
        }
        None => None,
    };
    let old_resume = old_day("resume_from").filter(|_| !is_reopened);
    let mut retry_day = old_day("retry_day").filter(|_| !is_reopened);
    // `retry_day` next to `resume_from`: the pass was a continued one, which does not stop at an
    // unusable answer.
    let is_pass_over = old_resume.is_some() && passed_day.is_some() && passed_day == retry_day;
    let old_resume = old_resume.filter(|_| !is_pass_over);
    let retried_today = retry_day == Some(today);
    // A failed run leaves the cursor alone, so the status itself says that the last AWS answer
    // was unusable. Repeating the same billed request every day would never bring current data.
    let unusable_at = last_failure
        .filter(|_| source == SourceId::Aws)
        .map(|at| at.date());

    // Windows of the pass over older days: none once a pass has finished today.
    let mut todo = history_windows(
        &open_days.iter().copied().collect::<Vec<_>>(),
        floor,
        history_end,
        live_chunk_days(source),
        matches!(source, SourceId::Anthropic | SourceId::OpenAi),
    );
    if let Some(day) = old_resume
        && todo.iter().any(|w| w.1 >= day)
    {
        todo.retain(|w| w.1 >= day);
    } else if retried_today {
        todo.clear();
    }
    if unusable_at.is_some() && unusable_at == old_day("live_day") && old_resume.is_some() {
        // The last run asked for the first of these windows in vain: go on behind it.
        todo.drain(..todo.len().min(1));
        if todo.is_empty() {
            retry_day = Some(today);
        }
    }
    let pass_open = !todo.is_empty();
    if pass_open && old_resume.is_some() && source != SourceId::Aws {
        retry_day = Some(today);
    }

    let old_turn = old_day("stale_turn").filter(|_| passed_day.is_some());
    let known_lacking = (source == SourceId::Github).then(|| store.open_day_repos());
    let lacking = match (&plan.repos, &known_lacking) {
        (Some(repos), Some(memory)) => {
            // A day of the live window counts too: when this run cannot fetch the window, the day
            // is as open as before.
            let mut still_open: BTreeSet<Date> = store
                .load_open_days(source, live_win.from, Some(live_win.from), today)
                .await?
                .into_iter()
                .collect();
            still_open.extend(open_days.iter().chain(&accepted));
            let known = memory.lock().expect("no panic while locked");
            named_repos(row.last_error.as_deref(), repos, &known, &still_open)
        }
        _ => BTreeMap::new(),
    };
    let mut progress = Progress {
        today,
        live_from: live_win.from,
        open_days,
        accepted,
        live_gap: None,
        stale: load_stale_days(store, config, source, live_win.from).await?,
        lacking,
        known_lacking,
        stored_open: None,
        retry_day,
        resume_from: todo.first().map(|w| w.0),
        stale_retry_day: old_turn.and(passed_day).or(old_day("stale_retry_day")),
        stale_after: old_turn.or(old_day("stale_after")),
        stale_turn: None,
        paged_day: old_day("paged_day").or(unusable_at.map(|_| today)),
        live_day: old_day("live_day"),
        data_as_of: None,
        next_attempt: next_slot,
        failure: None,
    };
    progress.stored_open = progress.open_with_repos();

    // AWS bills each request and OpenRouter returns its whole history in one answer, so older
    // days and the live window go into a single request.
    if let Some(&from) = progress.open_days.first()
        && matches!(source, SourceId::Aws | SourceId::OpenRouter)
        && !retried_today
        && progress.paged_day.is_none()
    {
        let mut batch = match adapter.fetch(&live_ctx, window(from, today), None).await {
            Ok(batch) => batch,
            Err(err) if err.cancelled => return Ok(RunOutcome::Cancelled),
            Err(err) => {
                return scope.fail(store, &name_days(err, "", from, today)).await;
            }
        };
        if source == SourceId::Aws && !batch.certifies_any_day() {
            warn!(
                source = "aws",
                "the long Cost Explorer answer was paged; the live window and the older days follow in separate small runs"
            );
            progress.paged_day = Some(today);
            progress.next_attempt = now_utc + AWS_FOLLOW_UP_DELAY;
            // No data, but a checkpoint: it is checked against the configuration like data.
            let stored = scope
                .commit(store, &FetchedBatch::new(), &mut progress)
                .await?;
            return Ok(stored.unwrap_or(RunOutcome::Failed));
        }
        // The request spans days that are verified or accepted already: they are left alone.
        batch.keep_days(|day| day >= live_win.from || progress.open_days.contains(&day));
        progress.absorb(&batch, today);
        // Days that stay open are part of tomorrow's request again.
        progress.resume_from = None;
        progress.retry_day = None;
        let stored = scope.commit(store, &batch, &mut progress).await?;
        return Ok(stored.unwrap_or(RunOutcome::Failed));
    }

    // Step 1: the live window. Nothing older can prevent it. AWS gets one request per run, so its
    // older weeks are fetched by later runs of the same day.
    let aws_history_turn = source == SourceId::Aws
        && progress.paged_day.is_some()
        && pass_open
        && progress.live_day == Some(today);
    let mut outcome = RunOutcome::Incomplete;
    if aws_history_turn {
        progress.data_as_of = store.day_fetched_at(source, today).await?;
    } else {
        let batch = match adapter
            .fetch(&live_ctx, live_win, old_cursor.as_ref())
            .await
        {
            Ok(batch) => batch,
            Err(err) if err.cancelled => {
                info!(
                    source = source.as_str(),
                    "collection interrupted cleanly by shutdown signal"
                );
                return Ok(RunOutcome::Cancelled);
            }
            Err(err) => {
                warn!(
                    source = source.as_str(),
                    kind = err.kind.as_str(),
                    status = ?err.http_status,
                    "collection run failed; staged data discarded"
                );
                let err = progress.with_open_day(
                    name_days(err, "", live_win.from, live_win.to),
                    scope.secrets,
                );
                return scope.fail(store, &err).await;
            }
        };
        progress.absorb(&batch, live_win.to);
        progress.plan_stale_turn();
        progress.live_day = progress.live_gap.is_none().then_some(today);
        if source == SourceId::Aws && pass_open && progress.live_gap.is_none() {
            progress.next_attempt = now_utc + AWS_FOLLOW_UP_DELAY;
        }
        match scope.commit(store, &batch, &mut progress).await? {
            Some(stored) => outcome = stored,
            None => return Ok(RunOutcome::Failed),
        }
        if source == SourceId::Aws {
            return Ok(outcome);
        }
        if batch.incomplete && !progress.stale.is_empty() {
            // A day that was open before is stored with every repository now.
            progress.stale = load_stale_days(store, config, source, live_win.from).await?;
        }
    }

    // Step 2: older days, oldest window first, continuing behind a window that stays open.
    let ctx = older_ctx(None);
    let mut upstream_failed = false;
    for (nth, &(from, to)) in todo.iter().enumerate() {
        if *cancel.borrow() {
            return Ok(RunOutcome::Cancelled);
        }
        let next = todo.get(nth + 1).map(|w| w.0);
        match adapter.fetch(&ctx, window(from, to), None).await {
            Ok(mut batch) => {
                upstream_failed = false;
                // Neighbours of a gap only prove that the provider answered.
                batch.keep_days(|day| progress.open_days.contains(&day));
                let open_before = progress.open_days.len();
                progress.absorb(&batch, to);
                progress.advance(next);
                // A week without any answer ends the AWS day, so days AWS never answers cost at
                // most one extra request per day.
                if source == SourceId::Aws
                    && next.is_some()
                    && progress.open_days.len() < open_before
                {
                    progress.next_attempt = now_utc + AWS_FOLLOW_UP_DELAY;
                }
                match scope.commit(store, &batch, &mut progress).await? {
                    Some(stored) => outcome = stored,
                    None => return Ok(RunOutcome::Failed),
                }
            }
            Err(err) if err.cancelled => return Ok(RunOutcome::Cancelled),
            Err(err) => {
                let err = name_days(err, "", from, to);
                warn!(
                    source = source.as_str(),
                    kind = err.kind.as_str(),
                    from = %format_date(from),
                    to = %format_date(to),
                    "older days could not be fetched; the live window is already committed"
                );
                if source == SourceId::Aws {
                    return scope.fail(store, &err).await;
                }
                // Two ranges in a row look like an outage: continue there in a few minutes. A
                // pass that was continued goes on instead, so a range that always fails cannot
                // hold back the ranges behind it.
                let is_outage =
                    upstream_failed && err.kind == ErrorKind::Upstream && old_resume.is_none();
                if is_outage || !is_window_specific(&err) {
                    // The cursor still names the first window behind the last stored one.
                    let err = progress.stop_with(err);
                    let err = progress.with_open_day(err, scope.secrets);
                    return scope.fail(store, &err).await;
                }
                upstream_failed = err.kind == ErrorKind::Upstream;
                progress.advance(next);
                // Only this range failed; it waits for the next daily pass.
                let err = progress.failure.get_or_insert(err).clone();
                let err = progress.with_open_day(err, scope.secrets);
                outcome = scope.record_failure(store, &err, next_slot).await?;
            }
        }
        if source == SourceId::Aws {
            return Ok(outcome);
        }
    }

    // Step 3: days fetched before a repository was added, bounded per run.
    // Neighbouring days that lack the same repositories share a request. A repository is never
    // requested for a day that has it already.
    let mut groups: Vec<(Vec<Date>, &Vec<String>)> = Vec::new();
    let stale = progress.stale.clone();
    for (day, repos) in stale
        .iter()
        .filter(|(day, _)| progress.stale_after.is_none_or(|after| *day > after))
        .filter(|(day, _)| progress.stale_turn.is_some_and(|last| *day <= last))
    {
        match groups.last_mut() {
            Some((days, same)) if *same == repos => days.push(*day),
            _ => groups.push((vec![*day], repos)),
        }
    }
    for (days, repos) in groups {
        if *cancel.borrow() {
            return Ok(RunOutcome::Cancelled);
        }
        let (from, to) = (days[0], days[days.len() - 1]);
        let added: BTreeSet<String> = repos.iter().cloned().collect();
        let ctx = older_ctx(Some(added.clone()));
        match adapter.fetch(&ctx, window(from, to), None).await {
            Ok(mut batch) => {
                batch.keep_days(|day| days.contains(&day));
                progress.absorb_added_repos(&batch, &added);
                if batch.incomplete {
                    progress.stale_after = Some(to);
                    progress.stale_retry_day = Some(today);
                }
                match scope.commit(store, &batch, &mut progress).await? {
                    Some(stored) => outcome = stored,
                    None => return Ok(RunOutcome::Failed),
                }
            }
            Err(err) if err.cancelled => return Ok(RunOutcome::Cancelled),
            Err(err) => {
                let err = name_days(err, "new repositories, ", from, to);
                warn!(
                    source = "github",
                    kind = err.kind.as_str(),
                    "re-fetch for new repositories failed; the live window is already committed"
                );
                if !is_window_specific(&err) {
                    let err = progress.stop_with(err);
                    let err = progress.with_open_day(err, scope.secrets);
                    return scope.fail(store, &err).await;
                }
                progress.stale_after = Some(to);
                progress.stale_retry_day = Some(today);
                let err = progress.failure.get_or_insert(err).clone();
                let err = progress.with_open_day(err, scope.secrets);
                outcome = scope.record_failure(store, &err, next_slot).await?;
            }
        }
    }
    if outcome != RunOutcome::Failed
        && let Some(err) = progress.failure.clone()
    {
        let err = progress.with_open_day(err, scope.secrets);
        // Chunks were stored behind the range that failed: the run is a failure all the same.
        return scope.record_failure(store, &err, next_slot).await;
    }
    Ok(outcome)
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
    config
        .check_accepted_gaps(clock.now_utc())
        .map_err(StoreError::Config)?;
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

    let plan = capture_plan(store, config, source, local_offset, true).await?;
    if plan.holdings.as_ref().is_some_and(Vec::is_empty) {
        return Err(StoreError::Config(format!(
            "no holding uses the price source '{}'; there is nothing to backfill",
            source.as_str()
        )));
    }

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
        run_pages_cache: store.run_pages_cache(),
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
            StoreError::Database(format!(
                "backfill of days {} to {} failed ({}): {safe}",
                format_date(window.from),
                format_date(window.to),
                e.kind.as_str()
            ))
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
            WriteMode::Backfill {
                checkpoint: new_checkpoint.as_ref(),
                span: (window.from, window.to),
            },
            Some(plan),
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
                        Err(StoreError::StaleConfig(msg)) => {
                            in_memory_backoff.remove(&source);
                            warn!(
                                source = source.as_str(),
                                reason = %msg,
                                "source refused; the next pass looks at the configuration again"
                            );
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
            last_error_kind: None,
            last_error: None,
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
    fn a_status_text_fits_and_never_loses_the_number_of_repositories() {
        let day = parse_date("2026-12-21").unwrap();
        // 139 characters is the longest repository GitHub allows, owner included.
        for length in [3, 30, 98, 139] {
            for count in [1, 2, 4, 5, 26, 150] {
                let lacking = Lacking {
                    repos: (0..count).map(|n| format!("{n:0>length$}")).collect(),
                    unnamed: 0,
                };
                for text in [
                    lacking_text(day, &lacking, MAX_ERROR_CHARS),
                    append_open_day(&"e".repeat(400), day, &lacking),
                    append_open_day("short", day, &lacking),
                ] {
                    assert!(text.chars().count() <= MAX_ERROR_CHARS, "{text}");
                    let (read_day, read) = read_lacking(Some(&text)).unwrap();
                    assert_eq!(read_day, day);
                    assert!(!read.repos.is_empty(), "{text}");
                    assert!(read.repos.is_subset(&lacking.repos), "{text}");
                    assert_eq!(read.repos.len() + read.unnamed, count, "{text}");
                    // A new process writes the same number again.
                    let again = lacking_text(day, &read, MAX_ERROR_CHARS);
                    assert_eq!(read_lacking(Some(&again)).unwrap().1, read);
                }
            }
        }
        let unnamed = Lacking {
            repos: BTreeSet::new(),
            unnamed: 2,
        };
        let text = lacking_text(day, &unnamed, MAX_ERROR_CHARS);
        assert_eq!(text, "day 2026-12-21 is uncertified for 2 repositories");
        assert_eq!(read_lacking(Some(&text)), Some((day, unnamed)));
    }

    #[test]
    fn the_repositories_of_every_open_day_are_known_again() {
        let day = |text: &str| parse_date(text).unwrap();
        let set = |names: &[&str]| -> BTreeSet<String> {
            names.iter().map(|name| (*name).to_owned()).collect()
        };
        let lacking = |names: &[&str], unnamed: usize| Lacking {
            repos: set(names),
            unnamed,
        };
        let configured = ["a", "b", "c", "d"]
            .map(|name| (name.to_owned(), OffsetDateTime::UNIX_EPOCH))
            .into();
        let days = ["2026-12-21", "2026-12-22", "2026-12-23"].map(day);
        let known = BTreeMap::from([
            (days[0], set(&["a", "b", "c", "gone"])),
            (days[1], set(&["b", "gone"])),
            (days[2], set(&["d"])),
        ]);
        let text = "HTTP 401; day 2026-12-21 is uncertified for a, and 3 more";
        // 23 December was completed by a backfill in the meantime.
        let open = BTreeSet::from([days[0], days[1]]);
        assert_eq!(
            named_repos(Some(text), &configured, &known, &open),
            BTreeMap::from([
                (days[0], lacking(&["a", "b", "c"], 0)),
                (days[1], lacking(&["b"], 0)),
            ])
        );
        // Another process wrote the status: it is right, not the memory.
        let text = "day 2026-12-21 is uncertified for d, and 1 more";
        assert_eq!(
            named_repos(Some(text), &configured, &known, &open)[&days[0]],
            lacking(&["d"], 1)
        );
        assert_eq!(
            named_repos(Some(text), &configured, &BTreeMap::new(), &BTreeSet::new()),
            BTreeMap::new()
        );

        assert_eq!(
            lacking(&["a", "b"], 2).merged(lacking(&["b", "c"], 0)),
            lacking(&["a", "b", "c"], 1)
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
