//! Pure Activity view calculations, canonical GitHub event link construction,
//! streaks, PR funnel, CI pass rate, and Shipped summary (Contract §2.3 & §3.3).

use std::collections::{HashMap, HashSet};

use serde_json::Value;

use crate::dates::{
    Day, NANOS_PER_MILLI, nanos_to_millis, parse_rfc3339_millis, parse_rfc3339_nanos,
};
use crate::money::{div_round_half_up, ratio_percent};
use crate::status::{CoverageReason, CoverageRow, CoverageState, DayClassification, classify_day};
use crate::types::{
    ActivityDaily, ActivityDayResponse, ActivityRangeInfo, ActivityRepoResponse, ActivityResponse,
    ActivitySummary, CiState, CiSummary, ConfigState, DailyRepoSeries, DayRepoCommits, DaySpan,
    DayState, Envelope, Heatmap, PrFunnelState, PrState, PullRequest, PullRequestFunnel, RepoInfo,
    RepoStats, ReviewsByRepo, Run, RunResult, ShipCounts, ShipDaily, Source, Stat, Status, Streak,
    TodayShipped,
};

/// Canonical GitHub event link constructor (Contract §3.3 "Event links").
///
/// Matches SQL `activity.event_link(source, entity, kind, external_id, attrs)`
/// identically. Returns `None` on any invalid or non-canonical input.
pub fn event_link(
    source: &str,
    entity: &str,
    kind: &str,
    external_id: &str,
    attrs: &Value,
) -> Option<String> {
    if source != "github" {
        return None;
    }
    let (seg1, seg2) = entity.split_once('/')?;
    if seg1.is_empty()
        || seg2.is_empty()
        || seg2.contains('/')
        || seg1 == "."
        || seg1 == ".."
        || seg2 == "."
        || seg2 == ".."
    {
        return None;
    }
    let valid_seg = |s: &str| {
        s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
    };
    if !valid_seg(seg1) || !valid_seg(seg2) {
        return None;
    }

    match kind {
        "pull_request" => {
            let rest = external_id.strip_prefix("pr:")?;
            if rest.is_empty() {
                return None;
            }
            let num_val = attrs.get("number")?;
            let num = num_val.as_u64()?;
            if num == 0 {
                return None;
            }
            // Reject non-integer floats if parsed as f64; as_u64() already guarantees integer >= 0.
            Some(format!("https://github.com/{entity}/pull/{num}"))
        }
        "ci_run" => {
            let id_str = external_id.strip_prefix("run:")?;
            if id_str.is_empty()
                || id_str.starts_with('0')
                || !id_str.bytes().all(|b| b.is_ascii_digit())
            {
                return None;
            }
            Some(format!("https://github.com/{entity}/actions/runs/{id_str}"))
        }
        _ => None,
    }
}

/// Validate a stored URL against the canonical constructor; return `None` on mismatch.
pub fn validated_event_url(
    source: &str,
    entity: &str,
    kind: &str,
    external_id: &str,
    attrs: &Value,
    stored_url: Option<&str>,
) -> Option<String> {
    let expected = event_link(source, entity, kind, external_id, attrs)?;
    if stored_url == Some(expected.as_str()) {
        Some(expected)
    } else {
        None
    }
}

/// Raw repository row from `activity.repo`.
#[derive(Clone, Debug)]
pub struct RepoRow {
    pub id: String,
    pub name: String,
    pub slot: Option<u8>,
    pub hidden: bool,
    pub added_at: i64,
}

/// Raw GitHub observation row.
#[derive(Clone, Debug)]
pub struct GithubObsRow {
    pub metric: String,
    pub entity: String,
    pub day: Day,
    pub value: i64,
}

/// Raw GitHub event row.
#[derive(Clone, Debug)]
pub struct GithubEventRow {
    pub external_id: String,
    pub kind: String,
    pub entity: String,
    pub occurred_at: i64,
    pub title: String,
    pub url: Option<String>,
    pub attrs: Value,
}

/// All GitHub facts needed to compute Activity, ActivityDay, ActivityRepo,
/// Shipped, and Work cost-per-PR.
#[derive(Clone, Debug)]
pub struct GithubFacts {
    /// The instant of the report. A pull request merged or closed after it was
    /// still open.
    pub as_of: i64,
    pub source: Source,
    pub lag_s: i32,
    pub repos: Vec<RepoRow>,
    pub coverage: HashMap<Day, CoverageRow>,
    pub observations: Vec<GithubObsRow>,
    pub events: Vec<GithubEventRow>,
    /// Latest day with `commits > 0` per repo across all stored history.
    pub last_commit_by_repo: HashMap<String, Day>,
}

/// Parsed pull request event.
#[derive(Clone, Debug)]
pub struct ParsedPr {
    pub pr: PullRequest,
    pub opened_at_ms: i64,
    pub merged_at_ms: Option<i64>,
    pub closed_at_ms: Option<i64>,
}

/// Parsed CI run event (skipped runs are excluded at parse time).
#[derive(Clone, Debug)]
pub struct ParsedRun {
    pub run: Run,
    pub day: Day,
    pub run_id_num: u64,
}

/// Compute range bounds for Activity (`7d`, `mtd`, `30d`, `90d`).
pub fn resolve_activity_range(token: &str, today_utc: Day) -> Option<ActivityRangeInfo> {
    let from = match token {
        "7d" => today_utc.sub_days(6),
        "30d" => today_utc.sub_days(29),
        "90d" => today_utc.sub_days(89),
        "mtd" => today_utc.month().first_day(),
        _ => return None,
    };
    let days = today_utc.days_since(from) + 1;
    let previous_to = from.sub_days(1);
    let previous_from = previous_to.sub_days(days - 1);
    Some(ActivityRangeInfo {
        token: token.to_owned(),
        days,
        from,
        to: today_utc,
        previous_from,
        previous_to,
    })
}

