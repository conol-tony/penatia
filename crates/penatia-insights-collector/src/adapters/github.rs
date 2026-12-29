//! GitHub activity adapter (Contract §3.3, §6.2, §8.2, §8.3).
//!
//! - Uses one fine-grained read-only token per configured `[[github.owner]]`.
//! - Collects default-branch commits (with additions and deletions), reviews given by
//!   the configured actor, pull-request events, and completed CI workflow runs.
//! - Slices searches and CI runs by UTC day to stay under GitHub's 1,000-result cap.
//! - Distinguishes provider-declared truncation (`incomplete_results: true` or
//!   `total_count > 1000`) from failed HTTP requests (Outcome 4 vs Outcome 2).
//! - Never stores any provider-supplied URL; builds canonical links via `crate::links::event_link`.

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::path::Path;
use std::pin::Pin;

use reqwest::Method;
use serde::Deserialize;
use serde_json::json;
use time::Date;

use crate::adapters::{Adapter, AdapterContext};
use crate::clock::{date_range_inclusive, format_date, format_rfc3339, parse_rfc3339, sub_days};
use crate::config::ResolvedRepo;
use crate::http::send_with_retry;
use crate::links::event_link;
use crate::secrets::read_token_file;
use crate::store::missing_credential_error;
use crate::types::{
    CoverageState, DayOutcome, EventRow, FetchError, FetchWindow, FetchedBatch, ObservationRow,
    PartialReason, SourceId,
};

const GITHUB_API_VERSION: &str = "2022-11-28";
const MAX_SEARCH_ITEMS: u64 = 1000;
const PER_PAGE: usize = 100;

pub struct GitHubAdapter;

#[derive(Debug, Deserialize)]
pub struct CommitListItem {
    pub sha: String,
    #[serde(default)]
    pub stats: Option<CommitStats>,
}

#[derive(Debug, Deserialize)]
pub struct CommitStats {
    #[serde(default)]
    pub additions: u64,
    #[serde(default)]
    pub deletions: u64,
}

#[derive(Debug, Deserialize)]
pub struct SearchIssuesResponse {
    #[serde(default)]
    pub total_count: u64,
    #[serde(default)]
    pub incomplete_results: bool,
    #[serde(default)]
    pub items: Vec<SearchIssueItem>,
}

#[derive(Debug, Deserialize)]
pub struct SearchIssueItem {
    pub number: u64,
    pub node_id: String,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub state: Option<String>,
    pub created_at: String,
    #[serde(default)]
    pub closed_at: Option<String>,
    #[serde(default)]
    pub pull_request: Option<SearchPrMeta>,
    #[serde(default)]
    pub reviewed: Option<bool>,
}

#[derive(Debug, Deserialize)]
pub struct SearchPrMeta {
    #[serde(default)]
    pub merged_at: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct PullRequestDetail {
    pub number: u64,
    pub node_id: String,
    #[serde(default)]
    pub title: Option<String>,
    pub state: String,
    pub created_at: String,
    #[serde(default)]
    pub merged_at: Option<String>,
    #[serde(default)]
    pub closed_at: Option<String>,
    #[serde(default)]
    pub reviewed: Option<bool>,
}

#[derive(Debug, Deserialize)]
pub struct WorkflowRunsResponse {
    #[serde(default)]
    pub total_count: u64,
    #[serde(default)]
    pub incomplete_results: bool,
    #[serde(default)]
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
    #[serde(default)]
    pub created_at: Option<String>,
}

/// Convert a parsed PR search/detail record into an `EventRow` with canonical link.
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
) -> Result<EventRow, FetchError> {
    let opened_at = parse_rfc3339(opened_at_str)
        .map_err(|e| FetchError::parse(format!("invalid PR created_at: {e}")))?;
    let merged_norm = merged_at_str
        .map(parse_rfc3339)
        .transpose()
        .map_err(|e| FetchError::parse(format!("invalid PR merged_at: {e}")))?
        .map(format_rfc3339);
    let closed_norm = closed_at_str
        .map(parse_rfc3339)
        .transpose()
        .map_err(|e| FetchError::parse(format!("invalid PR closed_at: {e}")))?
        .map(format_rfc3339);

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
        title,
        url,
        attrs,
    })
}

