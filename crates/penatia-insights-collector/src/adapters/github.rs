//! GitHub activity adapter (Contract §3.3, §6.2, §8.2, §8.3).
//!
//! - Uses one fine-grained read-only token per configured `[[github.owner]]`.
//! - Uses core REST endpoints (`/commits`, `/pulls`, `/pulls/{n}/reviews`, `/actions/runs`)
//!   rather than the 30 req/min Search API so multi-repo hourly runs never burst search limits.
//! - Follows GitHub's pagination rule for lists without `total_count`: continue only while
//!   `Link: rel="next"` is present (a full last page of 100 without `rel="next"` is complete).
//! - Splits a commit window by UTC day when it reaches the page cap.
//! - Requests workflow runs created up to 35 days (GitHub's longest run) before the window and
//!   assigns them by finish day; halves the `created` range while it exceeds 1,000 results.
//! - Caches immutable per-SHA commit stats across chunks and skips review lookups for PRs
//!   created strictly after the chunk window.
//! - Derives `attrs.reviewed` and daily `reviews` counts from real submitted PR review records
//!   (`/pulls/{n}/reviews`), keyed by review `id` and `submitted_at` UTC day.
//! - Rejects actual mounted secret echoes in persisted fields; omits unmounted token-like
//!   titles with a warning rather than failing ordinary prose titles.
//! - Never stores any provider-supplied URL; builds canonical links via `crate::links::event_link`.

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;

use reqwest::Method;
use serde::Deserialize;
use serde_json::json;
use time::{Date, Duration, OffsetDateTime};
use tracing::warn;

use crate::adapters::{Adapter, AdapterContext, PrReviews};
use crate::clock::{
    date_range_inclusive, format_date, format_rfc3339, parse_rfc3339, start_of_utc_day, sub_days,
};
use crate::config::ResolvedRepo;
use crate::http::{RetryPolicy, send_with_retry};
use crate::links::event_link;
use crate::redact::{reject_credential_echo, sanitize_provider_title};
use crate::secrets::read_token_file;
use crate::store::missing_credential_error;
use crate::types::{
    CoverageState, DayOutcome, EventRow, FetchError, FetchWindow, FetchedBatch, ObservationRow,
    PartialReason, SourceId,
};

const GITHUB_API_VERSION: &str = "2022-11-28";
const MAX_WORKFLOW_ITEMS: u64 = 1000;
const PER_PAGE: usize = 100;
const MAX_PAGES: usize = 10;
/// Pull requests are listed by last update, newest first, so old windows need many pages.
const MAX_PULL_PAGES: usize = 50;
/// GitHub cancels a workflow run after 35 days, so an older run cannot finish in the window.
const MAX_RUN_DAYS: i64 = 35;

pub struct GitHubAdapter;

#[derive(Debug, Deserialize)]
pub struct CommitListItem {
    pub sha: String,
    #[serde(default)]
    pub commit: Option<CommitMetadata>,
    #[serde(default)]
    pub stats: Option<CommitStats>,
}

#[derive(Debug, Deserialize)]
pub struct CommitMetadata {
    #[serde(default)]
    pub author: Option<CommitSignature>,
    #[serde(default)]
    pub committer: Option<CommitSignature>,
}