/// Build the `repos` list for Activity: pinned visible repos by slot, plus
/// `{ id: "other", name: "Other", slot: None }` when unpinned visible repos exist.
pub fn build_repo_list(repos: &[RepoRow]) -> Vec<RepoInfo> {
    let mut pinned: Vec<&RepoRow> = repos
        .iter()
        .filter(|r| !r.hidden && r.slot.is_some())
        .collect();
    pinned.sort_by_key(|r| (r.slot.unwrap_or(99), r.id.as_str()));
    let mut out: Vec<RepoInfo> = pinned
        .into_iter()
        .map(|r| RepoInfo {
            id: r.id.clone(),
            name: r.name.clone(),
            slot: r.slot,
        })
        .collect();
    if repos.iter().any(|r| !r.hidden && r.slot.is_none()) {
        out.push(RepoInfo {
            id: "other".to_owned(),
            name: "Other".to_owned(),
            slot: None,
        });
    }
    out
}

/// Indexed view over `GithubFacts` for fast pure queries.
pub struct GithubIndex<'a> {
    pub facts: &'a GithubFacts,
    pub today_utc: Day,
    visible_repos: Vec<&'a RepoRow>,
    /// `(metric, entity, day) -> value`
    obs_map: HashMap<(&'a str, &'a str, Day), i64>,
    pub prs: Vec<ParsedPr>,
    pub runs: Vec<ParsedRun>,
}

impl<'a> GithubIndex<'a> {
    /// Validate and index GitHub facts strictly, returning an error if any
    /// stored event `attrs` are malformed (Finding 10).
    pub fn try_new(facts: &'a GithubFacts, today_utc: Day) -> Result<Self, String> {
        let visible_repos: Vec<&RepoRow> = facts.repos.iter().filter(|r| !r.hidden).collect();
        let mut repo_names = HashMap::new();
        for r in &facts.repos {
            repo_names.insert(r.id.as_str(), r.name.as_str());
        }
        let mut obs_map = HashMap::with_capacity(facts.observations.len());
        for o in &facts.observations {
            obs_map.insert((o.metric.as_str(), o.entity.as_str(), o.day), o.value);
        }

        let mut prs = Vec::new();
        let mut runs = Vec::new();
        for ev in &facts.events {
            let repo_name = repo_names
                .get(ev.entity.as_str())
                .copied()
                .unwrap_or(ev.entity.as_str());
            let url = validated_event_url(
                "github",
                &ev.entity,
                &ev.kind,
                &ev.external_id,
                &ev.attrs,
                ev.url.as_deref(),
            );
            match ev.kind.as_str() {
                "pull_request" => {
                    let number = ev
                        .attrs
                        .get("number")
                        .and_then(Value::as_i64)
                        .filter(|&n| n > 0)
                        .ok_or_else(|| {
                            format!("malformed PR number on event {}", ev.external_id)
                        })?;
                    let recorded_state = match ev.attrs.get("state").and_then(Value::as_str) {
                        Some("open") => PrState::Open,
                        Some("merged") => PrState::Merged,
                        Some("closed") => PrState::Closed,
                        _ => {
                            return Err(format!("malformed PR state on event {}", ev.external_id));
                        }
                    };
                    let instant = |field: &str| match ev.attrs.get(field) {
                        None | Some(Value::Null) => Ok(None),
                        Some(v) => v
                            .as_str()
                            .and_then(parse_rfc3339_nanos)
                            .map(Some)
                            .ok_or_else(|| {
                                format!("malformed PR {field} on event {}", ev.external_id)
                            }),
                    };
                    let opened_at_ms = match ev.attrs.get("opened_at") {
                        Some(v) => v.as_str().and_then(parse_rfc3339_millis).ok_or_else(|| {
                            format!("malformed PR opened_at on event {}", ev.external_id)
                        })?,
                        None => ev.occurred_at,
                    };
                    let (merged_at, closed_at) = (instant("merged_at")?, instant("closed_at")?);
                    // Compared as the provider sent it, before anything is cut off.
                    let as_of = i128::from(facts.as_of) * NANOS_PER_MILLI;
                    let known = |nanos: &i128| *nanos <= as_of;
                    let ended_at = match recorded_state {
                        PrState::Open => None,
                        PrState::Merged => merged_at,
                        PrState::Closed => closed_at,
                    };
                    let state = match ended_at {
                        Some(nanos) if !known(&nanos) => PrState::Open,
                        _ => recorded_state,
                    };
                    let known_ms = |at: Option<i128>| at.filter(known).and_then(nanos_to_millis);
                    let merged_at_ms = known_ms(merged_at);
                    let closed_at_ms = known_ms(closed_at);
                    let reviewed = match ev.attrs.get("reviewed") {
                        Some(v) => v.as_bool().ok_or_else(|| {
                            format!("malformed PR reviewed flag on event {}", ev.external_id)
                        })?,
                        None => false,
                    };
                    prs.push(ParsedPr {
                        pr: PullRequest {
                            id: ev.external_id.clone(),
                            repo: ev.entity.clone(),
                            repo_name: repo_name.to_owned(),
                            number,
                            title: ev.title.clone(),
                            state,
                            opened_on: Day::try_from_utc_millis(opened_at_ms)
                                .map_err(|e| e.to_owned())?,
                            merged_on: match merged_at_ms {
                                Some(ms) => {
                                    Some(Day::try_from_utc_millis(ms).map_err(|e| e.to_owned())?)
                                }
                                None => None,
                            },
                            closed_on: match closed_at_ms {
                                Some(ms) => {
                                    Some(Day::try_from_utc_millis(ms).map_err(|e| e.to_owned())?)
                                }
                                None => None,
                            },
                            reviewed,
                            url,
                        },
                        opened_at_ms,
                        merged_at_ms,
                        closed_at_ms,
                    });
                }
                "ci_run" => {
                    let conclusion = ev
                        .attrs
                        .get("conclusion")
                        .and_then(Value::as_str)
                        .ok_or_else(|| {
                            format!("malformed CI conclusion on event {}", ev.external_id)
                        })?;
                    let (result, timed_out) = match conclusion {
                        "success" => (RunResult::Passed, false),
                        "failure" => (RunResult::Failed, false),
                        "timed_out" => (RunResult::Failed, true),
                        "cancelled" => (RunResult::Cancelled, false),
                        "skipped" => continue, // Skipped runs are neither counted nor listed
                        _ => {
                            return Err(format!(
                                "unknown CI conclusion {conclusion:?} on event {}",
                                ev.external_id
                            ));
                        }
                    };
                    let workflow = ev
                        .attrs
                        .get("workflow")
                        .and_then(Value::as_str)
                        .ok_or_else(|| {
                            format!("malformed CI workflow on event {}", ev.external_id)
                        })?
                        .to_owned();
                    let run_number = ev
                        .attrs
                        .get("run_number")
                        .and_then(Value::as_i64)
                        .ok_or_else(|| {
                            format!("malformed CI run_number on event {}", ev.external_id)
                        })?;
                    let duration_s = match ev.attrs.get("duration_s") {
                        None | Some(Value::Null) => None,
                        Some(v) => Some(v.as_i64().ok_or_else(|| {
                            format!("malformed CI duration_s on event {}", ev.external_id)
                        })?),
                    };
                    let run_id_num = ev
                        .external_id
                        .strip_prefix("run:")
                        .and_then(|s| s.parse::<u64>().ok())
                        .ok_or_else(|| format!("malformed CI run id {}", ev.external_id))?;
                    runs.push(ParsedRun {
                        run: Run {
                            id: ev.external_id.clone(),
                            repo: ev.entity.clone(),
                            repo_name: repo_name.to_owned(),
                            workflow,
                            run_number,
                            result,
                            timed_out,
                            duration_s,
                            finished_at: ev.occurred_at,
                            url,
                        },
                        day: Day::try_from_utc_millis(ev.occurred_at).map_err(|e| e.to_owned())?,
                        run_id_num,
                    });
                }
                _ => {}
            }
        }

        // Sort runs newest first, then run id descending (§8.3)
        runs.sort_by(|a, b| {
            b.run
                .finished_at
                .cmp(&a.run.finished_at)
                .then_with(|| b.run_id_num.cmp(&a.run_id_num))
        });

        // Sort PRs newest first (by latest activity timestamp, then number desc)
        prs.sort_by(|a, b| {
            let ta = a.merged_at_ms.or(a.closed_at_ms).unwrap_or(a.opened_at_ms);
            let tb = b.merged_at_ms.or(b.closed_at_ms).unwrap_or(b.opened_at_ms);
            tb.cmp(&ta).then_with(|| b.pr.number.cmp(&a.pr.number))
        });

        Ok(Self {
            facts,
            today_utc,
            visible_repos,
            obs_map,
            prs,
            runs,
        })
    }