/// Convert a parsed workflow run item into an `EventRow` with canonical link.
/// Returns `Ok(None)` if the run has an unsupported/unfinished conclusion.
pub fn build_ci_run_event(
    repo_id: &str,
    run: &WorkflowRunItem,
) -> Result<Option<EventRow>, FetchError> {
    let Some(raw_conclusion) = run.conclusion.as_deref() else {
        return Ok(None);
    };
    let conclusion = match raw_conclusion {
        "success" | "failure" | "timed_out" | "cancelled" | "skipped" => raw_conclusion,
        _ => return Ok(None),
    };
    let finished_str = run
        .updated_at
        .as_deref()
        .or(run.created_at.as_deref())
        .ok_or_else(|| FetchError::parse("workflow run missing updated_at/created_at"))?;
    let finished_at = parse_rfc3339(finished_str)
        .map_err(|e| FetchError::parse(format!("invalid workflow run timestamp: {e}")))?;

    let duration_s: Option<i64> = match run.run_started_at.as_deref() {
        Some(start_str) => {
            let started = parse_rfc3339(start_str)
                .map_err(|e| FetchError::parse(format!("invalid workflow run_started_at: {e}")))?;
            Some((finished_at - started).whole_seconds().max(0))
        }
        None => None,
    };

    let external_id = format!("run:{}", run.id);
    let workflow = run.name.as_deref().unwrap_or("ci").to_owned();
    let title = run.display_title.clone().or_else(|| run.name.clone());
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

fn has_next_link(link_header: Option<&str>) -> bool {
    link_header
        .map(|h| h.contains("rel=\"next\""))
        .unwrap_or(false)
}

async fn github_get(
    ctx: &AdapterContext<'_>,
    url: &str,
    token: &str,
) -> Result<crate::http::HttpTextResponse, FetchError> {
    let secrets = [token];
    send_with_retry(ctx.http, Method::GET, url, ctx.retry, &secrets, |req| {
        req.header("Authorization", format!("Bearer {token}"))
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", GITHUB_API_VERSION)
    })
    .await
}

/// Fetch one repository's slices for a single UTC day.
struct RepoDaySlice {
    commits: u64,
    additions: u64,
    deletions: u64,
    reviews: u64,
    events: Vec<EventRow>,
    incomplete: bool,
}

async fn fetch_repo_day(
    ctx: &AdapterContext<'_>,
    repo: &ResolvedRepo,
    token: &str,
    actor: Option<&str>,
    day: Date,
) -> Result<RepoDaySlice, FetchError> {
    let day_str = format_date(day);
    let base = &ctx.endpoints.github;
    let mut incomplete = false;
    let mut events = Vec::new();

    // 1. Default-branch commits (+ additions/deletions).
    let mut commits = 0u64;
    let mut additions = 0u64;
    let mut deletions = 0u64;
    let mut page = 1usize;
    loop {
        let url = format!(
            "{base}/repos/{}/{}/commits?since={day_str}T00:00:00Z&until={day_str}T23:59:59Z&per_page={PER_PAGE}&page={page}",
            repo.owner, repo.name
        );
        let resp = github_get(ctx, &url, token).await?;
        let items: Vec<CommitListItem> = serde_json::from_str(&resp.body)
            .map_err(|e| FetchError::parse(format!("invalid github commits JSON: {e}")))?;
        let count = items.len();
        for item in &items {
            commits += 1;
            if let Some(stats) = &item.stats {
                additions += stats.additions;
                deletions += stats.deletions;
            } else {
                let detail_url = format!(
                    "{base}/repos/{}/{}/commits/{}",
                    repo.owner, repo.name, item.sha
                );
                let detail_resp = github_get(ctx, &detail_url, token).await?;
                let detail: CommitListItem =
                    serde_json::from_str(&detail_resp.body).map_err(|e| {
                        FetchError::parse(format!("invalid github commit detail JSON: {e}"))
                    })?;
                if let Some(stats) = detail.stats {
                    additions += stats.additions;
                    deletions += stats.deletions;
                }
            }
        }
        if count < PER_PAGE || !has_next_link(resp.link_header.as_deref()) {
            break;
        }
        page += 1;
        if page > 10 {
            incomplete = true;
            break;
        }
    }

    // 2. Pull requests updated/opened/merged on this UTC day (day-sliced search).
    let mut page = 1usize;
    loop {
        let url = format!(
            "{base}/search/issues?q=type:pr+repo:{}+updated:{day_str}..{day_str}&per_page={PER_PAGE}&page={page}",
            repo.id
        );
        let resp = github_get(ctx, &url, token).await?;
        let sr: SearchIssuesResponse = serde_json::from_str(&resp.body)
            .map_err(|e| FetchError::parse(format!("invalid github PR search JSON: {e}")))?;
        if sr.incomplete_results || sr.total_count > MAX_SEARCH_ITEMS {
            incomplete = true;
        }
        let count = sr.items.len();
        for item in &sr.items {
            let merged_at = item
                .pull_request
                .as_ref()
                .and_then(|p| p.merged_at.as_deref());
            let reviewed = item.reviewed.unwrap_or(false);
            let ev = build_pr_event(
                &repo.id,
                &item.node_id,
                item.number,
                item.title.clone(),
                item.state.as_deref().unwrap_or("open"),
                &item.created_at,
                merged_at,
                item.closed_at.as_deref(),
                reviewed,
            )?;
            events.push(ev);
        }
        if count < PER_PAGE || !has_next_link(resp.link_header.as_deref()) || page >= 10 {
            break;
        }
        page += 1;
    }

    // 3. Reviews given by actor on this UTC day (day-sliced search).
    let mut reviews = 0u64;
    if let Some(actor_login) = actor {
        let mut page = 1usize;
        loop {
            let url = format!(
                "{base}/search/issues?q=type:pr+repo:{}+reviewed-by:{actor_login}+updated:{day_str}..{day_str}&per_page={PER_PAGE}&page={page}",
                repo.id
            );
            let resp = github_get(ctx, &url, token).await?;
            let sr: SearchIssuesResponse = serde_json::from_str(&resp.body).map_err(|e| {
                FetchError::parse(format!("invalid github reviews search JSON: {e}"))
            })?;
            if sr.incomplete_results || sr.total_count > MAX_SEARCH_ITEMS {
                incomplete = true;
            }
            let count = sr.items.len();
            reviews += count as u64;
            if count < PER_PAGE || !has_next_link(resp.link_header.as_deref()) || page >= 10 {
                break;
            }
            page += 1;
        }
    }

    // 4. Completed CI workflow runs on this UTC day.
    let mut page = 1usize;
    loop {
        let url = format!(
            "{base}/repos/{}/{}/actions/runs?created={day_str}..{day_str}&status=completed&per_page={PER_PAGE}&page={page}",
            repo.owner, repo.name
        );
        let resp = github_get(ctx, &url, token).await?;
        let wr: WorkflowRunsResponse = serde_json::from_str(&resp.body)
            .map_err(|e| FetchError::parse(format!("invalid github workflow runs JSON: {e}")))?;
        if wr.incomplete_results || wr.total_count > MAX_SEARCH_ITEMS {
            incomplete = true;
        }
        let count = wr.workflow_runs.len();
        for run in &wr.workflow_runs {
            if let Some(ev) = build_ci_run_event(&repo.id, run)? {
                events.push(ev);
            }
        }
        if count < PER_PAGE || !has_next_link(resp.link_header.as_deref()) || page >= 10 {
            break;
        }
        page += 1;
    }

    Ok(RepoDaySlice {
        commits,
        additions,
        deletions,
        reviews,
        events,
        incomplete,
    })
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
            let repos = ctx
                .config
                .resolved_github_repos()
                .map_err(FetchError::parse)?;
            if repos.is_empty() {
                return Err(missing_credential_error(SourceId::Github));
            }

            // Read all owner tokens up front before issuing any network call (§3.3).
            let mut owner_tokens: BTreeMap<String, String> = BTreeMap::new();
            for owner in &ctx.config.github.owners {
                let token = read_token_file(Path::new(&owner.token_file))
                    .map_err(|_| missing_credential_error(SourceId::Github))?;
                owner_tokens.insert(owner.login.clone(), token);
            }

            let actor = ctx.config.github_actor();
            let utc_today = window.now_utc.date();
            let eff_to = window.to.min(utc_today);

            // Include any stale days caused by newly added repositories (oldest first, §3.3).
            let mut days_set: BTreeSet<Date> = BTreeSet::new();
            if !window.is_backfill {
                for d in &ctx.stale_github_days {
                    if *d <= utc_today {
                        days_set.insert(*d);
                    }
                }
            }
            for d in date_range_inclusive(window.from, eff_to) {
                days_set.insert(d);
            }

            let mut batch = FetchedBatch::new();
            let mut seen_pr_keys: BTreeSet<(String, u64)> = BTreeSet::new();

            for day in days_set {
                let is_open_today = day == utc_today;
                let mut day_incomplete = false;
                let mut certified_obs = Vec::new();
                let mut certified_events = Vec::new();

                for repo in &repos {
                    let Some(token) = owner_tokens.get(&repo.owner) else {
                        return Err(missing_credential_error(SourceId::Github));
                    };
                    let slice = fetch_repo_day(ctx, repo, token, actor, day).await?;
                    for ev in &slice.events {
                        if ev.kind == "pull_request"
                            && let Some(num) = ev.attrs.get("number").and_then(|v| v.as_u64())
                        {
                            seen_pr_keys.insert((repo.id.clone(), num));
                        }
                    }

                    if slice.incomplete {
                        day_incomplete = true;
                        // Only emit certified observations/events for non-truncated slices;
                        // here commits/additions/deletions from the commits endpoint are known
                        // unless pagination hit the cap.
                        if slice.commits > 0 || is_open_today {
                            certified_obs.push(ObservationRow {
                                metric: "commits".to_owned(),
                                entity: repo.id.clone(),
                                day,
                                value: slice.commits.to_string(),
                                unit: "count".to_owned(),
                                estimated: false,
                            });
                            certified_obs.push(ObservationRow {
                                metric: "additions".to_owned(),
                                entity: repo.id.clone(),
                                day,
                                value: slice.additions.to_string(),
                                unit: "count".to_owned(),
                                estimated: false,
                            });
                            certified_obs.push(ObservationRow {
                                metric: "deletions".to_owned(),
                                entity: repo.id.clone(),
                                day,
                                value: slice.deletions.to_string(),
                                unit: "count".to_owned(),
                                estimated: false,
                            });
                        }
                        certified_events.extend(slice.events);
                    } else {
                        // Emit explicit zeros on open today (§3.3, §8.3); omit zeros on complete closed days.
                        let push_metric =
                            |out: &mut Vec<ObservationRow>, metric: &str, val: u64| {
                                if val > 0 || is_open_today {
                                    out.push(ObservationRow {
                                        metric: metric.to_owned(),
                                        entity: repo.id.clone(),
                                        day,
                                        value: val.to_string(),
                                        unit: "count".to_owned(),
                                        estimated: false,
                                    });
                                }
                            };
                        push_metric(&mut certified_obs, "commits", slice.commits);
                        push_metric(&mut certified_obs, "additions", slice.additions);
                        push_metric(&mut certified_obs, "deletions", slice.deletions);
                        push_metric(&mut certified_obs, "reviews", slice.reviews);
                        certified_events.extend(slice.events);
                    }
                }

                if day_incomplete {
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

            // Refresh still-open older PRs (§6.2).
            if !window.is_backfill {
                let repo_map: BTreeMap<&str, &ResolvedRepo> =
                    repos.iter().map(|r| (r.id.as_str(), r)).collect();
                for (repo_id, pr_number) in &ctx.open_github_prs {
                    if seen_pr_keys.contains(&(repo_id.clone(), *pr_number)) {
                        continue;
                    }
                    let Some(repo) = repo_map.get(repo_id.as_str()) else {
                        continue;
                    };
                    let Some(token) = owner_tokens.get(&repo.owner) else {
                        continue;
                    };
                    let url = format!(
                        "{}/repos/{}/{}/pulls/{pr_number}",
                        ctx.endpoints.github, repo.owner, repo.name
                    );
                    let resp = github_get(ctx, &url, token).await?;
                    let pr: PullRequestDetail = serde_json::from_str(&resp.body).map_err(|e| {
                        FetchError::parse(format!("invalid github PR detail JSON: {e}"))
                    })?;
                    let ev = build_pr_event(
                        repo_id,
                        &pr.node_id,
                        pr.number,
                        pr.title,
                        &pr.state,
                        &pr.created_at,
                        pr.merged_at.as_deref(),
                        pr.closed_at.as_deref(),
                        pr.reviewed.unwrap_or(false),
                    )?;
                    batch.extra_events.push(ev);
                }
            }

            let cursor_day = batch
                .first_uncertified_day
                .map(|d| sub_days(d, 1))
                .unwrap_or(eff_to);
            batch.next_cursor = Some(json!({ "last_day": format_date(cursor_day) }));
            batch.data_as_of = Some(window.now_utc);
            Ok(batch)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pr_and_run_events_build_canonical_links_and_ignore_provider_urls() {
        let pr = build_pr_event(
            "fixture/penatia",
            "F101",
            101,
            Some("Fixture PR 101".to_owned()),
            "closed",
            "2026-12-27T10:00:00Z",
            Some("2026-12-27T15:00:00Z"),
            Some("2026-12-27T15:00:00Z"),
            true,
        )
        .unwrap();
        assert_eq!(pr.external_id, "pr:F101");
        assert_eq!(
            pr.url.as_deref(),
            Some("https://github.com/fixture/penatia/pull/101")
        );
        assert_eq!(pr.attrs["state"], "merged");

        let run = WorkflowRunItem {
            id: 7300000000,
            run_number: 41000,
            name: Some("web".to_owned()),
            display_title: Some("web".to_owned()),
            conclusion: Some("success".to_owned()),
            run_started_at: Some("2026-12-27T05:56:48Z".to_owned()),
            updated_at: Some("2026-12-27T06:00:00Z".to_owned()),
            created_at: None,
        };
        let ev = build_ci_run_event("fixture/penatia", &run)
            .unwrap()
            .unwrap();
        assert_eq!(ev.external_id, "run:7300000000");
        assert_eq!(
            ev.url.as_deref(),
            Some("https://github.com/fixture/penatia/actions/runs/7300000000")
        );
        assert_eq!(ev.attrs["duration_s"], 192);
        assert_eq!(ev.attrs["run_number"], 41000);
    }
}