#[derive(Debug, Deserialize)]
pub struct CommitSignature {
    #[serde(default)]
    pub date: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct CommitStats {
    #[serde(default)]
    pub additions: Option<u64>,
    #[serde(default)]
    pub deletions: Option<u64>,
}

impl CommitStats {
    /// Both numbers, or `None` when GitHub left one out: a missing count is not a zero.
    fn numbers(&self) -> Option<(u64, u64)> {
        Some((self.additions?, self.deletions?))
    }
}

#[derive(Debug, Deserialize)]
pub struct PullRequestItem {
    pub number: u64,
    pub node_id: String,
    #[serde(default)]
    pub title: Option<String>,
    pub state: String,
    pub created_at: String,
    #[serde(default)]
    pub updated_at: Option<String>,
    #[serde(default)]
    pub merged_at: Option<String>,
    #[serde(default)]
    pub closed_at: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct PullRequestReview {
    pub id: u64,
    #[serde(default)]
    pub user: Option<ReviewUser>,
    #[serde(default)]
    pub state: Option<String>,
    #[serde(default)]
    pub submitted_at: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct ReviewUser {
    pub login: String,
}

#[derive(Debug, Deserialize)]
pub struct WorkflowRunsResponse {
    pub total_count: u64,
    #[serde(default)]
    pub incomplete_results: bool,
    pub workflow_runs: Vec<WorkflowRunItem>,
}

#[derive(Debug, Deserialize)]
pub struct WorkflowRunItem {
    pub id: u64,
    pub run_number: u64,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub display_title: Option<String>,
    #[serde(default)]
    pub conclusion: Option<String>,
    #[serde(default)]
    pub run_started_at: Option<String>,
    #[serde(default)]
    pub updated_at: Option<String>,
}

/// Convert a parsed PR record and its verified `reviewed` status into an `EventRow` with canonical link.
#[allow(clippy::too_many_arguments)]
pub fn build_pr_event(
    repo_id: &str,
    node_id: &str,
    number: u64,
    title: Option<String>,
    raw_state: &str,
    opened_at_str: &str,
    merged_at_str: Option<&str>,
    closed_at_str: Option<&str>,
    reviewed: bool,
    now_utc: OffsetDateTime,
    secrets: &[&str],
) -> Result<EventRow, FetchError> {
    reject_credential_echo(node_id, secrets, "github PR node_id")?;
    let clean_title = sanitize_provider_title(title, secrets, "github PR title")?;
    let opened_at = parse_rfc3339(opened_at_str)
        .map_err(|_| FetchError::parse("invalid github PR created_at timestamp"))?;
    if opened_at > now_utc {
        return Err(FetchError::parse(
            "github PR created_at timestamp is in the future",
        ));
    }
    let merged_dt = merged_at_str
        .map(parse_rfc3339)
        .transpose()
        .map_err(|_| FetchError::parse("invalid github PR merged_at timestamp"))?;
    if merged_dt.is_some_and(|dt| dt > now_utc) {
        return Err(FetchError::parse(
            "github PR merged_at timestamp is in the future",
        ));
    }
    let closed_dt = closed_at_str
        .map(parse_rfc3339)
        .transpose()
        .map_err(|_| FetchError::parse("invalid github PR closed_at timestamp"))?;
    if closed_dt.is_some_and(|dt| dt > now_utc) {
        return Err(FetchError::parse(
            "github PR closed_at timestamp is in the future",
        ));
    }

    let merged_norm = merged_dt.map(format_rfc3339);
    let closed_norm = closed_dt.map(format_rfc3339);

    let state = if merged_norm.is_some() {
        "merged"
    } else if raw_state.eq_ignore_ascii_case("closed") {
        "closed"
    } else {
        "open"
    };

    let external_id = format!("pr:{node_id}");
    let attrs = json!({
        "number": number,
        "state": state,
        "opened_at": format_rfc3339(opened_at),
        "merged_at": merged_norm,
        "closed_at": closed_norm,
        "reviewed": reviewed,
    });
    let url = event_link("github", repo_id, "pull_request", &external_id, &attrs);

    Ok(EventRow {
        external_id,
        kind: "pull_request".to_owned(),
        entity: repo_id.to_owned(),
        occurred_at: opened_at,
        title: clean_title,
        url,
        attrs,
    })
}

/// Convert a parsed workflow run item into an `EventRow` with canonical link.
///
/// Requires explicit `updated_at` (never substitutes `created_at`), rejects future timestamps,
/// and logs a warning when dropping an unsupported conclusion.
pub fn build_ci_run_event(
    repo_id: &str,
    run: &WorkflowRunItem,
    now_utc: OffsetDateTime,
    secrets: &[&str],
) -> Result<Option<EventRow>, FetchError> {
    let Some(raw_conclusion) = run.conclusion.as_deref() else {
        return Ok(None);
    };
    let conclusion = match raw_conclusion {
        "success" | "failure" | "timed_out" | "cancelled" | "skipped" => raw_conclusion,
        // The value itself is provider text and stays out of the log.
        _ => {
            warn!(
                repo = repo_id,
                run_id = run.id,
                "dropping GitHub workflow run with unsupported conclusion"
            );
            return Ok(None);
        }
    };
    let finished_str = run
        .updated_at
        .as_deref()
        .ok_or_else(|| FetchError::parse("github workflow run missing updated_at"))?;
    let finished_at = parse_rfc3339(finished_str)
        .map_err(|_| FetchError::parse("invalid github workflow run updated_at timestamp"))?;
    if finished_at > now_utc {
        return Err(FetchError::parse(
            "github workflow run updated_at timestamp is in the future",
        ));
    }

    let duration_s: Option<i64> = match run.run_started_at.as_deref() {
        Some(start_str) => {
            let started = parse_rfc3339(start_str)
                .map_err(|_| FetchError::parse("invalid github workflow run_started_at"))?;
            Some((finished_at - started).whole_seconds().max(0))
        }
        None => None,
    };

    let workflow = run.name.as_deref().unwrap_or("ci").to_owned();
    reject_credential_echo(&workflow, secrets, "github workflow name")?;
    let raw_title = run.display_title.clone().or_else(|| run.name.clone());
    let title = sanitize_provider_title(raw_title, secrets, "github workflow title")?;

    let external_id = format!("run:{}", run.id);
    let attrs = json!({
        "workflow": workflow,
        "run_number": run.run_number,
        "conclusion": conclusion,
        "duration_s": duration_s,
    });
    let url = event_link("github", repo_id, "ci_run", &external_id, &attrs);

    Ok(Some(EventRow {
        external_id,
        kind: "ci_run".to_owned(),
        entity: repo_id.to_owned(),
        occurred_at: finished_at,
        title,
        url,
        attrs,
    }))
}

/// Split at `separator` outside of `<...>` and quoted strings.
fn split_unquoted(text: &str, separator: char) -> Vec<&str> {
    let mut parts = Vec::new();
    let (mut start, mut closing, mut escaped) = (0, None, false);
    for (at, c) in text.char_indices() {
        match closing {
            _ if escaped => escaped = false,
            Some('"') if c == '\\' => escaped = true,
            Some(end) if c == end => closing = None,
            Some(_) => {}
            None if c == '<' => closing = Some('>'),
            // A single quote is a delimiter only where a value starts.
            None if c == '"' || (c == '\'' && text[..at].trim_end().ends_with('=')) => {
                closing = Some(c);
            }
            None if c == separator => {
                parts.push(&text[start..at]);
                start = at + c.len_utf8();
            }
            None => {}
        }
    }
    parts.push(&text[start..]);
    parts
}

/// Whether a `Link` header (RFC 8288) names a next page. The link's URL is never used.
fn has_next_link(link_header: Option<&str>) -> bool {
    split_unquoted(link_header.unwrap_or_default(), ',')
        .into_iter()
        .any(|link| {
            // Only the first `rel` of a link counts.
            split_unquoted(link, ';')
                .into_iter()
                .skip(1)
                .filter_map(|param| param.split_once('='))
                .find(|(name, _)| name.trim().eq_ignore_ascii_case("rel"))
                .is_some_and(|(_, value)| {
                    value
                        .trim()
                        .trim_matches(['"', '\''])
                        .split_whitespace()
                        .any(|relation| relation.eq_ignore_ascii_case("next"))
                })
        })
}

async fn github_get(
    ctx: &AdapterContext<'_>,
    url: &str,
    endpoint_label: &str,
    token: &str,
) -> Result<crate::http::HttpTextResponse, FetchError> {
    github_get_if_changed(ctx, url, endpoint_label, token, None).await
}

/// Like [`github_get`]; with `etag` GitHub may answer 304 without a body.
async fn github_get_if_changed(
    ctx: &AdapterContext<'_>,
    url: &str,
    endpoint_label: &str,
    token: &str,
    etag: Option<&str>,
) -> Result<crate::http::HttpTextResponse, FetchError> {
    let secrets = ctx.secret_refs(&[token]);
    send_with_retry(
        ctx.http,
        Method::GET,
        url,
        endpoint_label,
        RetryPolicy {
            forbidden_can_be_rate_limit: true,
            ..ctx.retry
        },
        &secrets,
        ctx.endpoints.loopback_only,
        &ctx.cancel,
        |_attempt, req| {
            let req = match etag {
                Some(etag) => req.header("If-None-Match", etag),
                None => req,
            };
            Ok(req
                .header("Authorization", format!("Bearer {token}"))
                .header("Accept", "application/vnd.github+json")
                .header("X-GitHub-Api-Version", GITHUB_API_VERSION))
        },
    )
    .await
}

/// Independent slice state for a single `(day, repo)` pair.
#[derive(Debug, Default)]
struct RepoDayState {
    commits: u64,
    additions: u64,
    deletions: u64,
    reviews: u64,
    pr_events: Vec<EventRow>,
    ci_events: Vec<EventRow>,
    commits_certified: bool,
    stats_certified: bool,
    prs_certified: bool,
    reviews_certified: bool,
    ci_certified: bool,
}

impl RepoDayState {
    fn new_certified() -> Self {
        Self {
            commits_certified: true,
            stats_certified: true,
            prs_certified: true,
            reviews_certified: true,
            ci_certified: true,
            ..Self::default()
        }
    }

    fn all_certified(&self) -> bool {
        self.commits_certified
            && self.stats_certified
            && self.prs_certified
            && self.reviews_certified
            && self.ci_certified
    }
}

/// Committer date of a listed commit (author date when there is none).
fn commit_time(item: &CommitListItem) -> Result<OffsetDateTime, FetchError> {
    let text = item
        .commit
        .as_ref()
        .and_then(|c| {
            c.committer
                .as_ref()
                .and_then(|s| s.date.as_deref())
                .or_else(|| c.author.as_ref().and_then(|s| s.date.as_deref()))
        })
        .ok_or_else(|| FetchError::parse("github commit item missing commit date"))?;
    parse_rfc3339(text).map_err(|_| FetchError::parse("invalid github commit timestamp"))
}

/// Fetch commit list for `[from_day, to_day]`.
///
/// Follows GitHub's pagination rule: stop when `Link: rel="next"` is absent (even on a full
/// page of 100!). Returns `(items, hit_page_cap)`.
#[allow(clippy::too_many_arguments)]
async fn fetch_commits_range(
    ctx: &AdapterContext<'_>,
    base: &str,
    repo: &ResolvedRepo,
    token: &str,
    from_day: Date,
    to_day: Date,
    now_utc: OffsetDateTime,
) -> Result<(Vec<(Date, String, Option<(u64, u64)>)>, bool), FetchError> {
    let from_str = format_date(from_day);
    let to_str = format_date(to_day);
    let mut page = 1usize;
    let mut hit_cap = false;
    let mut out = Vec::new();
    let mut seen_shas: BTreeSet<String> = BTreeSet::new();

    loop {
        let url = format!(
            "{base}/repos/{}/{}/commits?since={from_str}T00:00:00Z&until={to_str}T23:59:59Z&per_page={PER_PAGE}&page={page}",
            repo.owner, repo.name
        );
        let resp = github_get(ctx, &url, "github/commits", token).await?;
        let items: Vec<CommitListItem> = serde_json::from_str(&resp.body)
            .map_err(|_| FetchError::parse("invalid github commits JSON"))?;
        for item in items {
            if !seen_shas.insert(item.sha.clone()) {
                continue;
            }
            let dt = commit_time(&item)?;
            if dt > now_utc {
                return Err(FetchError::parse(
                    "github commit timestamp is in the future",
                ));
            }
            let day = dt.date();
            if day >= from_day && day <= to_day {
                let stats = item.stats.as_ref().and_then(CommitStats::numbers);
                out.push((day, item.sha, stats));
            }
        }
        let has_next = has_next_link(resp.link_header.as_deref());
        if !has_next {
            break;
        }
        if page >= MAX_PAGES {
            hit_cap = true;
            break;
        }
        page += 1;
    }

    Ok((out, hit_cap))
}

/// Resolve commit stats `(additions, deletions)`, consulting `ctx.commit_stats_cache` first
/// and falling back to `GET /repos/{owner}/{repo}/commits/{sha}`.
async fn resolve_commit_stats(
    ctx: &AdapterContext<'_>,
    base: &str,
    repo: &ResolvedRepo,
    token: &str,
    sha: &str,
    inline: Option<(u64, u64)>,
) -> Result<Option<(u64, u64)>, FetchError> {
    if let Some(s) = inline {
        return Ok(Some(s));
    }
    let cache_key = format!("{}:{sha}", repo.id);
    if let Some(cached) = ctx
        .commit_stats_cache
        .lock()
        .unwrap()
        .get(&cache_key)
        .copied()
    {
        return Ok(Some(cached));
    }
    let detail_url = format!("{base}/repos/{}/{}/commits/{sha}", repo.owner, repo.name);
    let detail_resp = github_get(ctx, &detail_url, "github/commit_detail", token).await?;
    let detail: CommitListItem = serde_json::from_str(&detail_resp.body)
        .map_err(|_| FetchError::parse("invalid github commit detail JSON"))?;
    let stats = detail.stats.as_ref().and_then(CommitStats::numbers);
    if let Some(numbers) = stats {
        ctx.commit_stats_cache
            .lock()
            .unwrap()
            .insert(cache_key, numbers);
    }
    Ok(stats)
}

/// One page of a workflow-run list with what is needed to ask whether it changed.
#[derive(Debug)]
pub struct CachedRunPage {
    etag: String,
    has_next: bool,
    answer: WorkflowRunsResponse,
}

/// Bounds [`crate::adapters::RunPagesCache`]; a page holds at most 100 small entries.
const MAX_CACHED_RUN_PAGES: usize = 500;

/// Get one page of a workflow-run list, or the cached copy when GitHub says it is unchanged.
async fn fetch_run_page(
    ctx: &AdapterContext<'_>,
    url: String,
    token: &str,
) -> Result<Arc<CachedRunPage>, FetchError> {
    let cached = ctx.run_pages_cache.lock().unwrap().get(&url).cloned();
    let etag = cached.as_ref().map(|page| page.etag.as_str());
    let resp = github_get_if_changed(ctx, &url, "github/actions_runs", token, etag).await?;
    if resp.status == 304
        && let Some(page) = cached
    {
        return Ok(page);
    }
    let page = Arc::new(CachedRunPage {
        etag: resp.etag.unwrap_or_default(),
        has_next: has_next_link(resp.link_header.as_deref()),
        answer: serde_json::from_str(&resp.body)
            .map_err(|_| FetchError::parse("invalid github workflow runs JSON"))?,
    });
    let mut cache = ctx.run_pages_cache.lock().unwrap();
    if page.etag.is_empty() {
        cache.remove(&url);
    } else {
        // The dates in the URL change every day, so old entries are never used again.
        if cache.len() >= MAX_CACHED_RUN_PAGES {
            cache.clear();
        }
        cache.insert(url, page.clone());
    }
    Ok(page)
}

/// Fetch completed workflow runs created in `[created_from, created_to]` (whole seconds).
///
/// Returns `(events, truncated)`. The list is whole only when it names as many different runs as
/// GitHub advertises: pages can overlap when runs finish in between, and a repeated run then
/// stands where another one is missing.
#[allow(clippy::too_many_arguments)]
async fn fetch_ci_runs_range(
    ctx: &AdapterContext<'_>,
    base: &str,
    repo: &ResolvedRepo,
    token: &str,
    created_from: OffsetDateTime,
    created_to: OffsetDateTime,
    now_utc: OffsetDateTime,
    secrets: &[&str],
) -> Result<(Vec<EventRow>, bool), FetchError> {
    let whole_days = created_from == start_of_utc_day(created_from.date())
        && created_to.date() != (created_to + Duration::seconds(1)).date();
    let (from_str, to_str) = if whole_days {
        (
            format_date(created_from.date()),
            format_date(created_to.date()),
        )
    } else {
        (format_rfc3339(created_from), format_rfc3339(created_to))
    };
    let mut truncated = false;
    let mut advertised_total: Option<u64> = None;
    let mut seen_run_ids: BTreeSet<u64> = BTreeSet::new();
    let mut events = Vec::new();
    let mut page = 1usize;

    loop {
        let url = format!(
            "{base}/repos/{}/{}/actions/runs?created={from_str}..{to_str}&status=completed&per_page={PER_PAGE}&page={page}",
            repo.owner, repo.name
        );
        let run_page = fetch_run_page(ctx, url, token).await?;
        let wr = &run_page.answer;
        if wr.incomplete_results || wr.total_count > MAX_WORKFLOW_ITEMS {
            truncated = true;
            // Stop at once when >1,000 so that the caller can ask for smaller ranges.
            break;
        }
        advertised_total = Some(advertised_total.map_or(wr.total_count, |p| p.max(wr.total_count)));

        for run in &wr.workflow_runs {
            if !seen_run_ids.insert(run.id) {
                continue;
            }
            if let Some(ev) = build_ci_run_event(&repo.id, run, now_utc, secrets)? {
                events.push(ev);
            }
        }

        if !run_page.has_next {
            break;
        }
        if page >= MAX_PAGES {
            truncated = true;
            break;
        }
        page += 1;
    }

    if let Some(tot) = advertised_total
        && (seen_run_ids.len() as u64) < tot
    {
        truncated = true;
    }

    Ok((events, truncated))
}

/// Fetch the submitted reviews of one pull request, or take them from this run's cache.
///
/// Follows GitHub's pagination rule: stop when `Link: rel="next"` is absent. A review that is
/// neither pending nor dated leaves the list incomplete.
async fn fetch_pr_reviews(
    ctx: &AdapterContext<'_>,
    base: &str,
    repo: &ResolvedRepo,
    pr_number: u64,
    token: &str,
    now_utc: OffsetDateTime,
) -> Result<Arc<PrReviews>, FetchError> {
    let cache_key = (repo.id.clone(), pr_number);
    if let Some(cached) = ctx.pr_reviews_cache.lock().unwrap().get(&cache_key) {
        return Ok(cached.clone());
    }
    let mut result = PrReviews {
        submitted: Vec::new(),
        complete: true,
    };
    let mut seen_ids: BTreeSet<u64> = BTreeSet::new();
    let mut page = 1usize;
    loop {
        let url = format!(
            "{base}/repos/{}/{}/pulls/{pr_number}/reviews?per_page={PER_PAGE}&page={page}",
            repo.owner, repo.name
        );
        let resp = github_get(ctx, &url, "github/pull_reviews", token).await?;
        let reviews: Vec<PullRequestReview> = serde_json::from_str(&resp.body)
            .map_err(|_| FetchError::parse("invalid github PR reviews JSON"))?;

        for rev in reviews {
            if rev
                .state
                .as_deref()
                .is_some_and(|s| s.eq_ignore_ascii_case("PENDING"))
            {
                continue;
            }
            let Some(sub_str) = rev.submitted_at.as_deref() else {
                result.complete = false;
                continue;
            };
            let submitted_at = parse_rfc3339(sub_str)
                .map_err(|_| FetchError::parse("invalid github review submitted_at timestamp"))?;
            if submitted_at > now_utc {
                return Err(FetchError::parse(
                    "github review submitted_at timestamp is in the future",
                ));
            }
            if seen_ids.insert(rev.id) {
                result
                    .submitted
                    .push((rev.id, rev.user.map(|u| u.login), submitted_at));
            }
        }

        if !has_next_link(resp.link_header.as_deref()) {
            break;
        }
        if page >= MAX_PAGES {
            result.complete = false;
            break;
        }
        page += 1;
    }

    let result = Arc::new(result);
    ctx.pr_reviews_cache
        .lock()
        .unwrap()
        .insert(cache_key, result.clone());
    Ok(result)
}

/// Count the actor's reviews of one pull request by submission day. When the list is incomplete,
/// no day since the pull request was opened has a certain count.
fn count_reviews(
    reviews: &PrReviews,
    actor: Option<&str>,
    opened_on: Date,
    repo_days: &mut BTreeMap<Date, RepoDayState>,
) {
    if !reviews.complete {
        for (_, st) in repo_days.range_mut(opened_on..) {
            st.reviews_certified = false;
        }
    }
    let Some(actor) = actor else {
        return;
    };
    for (_, login, submitted_at) in &reviews.submitted {
        if login
            .as_deref()
            .is_some_and(|l| l.eq_ignore_ascii_case(actor))
            && let Some(st) = repo_days.get_mut(&submitted_at.date())
        {
            st.reviews += 1;
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn fetch_repo_window(
    ctx: &AdapterContext<'_>,
    base: &str,
    repo: &ResolvedRepo,
    token: &str,
    actor: Option<&str>,
    days: &[Date],
    now_utc: OffsetDateTime,
    open_prs_for_repo: &[u64],
    extra_events: &mut Vec<EventRow>,
) -> Result<BTreeMap<Date, RepoDayState>, FetchError> {
    let mut repo_days: BTreeMap<Date, RepoDayState> = days
        .iter()
        .copied()
        .map(|d| (d, RepoDayState::new_certified()))
        .collect();
    let Some(&window_from) = days.first() else {
        return Ok(repo_days);
    };
    let Some(&window_to) = days.last() else {
        return Ok(repo_days);
    };
    let window_start_ts = start_of_utc_day(window_from);
    let secrets = ctx.secret_refs(&[token]);

    // 1. Default-branch commits over the window; if the chunk hits MAX_PAGES with rel="next"
    //    and spans multiple days, split day-by-day (Fable R2-1 item 3).
    let (chunk_commits, chunk_commits_capped) =
        fetch_commits_range(ctx, base, repo, token, window_from, window_to, now_utc).await?;

    if chunk_commits_capped && days.len() > 1 {
        for &day in days {
            let (day_commits, day_capped) =
                fetch_commits_range(ctx, base, repo, token, day, day, now_utc).await?;
            if day_capped {
                if let Some(st) = repo_days.get_mut(&day) {
                    st.commits_certified = false;
                    st.stats_certified = false;
                }
            } else {
                for (c_day, sha, stats_opt) in day_commits {
                    if let Some(st) = repo_days.get_mut(&c_day) {
                        st.commits += 1;
                        if let Some((add, del)) =
                            resolve_commit_stats(ctx, base, repo, token, &sha, stats_opt).await?
                        {
                            st.additions += add;
                            st.deletions += del;
                        } else {
                            st.stats_certified = false;
                        }
                    }
                }
            }
        }
    } else if chunk_commits_capped {
        for st in repo_days.values_mut() {
            st.commits_certified = false;
            st.stats_certified = false;
        }
    } else {
        for (day, sha, stats_opt) in chunk_commits {
            if let Some(st) = repo_days.get_mut(&day) {
                st.commits += 1;
                if let Some((add, del)) =
                    resolve_commit_stats(ctx, base, repo, token, &sha, stats_opt).await?
                {
                    st.additions += add;
                    st.deletions += del;
                } else {
                    st.stats_certified = false;
                }
            }
        }
    }

    // 2. Pull requests & real reviews via core REST `/pulls` + `/pulls/{n}/reviews` (0 Search API calls!).
    let mut seen_pr_numbers: BTreeSet<u64> = BTreeSet::new();
    // Set when the page cap is reached: the list is complete only for later days.
    let mut listed_back_to: Option<Date> = None;
    let mut oldest_listed: Option<Date> = None;
    let mut touched_prs: Vec<PullRequestItem> = Vec::new();
    let mut page = 1usize;

    loop {
        let url = format!(
            "{base}/repos/{}/{}/pulls?state=all&sort=updated&direction=desc&per_page={PER_PAGE}&page={page}",
            repo.owner, repo.name
        );
        let resp = github_get(ctx, &url, "github/pulls", token).await?;
        let items: Vec<PullRequestItem> = serde_json::from_str(&resp.body)
            .map_err(|_| FetchError::parse("invalid github pulls JSON"))?;
        let mut reached_before_window = false;

        for pr in items {
            let upd_str = pr.updated_at.as_deref().unwrap_or(&pr.created_at);
            let updated_at = parse_rfc3339(upd_str)
                .map_err(|_| FetchError::parse("invalid github PR updated_at timestamp"))?;
            if updated_at > now_utc {
                return Err(FetchError::parse(
                    "github PR updated_at timestamp is in the future",
                ));
            }
            oldest_listed = Some(updated_at.date());
            if updated_at < window_start_ts {
                reached_before_window = true;
                continue;
            }
            // Skip PRs opened strictly after this chunk's end date: they cannot have been opened
            // or reviewed inside `[window_from, window_to]` (Fable R2-4).
            let created_dt = parse_rfc3339(&pr.created_at)
                .map_err(|_| FetchError::parse("invalid github PR created_at timestamp"))?;
            if created_dt.date() > window_to {
                continue;
            }
            if seen_pr_numbers.insert(pr.number) {
                touched_prs.push(pr);
            }
        }

        if reached_before_window {
            break;
        }
        let has_next = has_next_link(resp.link_header.as_deref());
        if !has_next {
            break;
        }
        if page >= MAX_PULL_PAGES {
            listed_back_to = Some(oldest_listed.unwrap_or(window_to));
            break;
        }
        page += 1;
    }

    for pr in &touched_prs {
        let reviews = fetch_pr_reviews(ctx, base, repo, pr.number, token, now_utc).await?;
        let ev = build_pr_event(
            &repo.id,
            &pr.node_id,
            pr.number,
            pr.title.clone(),
            &pr.state,
            &pr.created_at,
            pr.merged_at.as_deref(),
            pr.closed_at.as_deref(),
            !reviews.submitted.is_empty(),
            now_utc,
            &secrets,
        )?;
        let opened_day = ev.occurred_at.date();
        count_reviews(&reviews, actor, opened_day, &mut repo_days);
        if let Some(st) = repo_days.get_mut(&opened_day) {
            if reviews.complete {
                st.pr_events.push(ev);
            } else {
                st.prs_certified = false;
            }
        } else if opened_day < window_from && reviews.complete {
            extra_events.push(ev);
        }
    }

    // Refresh previously stored still-open older PRs that were not in the recent pulls listing.
    for &pr_number in open_prs_for_repo {
        if seen_pr_numbers.contains(&pr_number) {
            continue;
        }
        let url = format!(
            "{base}/repos/{}/{}/pulls/{pr_number}",
            repo.owner, repo.name
        );
        let resp = github_get(ctx, &url, "github/pull_detail", token).await?;
        let pr: PullRequestItem = serde_json::from_str(&resp.body)
            .map_err(|_| FetchError::parse("invalid github PR detail JSON"))?;
        let reviews = fetch_pr_reviews(ctx, base, repo, pr.number, token, now_utc).await?;
        let ev = build_pr_event(
            &repo.id,
            &pr.node_id,
            pr.number,
            pr.title,
            &pr.state,
            &pr.created_at,
            pr.merged_at.as_deref(),
            pr.closed_at.as_deref(),
            !reviews.submitted.is_empty(),
            now_utc,
            &secrets,
        )?;
        count_reviews(&reviews, actor, ev.occurred_at.date(), &mut repo_days);
        if reviews.complete {
            extra_events.push(ev);
        }
    }

    if let Some(day) = listed_back_to {
        for (_, st) in repo_days.range_mut(..=day) {
            st.prs_certified = false;
            st.reviews_certified = false;
        }
    }

    // 3. Completed workflow runs, assigned by the day they finished. The list can only be sliced
    //    by creation time, so it starts one maximal run duration before the window. The runs
    //    created before the window are a list of their own, which rarely changes.
    let window_start = start_of_utc_day(window_from);
    let mut ranges = vec![
        (
            window_start,
            start_of_utc_day(window_to) + Duration::DAY - Duration::seconds(1),
        ),
        (
            start_of_utc_day(sub_days(window_from, MAX_RUN_DAYS)),
            window_start - Duration::seconds(1),
        ),
    ];
    let mut seen_runs: BTreeSet<String> = BTreeSet::new();
    while let Some((from, to)) = ranges.pop() {
        let (events, truncated) =
            fetch_ci_runs_range(ctx, base, repo, token, from, to, now_utc, &secrets).await?;
        if !truncated {
            for ev in events {
                if let Some(st) = repo_days.get_mut(&ev.occurred_at.date())
                    && seen_runs.insert(ev.external_id.clone())
                {
                    st.ci_events.push(ev);
                }
            }
            continue;
        }
        let days = (to.date() - from.date()).whole_days() + 1;
        let span = to - from + Duration::seconds(1);
        let middle = if days > 1 {
            start_of_utc_day(from.date()) + Duration::days(days / 2)
        } else if span > Duration::HOUR {
            from + Duration::seconds(span.whole_seconds() / 2)
        } else {
            // A run created here may finish on any later day.
            for (_, st) in repo_days.range_mut(from.date()..) {
                st.ci_certified = false;
            }
            continue;
        };
        ranges.push((middle, to));
        ranges.push((from, middle - Duration::seconds(1)));
    }

    Ok(repo_days)
}

impl Adapter for GitHubAdapter {
    fn source(&self) -> SourceId {
        SourceId::Github
    }

    fn fetch<'a>(
        &'a self,
        ctx: &'a AdapterContext<'a>,
        window: FetchWindow,
        _cursor: Option<&'a serde_json::Value>,
    ) -> Pin<Box<dyn Future<Output = Result<FetchedBatch, FetchError>> + Send + 'a>> {
        Box::pin(async move {
            let base = ctx.endpoints.url_for(SourceId::Github)?;
            let all_repos = ctx
                .config
                .resolved_github_repos()
                .map_err(|_| FetchError::parse("invalid GitHub repository configuration"))?;
            if all_repos.is_empty() {
                return Err(FetchError::parse(
                    "github is enabled but has no repositories configured",
                ));
            }

            let is_merge_mode = ctx.github_repo_filter.is_some();
            let repos: Vec<ResolvedRepo> = match ctx.github_repo_filter.as_ref() {
                Some(filter) => all_repos
                    .into_iter()
                    .filter(|r| filter.contains(&r.id))
                    .collect(),
                None => all_repos,
            };
            if repos.is_empty() {
                return Ok(FetchedBatch::new());
            }

            // Read required owner tokens up front before issuing any network call (§3.3).
            let needed_owners: BTreeSet<&str> = repos.iter().map(|r| r.owner.as_str()).collect();
            let mut owner_tokens: BTreeMap<String, String> = BTreeMap::new();
            for owner in &ctx.config.github.owners {
                if needed_owners.contains(owner.login.as_str()) {
                    let token = read_token_file(Path::new(&owner.token_file))
                        .map_err(|_| missing_credential_error(SourceId::Github))?;
                    owner_tokens.insert(owner.login.clone(), token);
                }
            }

            let actor = ctx.config.github_actor();
            if let Some(a) = actor
                && !a.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
            {
                return Err(FetchError::parse("invalid github.actor login"));
            }

            let utc_today = window.now_utc.date();
            let eff_to = window.to.min(utc_today);
            let days = date_range_inclusive(window.from, eff_to);

            // Group open_github_prs by repo id (live full runs only).
            let mut open_prs_by_repo: BTreeMap<&str, Vec<u64>> = BTreeMap::new();
            if !window.is_backfill && !is_merge_mode {
                for (repo_id, num) in &ctx.open_github_prs {
                    open_prs_by_repo
                        .entry(repo_id.as_str())
                        .or_default()
                        .push(*num);
                }
            }

            let mut batch = FetchedBatch::new();
            let mut per_repo_results: Vec<(String, BTreeMap<Date, RepoDayState>)> = Vec::new();

            for repo in &repos {
                let Some(token) = owner_tokens.get(&repo.owner) else {
                    return Err(missing_credential_error(SourceId::Github));
                };
                let open_prs = open_prs_by_repo
                    .get(repo.id.as_str())
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                let map = fetch_repo_window(
                    ctx,
                    base,
                    repo,
                    token,
                    actor,
                    &days,
                    window.now_utc,
                    open_prs,
                    &mut batch.extra_events,
                )
                .await?;
                per_repo_results.push((repo.id.clone(), map));
            }

            let merge_entities: Vec<String> = repos.iter().map(|r| r.id.clone()).collect();

            for day in days {
                let is_open_today = day == utc_today;
                let mut day_incomplete = false;
                let mut certified_obs = Vec::new();
                let mut certified_events = Vec::new();

                for (repo_id, day_map) in &per_repo_results {
                    let answer = day_map.get(&day);
                    if !answer.is_some_and(|st| st.all_certified()) {
                        day_incomplete = true;
                        batch
                            .uncertified_entities
                            .entry(day)
                            .or_default()
                            .insert(repo_id.clone());
                    }
                    let Some(st) = answer else {
                        continue;
                    };

                    let push_metric =
                        |out: &mut Vec<ObservationRow>, metric: &str, val: u64, certified: bool| {
                            if certified && (val > 0 || is_open_today) {
                                out.push(ObservationRow {
                                    metric: metric.to_owned(),
                                    entity: repo_id.clone(),
                                    day,
                                    value: val.to_string(),
                                    unit: "count".to_owned(),
                                    estimated: false,
                                });
                            }
                        };

                    push_metric(
                        &mut certified_obs,
                        "commits",
                        st.commits,
                        st.commits_certified,
                    );
                    push_metric(
                        &mut certified_obs,
                        "additions",
                        st.additions,
                        st.stats_certified,
                    );
                    push_metric(
                        &mut certified_obs,
                        "deletions",
                        st.deletions,
                        st.stats_certified,
                    );
                    push_metric(
                        &mut certified_obs,
                        "reviews",
                        st.reviews,
                        st.reviews_certified,
                    );

                    if st.prs_certified {
                        certified_events.extend(st.pr_events.clone());
                    }
                    if st.ci_certified {
                        certified_events.extend(st.ci_events.clone());
                    }
                }

                if is_merge_mode {
                    if day_incomplete {
                        batch.incomplete = true;
                        if batch.first_uncertified_day.is_none() {
                            batch.first_uncertified_day = Some(day);
                        }
                        batch.days.push((
                            day,
                            DayOutcome::MergeIncompleteEntities {
                                certified_observations: certified_obs,
                                certified_events,
                            },
                        ));
                    } else {
                        batch.days.push((
                            day,
                            DayOutcome::MergeCertifiedEntities {
                                entities: merge_entities.clone(),
                                observations: certified_obs,
                                events: certified_events,
                            },
                        ));
                    }
                } else if day_incomplete {
                    batch.incomplete = true;
                    if batch.first_uncertified_day.is_none() {
                        batch.first_uncertified_day = Some(day);
                    }
                    batch.days.push((
                        day,
                        DayOutcome::Incomplete {
                            certified_observations: certified_obs,
                            certified_events,
                            certified_prices: Vec::new(),
                        },
                    ));
                } else {
                    let coverage = if is_open_today {
                        CoverageState::Partial(PartialReason::Open)
                    } else {
                        CoverageState::Complete
                    };
                    batch.days.push((
                        day,
                        DayOutcome::Certified {
                            coverage,
                            observations: certified_obs,
                            events: certified_events,
                            prices: Vec::new(),
                        },
                    ));
                }
            }

            batch.data_as_of = Some(window.now_utc);
            Ok(batch)
        })
    }
}

/// Check that `body` is a commit list with dated entries (live smoke probe).
pub fn validate_commit_list(body: &str) -> Result<(), FetchError> {
    let items: Vec<CommitListItem> =
        serde_json::from_str(body).map_err(|_| FetchError::parse("invalid github commits JSON"))?;
    for item in &items {
        commit_time(item)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pr_and_run_events_build_canonical_links_allow_ordinary_titles_and_reject_mounted_secret() {
        let now = parse_rfc3339("2026-12-28T01:05:00Z").unwrap();
        let pr = build_pr_event(
            "fixture/penatia",
            "F101",
            101,
            Some("CG-142: Bump sk-learn to 1.5 for ASIA deploy".to_owned()),
            "closed",
            "2026-12-27T10:00:00Z",
            Some("2026-12-27T15:00:00Z"),
            Some("2026-12-27T15:00:00Z"),
            true,
            now,
            &["opaque_secret_xyz"],
        )
        .unwrap();
        assert_eq!(pr.external_id, "pr:F101");
        assert_eq!(
            pr.title.as_deref(),
            Some("CG-142: Bump sk-learn to 1.5 for ASIA deploy")
        );
        assert_eq!(
            pr.url.as_deref(),
            Some("https://github.com/fixture/penatia/pull/101")
        );
        assert_eq!(pr.attrs["state"], "merged");
        assert_eq!(pr.attrs["reviewed"], true);

        // Mounted secret echo in title MUST fail the run.
        assert!(
            build_pr_event(
                "fixture/penatia",
                "F102",
                102,
                Some("leak opaque_secret_xyz".to_owned()),
                "open",
                "2026-12-27T10:00:00Z",
                None,
                None,
                false,
                now,
                &["opaque_secret_xyz"],
            )
            .is_err()
        );

        // Unmounted realistic token pattern in title -> omitted (None), does NOT fail the run.
        let pr_omitted = build_pr_event(
            "fixture/penatia",
            "F104",
            104,
            Some("oops ghp_ABCDEFGHIJKLMNOPQRSTUVWXYZ123456".to_owned()),
            "open",
            "2026-12-27T10:00:00Z",
            None,
            None,
            false,
            now,
            &["opaque_secret_xyz"],
        )
        .unwrap();
        assert!(pr_omitted.title.is_none());

        // Future timestamp rejected.
        assert!(
            build_pr_event(
                "fixture/penatia",
                "F103",
                103,
                None,
                "open",
                "2026-12-29T10:00:00Z",
                None,
                None,
                false,
                now,
                &[],
            )
            .is_err()
        );

        let run = WorkflowRunItem {
            id: 7300000000,
            run_number: 41000,
            name: Some("CG-build".to_owned()),
            display_title: Some("Rotate AKIA key docs".to_owned()),
            conclusion: Some("success".to_owned()),
            run_started_at: Some("2026-12-27T05:56:48Z".to_owned()),
            updated_at: Some("2026-12-27T06:00:00Z".to_owned()),
        };
        let ev = build_ci_run_event("fixture/penatia", &run, now, &["opaque_secret_xyz"])
            .unwrap()
            .unwrap();
        assert_eq!(ev.external_id, "run:7300000000");
        assert_eq!(ev.title.as_deref(), Some("Rotate AKIA key docs"));
        assert_eq!(
            ev.url.as_deref(),
            Some("https://github.com/fixture/penatia/actions/runs/7300000000")
        );
        assert_eq!(ev.attrs["duration_s"], 192);
        assert_eq!(ev.attrs["run_number"], 41000);

        // Missing updated_at is a parse error (never substitutes created_at).
        let no_upd = WorkflowRunItem {
            updated_at: None,
            ..run
        };
        assert!(build_ci_run_event("fixture/penatia", &no_upd, now, &[]).is_err());
    }
}