    /// Classify a single UTC day for GitHub according to §2.2 + §3.3.
    pub fn classify(&self, day: Day) -> DayClassification {
        let cov = self.facts.coverage.get(&day).copied();
        let mut effective_incomplete = false;
        if let Some(cov_row) = cov {
            // §3.3: a day that HAS a coverage row whose fetched_at is earlier than
            // any visible repo's added_at is treated as incomplete.
            if self
                .visible_repos
                .iter()
                .any(|r| r.added_at > cov_row.fetched_at)
            {
                effective_incomplete = true;
            }
            // §2.2 Totals: on an open today, every visible repo must have explicit
            // observations (including measured zeros) for additive GitHub metrics.
            if !effective_incomplete
                && cov_row.state == CoverageState::Partial(CoverageReason::Open)
                && day == self.today_utc
            {
                for r in &self.visible_repos {
                    for metric in ["commits", "additions", "deletions", "reviews"] {
                        if !self.obs_map.contains_key(&(metric, r.id.as_str(), day)) {
                            effective_incomplete = true;
                            break;
                        }
                    }
                    if effective_incomplete {
                        break;
                    }
                }
            }
        }
        classify_day(
            &self.facts.source,
            self.facts.lag_s,
            self.today_utc,
            day,
            cov,
            false,
            effective_incomplete,
        )
    }

    /// Whether every day in `[from, to]` is covered for Activity counts (rows 5–7).
    pub fn span_covered(&self, from: Day, to: Day) -> bool {
        if self.facts.source.status == Status::NotConfigured {
            return false;
        }
        Day::range_inclusive(from, to)
            .into_iter()
            .all(|d| self.classify(d).counts_for_activity)
    }

    /// Resolve a repo filter (`None`, `Some("other")`, or `Some(repo_id)`) to the
    /// set of visible repository IDs, or `None` if unknown.
    pub fn select_repos(&self, repo_filter: Option<&str>) -> Option<Vec<&'a RepoRow>> {
        match repo_filter {
            None => Some(self.visible_repos.clone()),
            Some("other") => {
                let others: Vec<&RepoRow> = self
                    .visible_repos
                    .iter()
                    .copied()
                    .filter(|r| r.slot.is_none())
                    .collect();
                if others.is_empty() {
                    None
                } else {
                    Some(others)
                }
            }
            Some(id) => {
                let found: Vec<&RepoRow> = self
                    .visible_repos
                    .iter()
                    .copied()
                    .filter(|r| r.id == id)
                    .collect();
                if found.is_empty() { None } else { Some(found) }
            }
        }
    }

    /// Additive observation value for `(metric, repos, day)`.
    /// Returns `None` when not known (missing or no stored row on non-complete day).
    /// A sum that does not fit is an error, never an unknown value.
    pub fn day_metric(
        &self,
        metric: &str,
        repos: &[&RepoRow],
        day: Day,
    ) -> Result<Option<i64>, ActivityError> {
        let cls = self.classify(day);
        if !cls.include_stored_value {
            return Ok(None);
        }
        let mut sum = 0_i64;
        let mut any_stored = false;
        for r in repos {
            if let Some(&v) = self.obs_map.get(&(metric, r.id.as_str(), day)) {
                sum = sum.checked_add(v).ok_or(ActivityError::Overflow)?;
                any_stored = true;
            }
        }
        Ok((any_stored || cls.absent_is_zero).then_some(sum))
    }

    /// Sum of `metric` over `days`. Callers check first that the days are covered.
    fn span_metric(
        &self,
        metric: &str,
        repos: &[&RepoRow],
        days: &[Day],
    ) -> Result<i64, ActivityError> {
        days.iter().try_fold(0_i64, |sum, &d| {
            let value = self.day_metric(metric, repos, d)?.unwrap_or(0);
            sum.checked_add(value).ok_or(ActivityError::Overflow)
        })
    }

    /// Count of PRs merged in `[from, to]` for `repo_ids`.
    pub fn merged_prs_in_span(&self, repo_ids: &HashSet<&str>, from: Day, to: Day) -> i64 {
        self.prs
            .iter()
            .filter(|p| {
                repo_ids.contains(p.pr.repo.as_str())
                    && p.pr.merged_on.is_some_and(|d| d >= from && d <= to)
            })
            .count() as i64
    }

    /// Count of (passed, failed) CI runs on `day` for `repo_ids`.
    pub fn day_ci_counts(&self, repo_ids: &HashSet<&str>, day: Day) -> (i64, i64) {
        let mut passed = 0_i64;
        let mut failed = 0_i64;
        for r in &self.runs {
            if r.day == day && repo_ids.contains(r.run.repo.as_str()) {
                match r.run.result {
                    RunResult::Passed => passed += 1,
                    RunResult::Failed => failed += 1,
                    RunResult::Cancelled => {}
                }
            }
        }
        (passed, failed)
    }

    /// Count of merged PRs in current UTC month (used by Work `cost_per_merged_pr`).
    pub fn month_merged_prs_if_covered(&self) -> Option<i64> {
        let from = self.today_utc.month().first_day();
        if !self.span_covered(from, self.today_utc) {
            return None;
        }
        let repo_ids: HashSet<&str> = self.visible_repos.iter().map(|r| r.id.as_str()).collect();
        Some(self.merged_prs_in_span(&repo_ids, from, self.today_utc))
    }

    /// Build `TodayShipped` block for `GET /today`.
    pub fn build_shipped(&self) -> Result<TodayShipped, ActivityError> {
        if self.facts.source.status == Status::NotConfigured {
            return Ok(TodayShipped {
                state: ConfigState::NotConfigured,
                through: None,
                yesterday: None,
                last7: None,
                daily: Vec::new(),
            });
        }
        let repo_ids: HashSet<&str> = self.visible_repos.iter().map(|r| r.id.as_str()).collect();
        let yesterday_day = self.today_utc.sub_days(1);
        let last7_from = self.today_utc.sub_days(6);

        let build_counts = |from: Day, to: Day| -> Result<Option<ShipCounts>, ActivityError> {
            if !self.span_covered(from, to) {
                return Ok(None);
            }
            let days = Day::range_inclusive(from, to);
            let commits = self.span_metric("commits", &self.visible_repos, &days)?;
            let reviews = self.span_metric("reviews", &self.visible_repos, &days)?;
            let mut passed = 0_i64;
            let mut failed = 0_i64;
            for d in &days {
                let (p, f) = self.day_ci_counts(&repo_ids, *d);
                passed += p;
                failed += f;
            }
            let prs_merged = self.merged_prs_in_span(&repo_ids, from, to);
            let ci_pass_rate = pass_rate(passed, failed)?;
            Ok(Some(ShipCounts {
                commits,
                prs_merged,
                reviews,
                ci_pass_rate,
                failed_runs: failed,
            }))
        };

        let daily = Day::range_inclusive(last7_from, self.today_utc)
            .into_iter()
            .map(|day| {
                let cls = self.classify(day);
                Ok(ShipDaily {
                    day,
                    commits: self.day_metric("commits", &self.visible_repos, day)?,
                    state: cls.state,
                })
            })
            .collect::<Result<_, ActivityError>>()?;

        Ok(TodayShipped {
            state: ConfigState::Ok,
            through: self.facts.source.data_as_of,
            yesterday: build_counts(yesterday_day, yesterday_day)?,
            last7: build_counts(last7_from, self.today_utc)?,
            daily,
        })
    }

    /// Build `ActivityResponse` for `GET /activity`.
    pub fn build_activity(
        &self,
        envelope: Envelope,
        range_token: &str,
        repo_filter: Option<&str>,
    ) -> Result<ActivityResponse, ActivityError> {
        let range = resolve_activity_range(range_token, self.today_utc)
            .ok_or(ActivityError::InvalidRange)?;
        let repos_list = build_repo_list(&self.facts.repos);

        if self.facts.source.status == Status::NotConfigured {
            return Ok(ActivityResponse {
                envelope,
                state: ConfigState::NotConfigured,
                range: None,
                repos: repos_list,
                repo: repo_filter.map(str::to_owned),
                summary: None,
                heatmap: None,
                daily: None,
                repositories: None,
                pull_requests: None,
                reviews_by_repo: None,
                ci: None,
                latest_runs: None,
            });
        }

        let selected = self
            .select_repos(repo_filter)
            .ok_or(ActivityError::UnknownRepo)?;
        let selected_ids: HashSet<&str> = selected.iter().map(|r| r.id.as_str()).collect();

        let days = Day::range_inclusive(range.from, range.to);
        let prev_days = Day::range_inclusive(range.previous_from, range.previous_to);
        let cur_covered = self.span_covered(range.from, range.to);
        let prev_covered = self.span_covered(range.previous_from, range.previous_to);

        let sum_metric = |metric: &str, span: &[Day], covered: bool| {
            covered
                .then(|| self.span_metric(metric, &selected, span))
                .transpose()
        };

        type CiSpan = (Option<i64>, Option<i64>, Option<i64>);
        let ci_rate_for = |span: &[Day], covered: bool| -> Result<CiSpan, ActivityError> {
            if !covered {
                return Ok((None, None, None));
            }
            let mut p = 0_i64;
            let mut f = 0_i64;
            for &d in span {
                let (dp, df) = self.day_ci_counts(&selected_ids, d);
                p += dp;
                f += df;
            }
            Ok((Some(p), Some(f), pass_rate(p, f)?))
        };

        let commits_cur = sum_metric("commits", &days, cur_covered)?;
        let commits_prev = sum_metric("commits", &prev_days, prev_covered)?;
        let reviews_cur = sum_metric("reviews", &days, cur_covered)?;
        let reviews_prev = sum_metric("reviews", &prev_days, prev_covered)?;
        let prs_cur =
            cur_covered.then(|| self.merged_prs_in_span(&selected_ids, range.from, range.to));
        let prs_prev = prev_covered.then(|| {
            self.merged_prs_in_span(&selected_ids, range.previous_from, range.previous_to)
        });
        let (ci_passed_cur, ci_failed_cur, ci_rate_cur) = ci_rate_for(&days, cur_covered)?;
        let (_, _, ci_rate_prev) = ci_rate_for(&prev_days, prev_covered)?;

        // Heatmap: 365 days [to - 364 ..= to]
        let heat_from = self.today_utc.sub_days(364);
        let heat_days = Day::range_inclusive(heat_from, self.today_utc);
        let mut heat_commits = Vec::with_capacity(heat_days.len());
        let mut heat_states = Vec::with_capacity(heat_days.len());
        let mut heat_total: i64 = 0;
        let mut any_heat_known = false;
        let mut uncovered_days: i64 = 0;
        let mut heat_cls = Vec::with_capacity(heat_days.len());

        for &d in &heat_days {
            let cls = self.classify(d);
            if !cls.counts_for_activity {
                uncovered_days += 1;
            }
            let c = self.day_metric("commits", &selected, d)?;
            if let Some(v) = c {
                heat_total = heat_total.checked_add(v).ok_or(ActivityError::Overflow)?;
                any_heat_known = true;
            }
            heat_commits.push(c);
            heat_states.push(cls.state);
            heat_cls.push(cls);
        }

        let streak = compute_streak(&heat_cls, &heat_commits);

        let heatmap = Heatmap {
            from: heat_from,
            to: self.today_utc,
            total: any_heat_known.then_some(heat_total),
            uncovered_days,
            commits: heat_commits,
            states: heat_states,
        };

        // Display groups: pinned repos + "other" group (or single selected repo)
        let display_groups = build_display_groups(&selected, repo_filter);

        // Daily commits by repo group
        let daily_states: Vec<DayState> = days.iter().map(|&d| self.classify(d).state).collect();
        let daily_series: Vec<DailyRepoSeries> = display_groups
            .iter()
            .map(|g| {
                Ok(DailyRepoSeries {
                    repo: g.id.clone(),
                    name: g.name.clone(),
                    slot: g.slot,
                    commits: days
                        .iter()
                        .map(|&d| self.day_metric("commits", &g.repos, d))
                        .collect::<Result<_, _>>()?,
                })
            })
            .collect::<Result<_, ActivityError>>()?;
        let daily = ActivityDaily {
            days: days.clone(),
            states: daily_states,
            series: daily_series,
        };

        let group_metric = |metric: &str, g: &DisplayGroup<'_>| {
            cur_covered
                .then(|| self.span_metric(metric, &g.repos, &days))
                .transpose()
        };

        // Repositories table
        let repositories: Vec<RepoStats> = display_groups
            .iter()
            .map(|g| {
                let g_ids: HashSet<&str> = g.repos.iter().map(|r| r.id.as_str()).collect();
                let g_commits = group_metric("commits", g)?;
                let g_additions = group_metric("additions", g)?;
                let g_deletions = group_metric("deletions", g)?;
                let g_reviews = group_metric("reviews", g)?;
                let g_prs =
                    cur_covered.then(|| self.merged_prs_in_span(&g_ids, range.from, range.to));
                let g_ci_rate = if cur_covered {
                    let mut p = 0_i64;
                    let mut f = 0_i64;
                    for &d in &days {
                        let (dp, df) = self.day_ci_counts(&g_ids, d);
                        p += dp;
                        f += df;
                    }
                    pass_rate(p, f)?
                } else {
                    None
                };
                let median_run_s = if cur_covered {
                    let mut durs: Vec<i64> = self
                        .runs
                        .iter()
                        .filter(|r| {
                            r.day >= range.from
                                && r.day <= range.to
                                && g_ids.contains(r.run.repo.as_str())
                                && r.run.result != RunResult::Cancelled
                        })
                        .filter_map(|r| r.run.duration_s)
                        .collect();
                    median_i64(&mut durs)
                } else {
                    None
                };
                let last_commit = g
                    .repos
                    .iter()
                    .filter_map(|r| self.facts.last_commit_by_repo.get(&r.id).copied())
                    .max();
                Ok(RepoStats {
                    repo: g.id.clone(),
                    name: g.name.clone(),
                    slot: g.slot,
                    commits: g_commits,
                    additions: g_additions,
                    deletions: g_deletions,
                    prs_merged: g_prs,
                    reviews: g_reviews,
                    ci_pass_rate: g_ci_rate,
                    median_run_s,
                    last_commit,
                })
            })
            .collect::<Result<_, ActivityError>>()?;

        // PR funnel
        let pull_requests = if cur_covered {
            let opened_prs: Vec<&ParsedPr> = self
                .prs
                .iter()
                .filter(|p| {
                    selected_ids.contains(p.pr.repo.as_str())
                        && p.pr.opened_on >= range.from
                        && p.pr.opened_on <= range.to
                })
                .collect();
            let opened = opened_prs.len() as i64;
            let reviewed = opened_prs.iter().filter(|p| p.pr.reviewed).count() as i64;
            let merged = opened_prs
                .iter()
                .filter(|p| p.pr.state == PrState::Merged)
                .count() as i64;
            let merged_without_review = opened_prs
                .iter()
                .filter(|p| p.pr.state == PrState::Merged && !p.pr.reviewed)
                .count() as i64;
            let closed_unmerged = opened_prs
                .iter()
                .filter(|p| p.pr.state == PrState::Closed)
                .count() as i64;
            let still_open = opened_prs
                .iter()
                .filter(|p| p.pr.state == PrState::Open)
                .count() as i64;
            let merged_in_range = self.merged_prs_in_span(&selected_ids, range.from, range.to);
            let merged_opened_earlier = self
                .prs
                .iter()
                .filter(|p| {
                    selected_ids.contains(p.pr.repo.as_str())
                        && p.pr
                            .merged_on
                            .is_some_and(|d| d >= range.from && d <= range.to)
                        && p.pr.opened_on < range.from
                })
                .count() as i64;
            PullRequestFunnel {
                state: PrFunnelState::Ok,
                opened: Some(opened),
                reviewed: Some(reviewed),
                merged: Some(merged),
                merged_without_review: Some(merged_without_review),
                closed_unmerged: Some(closed_unmerged),
                still_open: Some(still_open),
                merged_in_range: Some(merged_in_range),
                merged_opened_earlier: Some(merged_opened_earlier),
            }
        } else {
            PullRequestFunnel {
                state: PrFunnelState::Incomplete,
                opened: None,
                reviewed: None,
                merged: None,
                merged_without_review: None,
                closed_unmerged: None,
                still_open: None,
                merged_in_range: None,
                merged_opened_earlier: None,
            }
        };

        // Reviews by repo
        let reviews_by_repo: Vec<ReviewsByRepo> = display_groups
            .iter()
            .map(|g| {
                Ok(ReviewsByRepo {
                    repo: g.id.clone(),
                    name: g.name.clone(),
                    slot: g.slot,
                    reviews: group_metric("reviews", g)?,
                })
            })
            .collect::<Result<_, ActivityError>>()?;

        // CI block
        let mut covered_count = 0usize;
        let mut pass_rate_daily = Vec::with_capacity(days.len());
        let mut passed_daily = Vec::with_capacity(days.len());
        let mut failed_daily = Vec::with_capacity(days.len());
        for &d in &days {
            if self.classify(d).counts_for_activity {
                covered_count += 1;
                let (p, f) = self.day_ci_counts(&selected_ids, d);
                passed_daily.push(Some(p));
                failed_daily.push(Some(f));
                pass_rate_daily.push(pass_rate(p, f)?);
            } else {
                passed_daily.push(None);
                failed_daily.push(None);
                pass_rate_daily.push(None);
            }
        }
        let ci_state = if covered_count == 0 {
            CiState::NoCoverage
        } else if covered_count < days.len() {
            CiState::PartialCoverage
        } else if ci_passed_cur.unwrap_or(0) + ci_failed_cur.unwrap_or(0) == 0 {
            CiState::NoRuns
        } else {
            CiState::Ok
        };
        let ci = CiSummary {
            state: ci_state,
            passed: ci_passed_cur,
            failed: ci_failed_cur,
            pass_rate: ci_rate_cur,
            days: days.clone(),
            pass_rate_daily,
            passed_daily,
            failed_daily,
        };

        // Latest runs (newest first, at most 8)
        let latest_runs: Vec<Run> = self
            .runs
            .iter()
            .filter(|r| {
                r.day >= range.from
                    && r.day <= range.to
                    && selected_ids.contains(r.run.repo.as_str())
            })
            .take(8)
            .map(|r| r.run.clone())
            .collect();

        Ok(ActivityResponse {
            envelope,
            state: ConfigState::Ok,
            range: Some(range),
            repos: repos_list,
            repo: repo_filter.map(str::to_owned),
            summary: Some(ActivitySummary {
                commits: Stat {
                    value: commits_cur,
                    previous: commits_prev,
                },
                prs_merged: Stat {
                    value: prs_cur,
                    previous: prs_prev,
                },
                reviews: Stat {
                    value: reviews_cur,
                    previous: reviews_prev,
                },
                ci_pass_rate: Stat {
                    value: ci_rate_cur,
                    previous: ci_rate_prev,
                },
                streak,
            }),
            heatmap: Some(heatmap),
            daily: Some(daily),
            repositories: Some(repositories),
            pull_requests: Some(pull_requests),
            reviews_by_repo: Some(reviews_by_repo),
            ci: Some(ci),
            latest_runs: Some(latest_runs),
        })
    }

    /// Build `ActivityDayResponse` for `GET /activity/day`.
    pub fn build_activity_day(
        &self,
        envelope: Envelope,
        day: Day,
        repo_filter: Option<&str>,
    ) -> Result<ActivityDayResponse, ActivityError> {
        let heat_from = self.today_utc.sub_days(364);
        if day < heat_from || day > self.today_utc {
            return Err(ActivityError::DayOutOfSpan);
        }
        let selected = self
            .select_repos(repo_filter)
            .ok_or(ActivityError::UnknownRepo)?;
        let selected_ids: HashSet<&str> = selected.iter().map(|r| r.id.as_str()).collect();
        let cls = self.classify(day);

        if matches!(cls.state, DayState::Missing | DayState::Pending) {
            return Ok(ActivityDayResponse {
                envelope,
                day,
                repo: repo_filter.map(str::to_owned),
                state: cls.state,
                commits: None,
                reviews: None,
                ci_passed: None,
                ci_failed: None,
                by_repo: Vec::new(),
                pull_requests: Vec::new(),
                runs: Vec::new(),
                lists_complete: false,
            });
        }

        let commits = self.day_metric("commits", &selected, day)?;
        let reviews = self.day_metric("reviews", &selected, day)?;
        let (ci_passed, ci_failed) = if cls.counts_for_activity {
            let (p, f) = self.day_ci_counts(&selected_ids, day);
            (Some(p), Some(f))
        } else {
            (None, None)
        };

        let display_groups = build_display_groups(&selected, repo_filter);
        let mut by_repo = Vec::new();
        for g in &display_groups {
            if let Some(c) = self.day_metric("commits", &g.repos, day)?
                && c > 0
            {
                by_repo.push(DayRepoCommits {
                    repo: g.id.clone(),
                    name: g.name.clone(),
                    slot: g.slot,
                    commits: c,
                });
            }
        }

        let pull_requests: Vec<PullRequest> = self
            .prs
            .iter()
            .filter(|p| {
                selected_ids.contains(p.pr.repo.as_str())
                    && (p.pr.opened_on == day
                        || p.pr.merged_on == Some(day)
                        || p.pr.closed_on == Some(day))
            })
            .map(|p| p.pr.clone())
            .collect();

        let runs: Vec<Run> = self
            .runs
            .iter()
            .filter(|r| r.day == day && selected_ids.contains(r.run.repo.as_str()))
            .map(|r| r.run.clone())
            .collect();

        Ok(ActivityDayResponse {
            envelope,
            day,
            repo: repo_filter.map(str::to_owned),
            state: cls.state,
            commits,
            reviews,
            ci_passed,
            ci_failed,
            by_repo,
            pull_requests,
            runs,
            lists_complete: cls.counts_for_activity,
        })
    }

    /// Build `ActivityRepoResponse` for `GET /activity/repo`.
    pub fn build_activity_repo(
        &self,
        envelope: Envelope,
        repo: &str,
        range_token: &str,
    ) -> Result<ActivityRepoResponse, ActivityError> {
        let range = resolve_activity_range(range_token, self.today_utc)
            .ok_or(ActivityError::InvalidRange)?;
        let selected = self
            .select_repos(Some(repo))
            .ok_or(ActivityError::UnknownRepo)?;
        let selected_ids: HashSet<&str> = selected.iter().map(|r| r.id.as_str()).collect();
        let lists_complete = self.span_covered(range.from, range.to);

        let pull_requests: Vec<PullRequest> = self
            .prs
            .iter()
            .filter(|p| {
                selected_ids.contains(p.pr.repo.as_str())
                    && ((p.pr.opened_on >= range.from && p.pr.opened_on <= range.to)
                        || p.pr
                            .merged_on
                            .is_some_and(|d| d >= range.from && d <= range.to)
                        || p.pr
                            .closed_on
                            .is_some_and(|d| d >= range.from && d <= range.to))
            })
            .map(|p| p.pr.clone())
            .collect();

        let failed_runs: Vec<Run> = self
            .runs
            .iter()
            .filter(|r| {
                selected_ids.contains(r.run.repo.as_str())
                    && r.day >= range.from
                    && r.day <= range.to
                    && r.run.result == RunResult::Failed
            })
            .map(|r| r.run.clone())
            .collect();

        Ok(ActivityRepoResponse {
            envelope,
            repo: repo.to_owned(),
            range: DaySpan {
                from: range.from,
                to: range.to,
            },
            pull_requests,
            failed_runs,
            lists_complete,
        })
    }
}

/// Why an Activity view could not be built.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActivityError {
    InvalidRange,
    UnknownRepo,
    DayOutOfSpan,
    /// Stored counts add up to more than fits: the data is unusable, not unknown.
    Overflow,
}

fn pass_rate(passed: i64, failed: i64) -> Result<Option<i64>, ActivityError> {
    ratio_percent(i128::from(passed), i128::from(passed) + i128::from(failed))
        .map_err(|_| ActivityError::Overflow)
}

struct DisplayGroup<'a> {
    id: String,
    name: String,
    slot: Option<u8>,
    repos: Vec<&'a RepoRow>,
}

fn build_display_groups<'a>(
    selected: &[&'a RepoRow],
    repo_filter: Option<&str>,
) -> Vec<DisplayGroup<'a>> {
    if repo_filter == Some("other") {
        return vec![DisplayGroup {
            id: "other".to_owned(),
            name: "Other".to_owned(),
            slot: None,
            repos: selected.to_vec(),
        }];
    }
    if repo_filter.is_some() {
        return selected
            .iter()
            .map(|r| DisplayGroup {
                id: r.id.clone(),
                name: r.name.clone(),
                slot: r.slot,
                repos: vec![*r],
            })
            .collect();
    }
    let mut pinned: Vec<&RepoRow> = selected
        .iter()
        .copied()
        .filter(|r| r.slot.is_some())
        .collect();
    pinned.sort_by_key(|r| (r.slot.unwrap_or(99), r.id.as_str()));
    let mut out: Vec<DisplayGroup<'a>> = pinned
        .into_iter()
        .map(|r| DisplayGroup {
            id: r.id.clone(),
            name: r.name.clone(),
            slot: r.slot,
            repos: vec![r],
        })
        .collect();
    let others: Vec<&RepoRow> = selected
        .iter()
        .copied()
        .filter(|r| r.slot.is_none())
        .collect();
    if !others.is_empty() {
        out.push(DisplayGroup {
            id: "other".to_owned(),
            name: "Other".to_owned(),
            slot: None,
            repos: others,
        });
    }
    out
}

fn compute_streak(classes: &[DayClassification], commits: &[Option<i64>]) -> Streak {
    if !classes.iter().any(|c| c.counts_for_activity) {
        return Streak {
            current: None,
            current_unconfirmed: true,
            longest: None,
            longest_or_more: false,
        };
    }

    let n = classes.len();
    let mut idx = n as isize - 1;
    let mut cur: i64 = 0;

    // A verified open today without commits neither counts nor breaks the streak.
    if idx >= 0 {
        let i = idx as usize;
        if classes[i].counts_for_activity
            && classes[i].state == DayState::Open
            && commits[i].unwrap_or(0) == 0
        {
            idx -= 1;
        }
    }

    let mut current_unconfirmed = false;
    while idx >= 0 {
        let i = idx as usize;
        if !classes[i].counts_for_activity {
            current_unconfirmed = true;
            break;
        }
        if commits[i].unwrap_or(0) > 0 {
            cur += 1;
            idx -= 1;
        } else {
            break;
        }
    }

    let mut longest_known = 0_i64;
    let mut run_known = 0_i64;
    let mut longest_opt = 0_i64;
    let mut run_opt = 0_i64;

    for i in 0..n {
        if classes[i].counts_for_activity {
            if commits[i].unwrap_or(0) > 0 {
                run_known += 1;
                run_opt += 1;
            } else {
                run_known = 0;
                run_opt = 0;
            }
        } else {
            run_known = 0;
            run_opt += 1;
        }
        if run_known > longest_known {
            longest_known = run_known;
        }
        if run_opt > longest_opt {
            longest_opt = run_opt;
        }
    }

    Streak {
        current: Some(cur),
        current_unconfirmed,
        longest: Some(longest_known),
        longest_or_more: longest_opt > longest_known,
    }
}

fn median_i64(values: &mut [i64]) -> Option<i64> {
    if values.is_empty() {
        return None;
    }
    values.sort_unstable();
    let n = values.len();
    if n % 2 == 1 {
        Some(values[n / 2])
    } else {
        let sum = i128::from(values[n / 2 - 1]) + i128::from(values[n / 2]);
        Some(div_round_half_up(sum, 2) as i64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn streak_handles_open_day_and_gaps() {
        let covered = DayClassification {
            state: DayState::Complete,
            class: crate::status::DayClass::Covered { estimated: false },
            absent_is_zero: true,
            counts_for_activity: true,
            include_stored_value: true,
        };
        let open = DayClassification {
            state: DayState::Open,
            class: crate::status::DayClass::Provisional(crate::types::ProvisionalReason::Open),
            absent_is_zero: false,
            counts_for_activity: true,
            include_stored_value: true,
        };
        let gap = DayClassification {
            state: DayState::Incomplete,
            class: crate::status::DayClass::Gap(crate::types::ExcludeReason::Incomplete),
            absent_is_zero: false,
            counts_for_activity: false,
            include_stored_value: true,
        };

        // Open today with 0 commits does not break a 2-day streak
        let s = compute_streak(&[covered, covered, open], &[Some(3), Some(1), Some(0)]);
        assert_eq!(s.current, Some(2));
        assert!(!s.current_unconfirmed);
        assert_eq!(s.longest, Some(2));
        assert!(!s.longest_or_more);

        // Gap right before open today with 5 commits -> streak 1, unconfirmed
        let s2 = compute_streak(&[covered, gap, open], &[Some(2), Some(1), Some(5)]);
        assert_eq!(s2.current, Some(1));
        assert!(s2.current_unconfirmed);
        assert_eq!(s2.longest, Some(1));
        assert!(s2.longest_or_more);

        // No covered days at all -> both null
        let s3 = compute_streak(&[gap, gap], &[None, None]);
        assert_eq!(s3.current, None);
        assert_eq!(s3.longest, None);
        assert!(s3.current_unconfirmed);
    }
}
