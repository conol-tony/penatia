//! Deterministic §8 fixture dataset generator and date/repo-aware loopback stub server
//! (Contract §8.1–§8.4, §8.6).
//!
//! Test-only code under `tests/common/`; never compiled into production binaries.

#![allow(dead_code)]

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::Router;
use axum::extract::{Path, Query};
use axum::http::HeaderMap;
use axum::routing::{get, post};
use serde_json::{Value, json};
use time::{Date, Duration, Month, OffsetDateTime, PrimitiveDateTime, Time, Weekday};

use penatia_insights_collector::clock::{
    date_range_inclusive, format_date, format_rfc3339, parse_date, start_of_utc_day, sub_days,
};

pub const REPOS: [&str; 6] = [
    "penatia",
    "conol",
    "homelab",
    "daikin-ir",
    "dotfiles",
    "scratch",
];
const WORKFLOWS: [&str; 6] = ["web", "build", "lint", "firmware", "check", "ci"];
const BASE_DURATIONS: [i64; 6] = [192, 245, 41, 318, 28, 120];
const M_COEFF: [i64; 6] = [3, 4, 5, 6, 8, 9];
const W_COEFF: [i64; 6] = [4, 3, 2, 2, 1, 1];

fn day_n(day: Date) -> i64 {
    i64::from(day.ordinal() - 1)
}

pub fn is_weekend(day: Date) -> bool {
    matches!(day.weekday(), Weekday::Saturday | Weekday::Sunday)
}

pub fn is_trading_day(day: Date) -> bool {
    if is_weekend(day) {
        return false;
    }
    let jan1 = Date::from_calendar_date(2026, Month::January, 1).unwrap();
    let dec25 = Date::from_calendar_date(2026, Month::December, 25).unwrap();
    day != jan1 && day != dec25
}

pub fn is_github_gap_day(day: Date) -> bool {
    let apr9 = Date::from_calendar_date(2026, Month::April, 9).unwrap();
    let apr11 = Date::from_calendar_date(2026, Month::April, 11).unwrap();
    day >= apr9 && day <= apr11
}

/// Exact §8.3 GitHub commits for repo index `i` (0..6) on `day`.
pub fn github_commits(day: Date, i: usize) -> i64 {
    if is_github_gap_day(day) {
        return 0;
    }
    let dec15 = Date::from_calendar_date(2026, Month::December, 15).unwrap();
    let dec16 = Date::from_calendar_date(2026, Month::December, 16).unwrap();
    let dec27 = Date::from_calendar_date(2026, Month::December, 27).unwrap();
    let dec28 = Date::from_calendar_date(2026, Month::December, 28).unwrap();

    if day == dec28 {
        return [4, 1, 0, 0, 0, 0][i];
    }
    if day == dec15 {
        return 0;
    }

    let n = day_n(day);
    let k = (n * M_COEFF[i] + 5 * (i as i64)) % 7;
    let mut c = if is_weekend(day) {
        if k == 0 { 1 } else { 0 }
    } else {
        (W_COEFF[i] - k).max(0)
    };
    if i == 0 && day >= dec16 && day <= dec27 {
        c = c.max(1);
    }
    c
}

pub fn github_additions_deletions(day: Date, c: i64) -> (i64, i64) {
    let n = day_n(day);
    (37 * c + c * (n % 5), 11 * c)
}

pub fn github_reviews(day: Date, i: usize) -> i64 {
    let dec28 = Date::from_calendar_date(2026, Month::December, 28).unwrap();
    let c = github_commits(day, i);
    let n = day_n(day);
    if c > 0 && (n + i as i64) % 6 == 0 && day != dec28 {
        1
    } else {
        0
    }
}

#[derive(Debug, Clone)]
pub struct GeneratedPr {
    pub repo_idx: usize,
    pub number: u64,
    pub node_id: String,
    pub title: String,
    pub state: String,
    pub created_at: OffsetDateTime,
    pub updated_at: OffsetDateTime,
    pub merged_at: Option<OffsetDateTime>,
    pub closed_at: Option<OffsetDateTime>,
    pub reviewed: bool,
    pub reviews: Vec<GeneratedReview>,
}

#[derive(Debug, Clone)]
pub struct GeneratedReview {
    pub id: u64,
    pub login: String,
    pub state: String,
    pub submitted_at: OffsetDateTime,
}

#[derive(Debug, Clone)]
pub struct GeneratedCiRun {
    pub repo_idx: usize,
    pub run_id: u64,
    pub run_number: u64,
    pub workflow: String,
    pub conclusion: String,
    pub started_at: OffsetDateTime,
    pub finished_at: OffsetDateTime,
}

pub struct FixtureDataset {
    pub prs_by_repo: BTreeMap<String, Vec<GeneratedPr>>,
    pub runs_by_repo: BTreeMap<String, Vec<GeneratedCiRun>>,
    pub trading_k: BTreeMap<Date, i64>,
    pub aws_requests: AtomicUsize,
    pub github_search_requests: AtomicUsize,
}

impl FixtureDataset {
    pub fn generate() -> Self {
        let start = Date::from_calendar_date(2025, Month::December, 29).unwrap();
        let end = Date::from_calendar_date(2026, Month::December, 28).unwrap();
        let dec19 = Date::from_calendar_date(2026, Month::December, 19).unwrap();
        let dec28 = end;

        let mut prs_by_repo: BTreeMap<String, Vec<GeneratedPr>> = BTreeMap::new();
        let mut runs_by_repo: BTreeMap<String, Vec<GeneratedCiRun>> = BTreeMap::new();
        for r in REPOS {
            prs_by_repo.insert(r.to_owned(), Vec::new());
            runs_by_repo.insert(r.to_owned(), Vec::new());
        }

        let mut pr_num = 101u64;
        let mut rev_id = 9000001u64;
        let mut run_p = 0u64;

        for day in date_range_inclusive(start, end) {
            if is_github_gap_day(day) {
                continue;
            }
            let n = day_n(day);
            for (i, &repo_name) in REPOS.iter().enumerate() {
                let c = github_commits(day, i);
                if c <= 0 {
                    continue;
                }

                // Pull requests (§8.3): only where c > 0 and day != 28 Dec.
                if day != dec28 {
                    if (3 * n + i as i64) % 9 == 0 {
                        let opened_day = sub_days(day, n % 3);
                        let created_at =
                            PrimitiveDateTime::new(opened_day, Time::from_hms(10, 0, 0).unwrap())
                                .assume_utc();
                        let merged_at =
                            PrimitiveDateTime::new(day, Time::from_hms(15, 0, 0).unwrap())
                                .assume_utc();
                        let reviewed = (n + i as i64) % 3 != 0;
                        let mut reviews = Vec::new();
                        if reviewed {
                            reviews.push(GeneratedReview {
                                id: rev_id,
                                login: "peer-reviewer".to_owned(),
                                state: "APPROVED".to_owned(),
                                submitted_at: PrimitiveDateTime::new(
                                    day,
                                    Time::from_hms(13, 0, 0).unwrap(),
                                )
                                .assume_utc(),
                            });
                            rev_id += 1;
                        }
                        prs_by_repo.get_mut(repo_name).unwrap().push(GeneratedPr {
                            repo_idx: i,
                            number: pr_num,
                            node_id: format!("F{pr_num}"),
                            title: format!("Fixture PR {pr_num}"),
                            state: "closed".to_owned(),
                            created_at,
                            updated_at: merged_at,
                            merged_at: Some(merged_at),
                            closed_at: Some(merged_at),
                            reviewed,
                            reviews,
                        });
                        pr_num += 1;
                    }
                    if (5 * n + i as i64) % 17 == 0 {
                        let created_at =
                            PrimitiveDateTime::new(day, Time::from_hms(10, 0, 0).unwrap())
                                .assume_utc();
                        let (state, closed_at, updated_at) = if day <= dec19 {
                            let c_day = day + Duration::days(2);
                            let c_ts =
                                PrimitiveDateTime::new(c_day, Time::from_hms(15, 0, 0).unwrap())
                                    .assume_utc();
                            ("closed".to_owned(), Some(c_ts), c_ts)
                        } else {
                            ("open".to_owned(), None, created_at)
                        };
                        let reviewed = (n + i as i64) % 2 == 0;
                        let mut reviews = Vec::new();
                        if reviewed {
                            reviews.push(GeneratedReview {
                                id: rev_id,
                                login: "peer-reviewer".to_owned(),
                                state: "APPROVED".to_owned(),
                                submitted_at: PrimitiveDateTime::new(
                                    day,
                                    Time::from_hms(12, 0, 0).unwrap(),
                                )
                                .assume_utc(),
                            });
                            rev_id += 1;
                        }
                        prs_by_repo.get_mut(repo_name).unwrap().push(GeneratedPr {
                            repo_idx: i,
                            number: pr_num,
                            node_id: format!("F{pr_num}"),
                            title: format!("Fixture PR {pr_num}"),
                            state,
                            created_at,
                            updated_at,
                            merged_at: None,
                            closed_at,
                            reviewed,
                            reviews,
                        });
                        pr_num += 1;
                    }
                }

                // CI runs (§8.3): ceil(c / 2) runs.
                let num_runs = (c + 1) / 2;
                for j in 0..num_runs {
                    let conclusion = if (n + i as i64 + j) % 11 == 0 && day != dec28 {
                        "failure"
                    } else if (n + i as i64 + j) % 29 == 0 {
                        "cancelled"
                    } else {
                        "success"
                    };
                    let duration_s = BASE_DURATIONS[i] + 6 * ((n + j) % 7);
                    let raw_min = (37 * n + 211 * j + 17 * i as i64) % 1440;
                    let minute = if day == dec28 { raw_min % 65 } else { raw_min };
                    let finished_at = start_of_utc_day(day) + Duration::minutes(minute);
                    let started_at = finished_at - Duration::seconds(duration_s);

                    runs_by_repo
                        .get_mut(repo_name)
                        .unwrap()
                        .push(GeneratedCiRun {
                            repo_idx: i,
                            run_id: 7300000000 + run_p,
                            run_number: 41000 + run_p,
                            workflow: WORKFLOWS[i].to_owned(),
                            conclusion: conclusion.to_owned(),
                            started_at,
                            finished_at,
                        });
                    run_p += 1;
                }
            }
        }

        // Attach actor ("fixture") reviews to an already-reviewed PR of each repo so that
        // `/pulls/{n}/reviews` produces exact §8.3 `reviews` counts without altering PR count
        // or any PR's `reviewed` boolean.
        for day in date_range_inclusive(start, end) {
            if is_github_gap_day(day) || day == dec28 {
                continue;
            }
            for (i, &repo_name) in REPOS.iter().enumerate() {
                if github_reviews(day, i) == 1 {
                    let submitted_at =
                        PrimitiveDateTime::new(day, Time::from_hms(14, 0, 0).unwrap()).assume_utc();
                    let prs = prs_by_repo.get_mut(repo_name).unwrap();
                    let target_idx = prs
                        .iter()
                        .rposition(|p| p.reviewed && p.created_at <= submitted_at)
                        .or_else(|| prs.iter().position(|p| p.reviewed));
                    if let Some(idx) = target_idx {
                        let target = &mut prs[idx];
                        target.reviews.push(GeneratedReview {
                            id: rev_id,
                            login: "fixture".to_owned(),
                            state: "COMMENTED".to_owned(),
                            submitted_at,
                        });
                        if submitted_at > target.updated_at {
                            target.updated_at = submitted_at;
                        }
                        rev_id += 1;
                    }
                }
            }
        }

        // Precompute trading-day index `k` (§8.6): k = 0 on 2026-12-24, counting backward.
        let mut trading_k = BTreeMap::new();
        let w_start = Date::from_calendar_date(2025, Month::December, 23).unwrap();
        let w_last_trade = Date::from_calendar_date(2026, Month::December, 24).unwrap();
        let trading_days: Vec<Date> = date_range_inclusive(w_start, w_last_trade)
            .into_iter()
            .filter(|&d| is_trading_day(d))
            .collect();
        let total = trading_days.len() as i64;
        for (idx, d) in trading_days.into_iter().enumerate() {
            trading_k.insert(d, total - 1 - idx as i64);
        }

        Self {
            prs_by_repo,
            runs_by_repo,
            trading_k,
            aws_requests: AtomicUsize::new(0),
            github_search_requests: AtomicUsize::new(0),
        }
    }
}

fn h_val(day: Date, x: i64) -> i64 {
    if is_weekend(day) { x / 2 } else { x }
}

pub fn anthropic_cents(day: Date) -> [i64; 3] {
    let n = day_n(day);
    let dec28 = Date::from_calendar_date(2026, Month::December, 28).unwrap();
    let w = [
        520 + 35 * ((17 * n) % 9),
        310 + 20 * ((11 * n) % 7),
        60 + 5 * ((5 * n) % 4),
    ];
    if day == dec28 {
        [(w[0] * 35) / 100, (w[1] * 35) / 100, (w[2] * 35) / 100]
    } else {
        [h_val(day, w[0]), h_val(day, w[1]), h_val(day, w[2])]
    }
}

/// The bucket of 27 Dec declares the cut-off that §8.2 gives as Anthropic's `data_as_of`.
fn anthropic_bucket_end(day: Date, next_day: Date) -> String {
    if format_date(day) == "2026-12-27" {
        "2026-12-27T21:00:00Z".to_owned()
    } else {
        format!("{}T00:00:00Z", format_date(next_day))
    }
}

pub fn openai_cents(day: Date) -> [i64; 3] {
    let n = day_n(day);
    let dec28 = Date::from_calendar_date(2026, Month::December, 28).unwrap();
    let w = [
        150 + 10 * ((13 * n) % 8),
        45 + 4 * ((7 * n) % 5),
        14 + (n % 3),
    ];
    if day == dec28 {
        [(w[0] * 35) / 100, (w[1] * 35) / 100, (w[2] * 35) / 100]
    } else {
        [h_val(day, w[0]), h_val(day, w[1]), h_val(day, w[2])]
    }
}

pub fn openrouter_cents(day: Date) -> [i64; 3] {
    let n = day_n(day);
    [
        h_val(day, 36 + 3 * ((3 * n) % 5)),
        h_val(day, 26 + 2 * ((7 * n) % 4)),
        h_val(day, 16 + 2 * (n % 3)),
    ]
}

pub fn aws_cents(day: Date) -> [i64; 3] {
    let n = day_n(day);
    [53, 24 + (n / 30), 13]
}

fn cents_to_usd_str(cents: i64) -> String {
    format!("{}.{:02}", cents / 100, (cents % 100).abs())
}

/// Build an Axum router serving §8 dynamic provider responses on loopback.
pub fn build_section8_router(ds: Arc<FixtureDataset>) -> Router {
    let ds_c = ds.clone();
    let ds_p = ds.clone();
    let ds_pr_one = ds.clone();
    let ds_rev = ds.clone();
    let ds_runs = ds.clone();
    let ds_search = ds.clone();
    let ds_aws = ds.clone();
    let ds_fx = ds.clone();
    let ds_yahoo = ds.clone();

    Router::new()
        // GitHub commits
        .route(
            "/repos/fixture/{repo}/commits",
            get(
                move |Path(repo): Path<String>, Query(q): Query<HashMap<String, String>>| {
                    let _ds = ds_c.clone();
                    async move {
                        let page: usize = q
                            .get("page")
                            .and_then(|s| s.parse().ok())
                            .unwrap_or(1);
                        if page > 1 {
                            return "[]".to_owned();
                        }
                        let Some(repo_idx) = REPOS.iter().position(|&r| r == repo) else {
                            return "[]".to_owned();
                        };
                        let from = q
                            .get("since")
                            .and_then(|s| s.split('T').next())
                            .and_then(|s| parse_date(s).ok())
                            .unwrap_or_else(|| parse_date("2026-12-22").unwrap());
                        let to = q
                            .get("until")
                            .and_then(|s| s.split('T').next())
                            .and_then(|s| parse_date(s).ok())
                            .unwrap_or_else(|| parse_date("2026-12-28").unwrap());
                        let dec28 = parse_date("2026-12-28").unwrap();
                        let mut out = Vec::new();
                        for day in date_range_inclusive(from, to) {
                            let c = github_commits(day, repo_idx);
                            if c <= 0 {
                                continue;
                            }
                            let (add, del) = github_additions_deletions(day, c);
                            let base_add = add / c;
                            let rem_add = add % c;
                            let base_del = del / c;
                            let rem_del = del % c;
                            for j in 0..c {
                                let a = base_add + if j == 0 { rem_add } else { 0 };
                                let d = base_del + if j == 0 { rem_del } else { 0 };
                                let ts = if day == dec28 {
                                    format!("{}T00:{:02}:00Z", format_date(day), j * 5 + 1)
                                } else {
                                    format!("{}T10:{:02}:00Z", format_date(day), j * 5)
                                };
                                out.push(json!({
                                    "sha": format!("{:08}{:02}{:02}", day_n(day), repo_idx, j),
                                    "commit": {
                                        "author": { "date": ts },
                                        "committer": { "date": ts }
                                    },
                                    "stats": { "additions": a, "deletions": d }
                                }));
                            }
                        }
                        serde_json::to_string(&out).unwrap()
                    }
                },
            ),
        )
        // GitHub pulls (core REST, sorted by updated desc)
        .route(
            "/repos/fixture/{repo}/pulls",
            get(
                move |Path(repo): Path<String>, Query(q): Query<HashMap<String, String>>| {
                    let ds = ds_p.clone();
                    async move {
                        let page: usize = q
                            .get("page")
                            .and_then(|s| s.parse().ok())
                            .unwrap_or(1);
                        let per_page: usize = q
                            .get("per_page")
                            .and_then(|s| s.parse().ok())
                            .unwrap_or(100);
                        let Some(prs) = ds.prs_by_repo.get(&repo) else {
                            return "[]".to_owned();
                        };
                        let mut sorted = prs.clone();
                        sorted.sort_by_key(|a| std::cmp::Reverse(a.updated_at));
                        let start = (page - 1) * per_page;
                        let slice = if start < sorted.len() {
                            &sorted[start..(start + per_page).min(sorted.len())]
                        } else {
                            &[]
                        };
                        let items: Vec<Value> = slice
                            .iter()
                            .map(|p| {
                                json!({
                                    "number": p.number,
                                    "node_id": p.node_id,
                                    "title": p.title,
                                    "state": p.state,
                                    "created_at": format_rfc3339(p.created_at),
                                    "updated_at": format_rfc3339(p.updated_at),
                                    "merged_at": p.merged_at.map(format_rfc3339),
                                    "closed_at": p.closed_at.map(format_rfc3339),
                                })
                            })
                            .collect();
                        serde_json::to_string(&items).unwrap()
                    }
                },
            ),
        )
        // GitHub single pull detail
        .route(
            "/repos/fixture/{repo}/pulls/{number}",
            get(move |Path((repo, number)): Path<(String, u64)>| {
                let ds = ds_pr_one.clone();
                async move {
                    let pr = ds
                        .prs_by_repo
                        .get(&repo)
                        .and_then(|v| v.iter().find(|p| p.number == number));
                    match pr {
                        Some(p) => serde_json::to_string(&json!({
                            "number": p.number,
                            "node_id": p.node_id,
                            "title": p.title,
                            "state": p.state,
                            "created_at": format_rfc3339(p.created_at),
                            "updated_at": format_rfc3339(p.updated_at),
                            "merged_at": p.merged_at.map(format_rfc3339),
                            "closed_at": p.closed_at.map(format_rfc3339),
                        }))
                        .unwrap(),
                        None => "{}".to_owned(),
                    }
                }
            }),
        )
        // GitHub pull reviews
        .route(
            "/repos/fixture/{repo}/pulls/{number}/reviews",
            get(move |Path((repo, number)): Path<(String, u64)>| {
                let ds = ds_rev.clone();
                async move {
                    let revs: Vec<Value> = ds
                        .prs_by_repo
                        .get(&repo)
                        .and_then(|v| v.iter().find(|p| p.number == number))
                        .map(|p| {
                            p.reviews
                                .iter()
                                .map(|r| {
                                    json!({
                                        "id": r.id,
                                        "user": { "login": r.login },
                                        "state": r.state,
                                        "submitted_at": format_rfc3339(r.submitted_at),
                                    })
                                })
                                .collect()
                        })
                        .unwrap_or_default();
                    serde_json::to_string(&revs).unwrap()
                }
            }),
        )
        // GitHub workflow runs
        .route(
            "/repos/fixture/{repo}/actions/runs",
            get(
                move |Path(repo): Path<String>, Query(q): Query<HashMap<String, String>>| {
                    let ds = ds_runs.clone();
                    async move {
                        let created = q.get("created").cloned().unwrap_or_default();
                        let (from, to) = created
                            .split_once("..")
                            .and_then(|(a, b)| Some((parse_date(a).ok()?, parse_date(b).ok()?)))
                            .unwrap_or((
                                parse_date("2026-12-20").unwrap(),
                                parse_date("2026-12-28").unwrap(),
                            ));
                        let matching: Vec<Value> = ds
                            .runs_by_repo
                            .get(&repo)
                            .map(|v| {
                                v.iter()
                                    .filter(|r| {
                                        let d = r.started_at.date();
                                        d >= from && d <= to
                                    })
                                    .map(|r| {
                                        json!({
                                            "id": r.run_id,
                                            "run_number": r.run_number,
                                            "name": r.workflow,
                                            "display_title": r.workflow,
                                            "conclusion": r.conclusion,
                                            "run_started_at": format_rfc3339(r.started_at),
                                            "updated_at": format_rfc3339(r.finished_at),
                                        })
                                    })
                                    .collect()
                            })
                            .unwrap_or_default();
                        serde_json::to_string(&json!({
                            "total_count": matching.len(),
                            "workflow_runs": matching,
                        }))
                        .unwrap()
                    }
                },
            ),
        )
        // Track any unexpected /search/issues calls (must stay 0!)
        .route(
            "/search/issues",
            get(move || {
                let ds = ds_search.clone();
                async move {
                    ds.github_search_requests.fetch_add(1, Ordering::SeqCst);
                    r#"{"total_count":0,"incomplete_results":false,"items":[]}"#
                }
            }),
        )
        // Anthropic cost_report (documented shape, no invented data_as_of or beta header)
        .route(
            "/v1/organizations/cost_report",
            get(|headers: HeaderMap, Query(q): Query<HashMap<String, String>>| async move {
                assert!(
                    !headers.contains_key("anthropic-beta"),
                    "must NOT send undocumented anthropic-beta header"
                );
                let start = q
                    .get("starting_at")
                    .and_then(|s| s.split('T').next())
                    .and_then(|s| parse_date(s).ok())
                    .unwrap();
                let end_excl = q
                    .get("ending_at")
                    .and_then(|s| s.split('T').next())
                    .and_then(|s| parse_date(s).ok())
                    .unwrap();
                let end = sub_days(end_excl, 1);
                let mut data = Vec::new();
                for day in date_range_inclusive(start, end) {
                    let c = anthropic_cents(day);
                    let next_d = day.next_day().unwrap();
                    data.push(json!({
                        "starting_at": format!("{}T00:00:00Z", format_date(day)),
                        "ending_at": anthropic_bucket_end(day, next_d),
                        "results": [
                            { "amount": c[0].to_string(), "currency": "USD", "model": "claude-opus" },
                            { "amount": c[1].to_string(), "currency": "USD", "model": "claude-sonnet" },
                            { "amount": c[2].to_string(), "currency": "USD", "model": "claude-haiku" }
                        ]
                    }));
                }
                serde_json::to_string(&json!({ "data": data, "has_more": false, "next_page": null }))
                    .unwrap()
            }),
        )
        // Anthropic usage_report/messages (nested cache_creation)
        .route(
            "/v1/organizations/usage_report/messages",
            get(|headers: HeaderMap, Query(q): Query<HashMap<String, String>>| async move {
                assert!(!headers.contains_key("anthropic-beta"));
                let start = q
                    .get("starting_at")
                    .and_then(|s| s.split('T').next())
                    .and_then(|s| parse_date(s).ok())
                    .unwrap();
                let end_excl = q
                    .get("ending_at")
                    .and_then(|s| s.split('T').next())
                    .and_then(|s| parse_date(s).ok())
                    .unwrap();
                let end = sub_days(end_excl, 1);
                let mut data = Vec::new();
                for day in date_range_inclusive(start, end) {
                    let c = anthropic_cents(day);
                    let next_d = day.next_day().unwrap();
                    let opus_tok = (c[0] * 2700) as u64;
                    let cache_5m = opus_tok / 10;
                    let rest_opus = opus_tok - cache_5m;
                    data.push(json!({
                        "starting_at": format!("{}T00:00:00Z", format_date(day)),
                        "ending_at": anthropic_bucket_end(day, next_d),
                        "results": [
                            {
                                "model": "claude-opus",
                                "uncached_input_tokens": rest_opus / 2,
                                "cache_read_input_tokens": 0,
                                "output_tokens": rest_opus - (rest_opus / 2),
                                "cache_creation": {
                                    "ephemeral_5m_input_tokens": cache_5m,
                                    "ephemeral_1h_input_tokens": 0
                                }
                            },
                            {
                                "model": "claude-sonnet",
                                "uncached_input_tokens": (c[1] * 11000) as u64,
                                "cache_read_input_tokens": 0,
                                "output_tokens": 0,
                                "cache_creation": {
                                    "ephemeral_5m_input_tokens": 0,
                                    "ephemeral_1h_input_tokens": 0
                                }
                            },
                            {
                                "model": "claude-haiku",
                                "uncached_input_tokens": (c[2] * 56000) as u64,
                                "cache_read_input_tokens": 0,
                                "output_tokens": 0,
                                "cache_creation": {
                                    "ephemeral_5m_input_tokens": 0,
                                    "ephemeral_1h_input_tokens": 0
                                }
                            }
                        ]
                    }));
                }
                serde_json::to_string(&json!({ "data": data, "has_more": false, "next_page": null }))
                    .unwrap()
            }),
        )
        // OpenAI costs
        .route(
            "/v1/organization/costs",
            get(|Query(q): Query<HashMap<String, String>>| async move {
                let st: i64 = q.get("start_time").unwrap().parse().unwrap();
                let en: i64 = q.get("end_time").unwrap().parse().unwrap();
                let start = OffsetDateTime::from_unix_timestamp(st).unwrap().date();
                let end = sub_days(OffsetDateTime::from_unix_timestamp(en).unwrap().date(), 1);
                let mut data = Vec::new();
                for day in date_range_inclusive(start, end) {
                    let c = openai_cents(day);
                    data.push(json!({
                        "start_time": start_of_utc_day(day).unix_timestamp(),
                        "results": [
                            { "amount": { "value": cents_to_usd_str(c[0]), "currency": "usd" }, "line_item": "gpt-5, input" },
                            { "amount": { "value": cents_to_usd_str(c[1]), "currency": "usd" }, "line_item": "gpt-5-mini, input" },
                            { "amount": { "value": cents_to_usd_str(c[2]), "currency": "usd" }, "line_item": "text-embedding-3, input" }
                        ]
                    }));
                }
                serde_json::to_string(&json!({ "data": data, "has_more": false, "next_page": null }))
                    .unwrap()
            }),
        )
        // OpenAI completions usage
        .route(
            "/v1/organization/usage/completions",
            get(|Query(q): Query<HashMap<String, String>>| async move {
                let st: i64 = q.get("start_time").unwrap().parse().unwrap();
                let en: i64 = q.get("end_time").unwrap().parse().unwrap();
                let start = OffsetDateTime::from_unix_timestamp(st).unwrap().date();
                let end = sub_days(OffsetDateTime::from_unix_timestamp(en).unwrap().date(), 1);
                let mut data = Vec::new();
                for day in date_range_inclusive(start, end) {
                    let c = openai_cents(day);
                    data.push(json!({
                        "start_time": start_of_utc_day(day).unix_timestamp(),
                        "results": [
                            { "model": "gpt-5", "input_tokens": (c[0] * 2900) as u64, "output_tokens": 0 },
                            { "model": "gpt-5-mini", "input_tokens": (c[1] * 25000) as u64, "output_tokens": 0 }
                        ]
                    }));
                }
                serde_json::to_string(&json!({ "data": data, "has_more": false, "next_page": null }))
                    .unwrap()
            }),
        )
        // OpenAI embeddings usage
        .route(
            "/v1/organization/usage/embeddings",
            get(|Query(q): Query<HashMap<String, String>>| async move {
                let st: i64 = q.get("start_time").unwrap().parse().unwrap();
                let en: i64 = q.get("end_time").unwrap().parse().unwrap();
                let start = OffsetDateTime::from_unix_timestamp(st).unwrap().date();
                let end = sub_days(OffsetDateTime::from_unix_timestamp(en).unwrap().date(), 1);
                let mut data = Vec::new();
                for day in date_range_inclusive(start, end) {
                    let c = openai_cents(day);
                    data.push(json!({
                        "start_time": start_of_utc_day(day).unix_timestamp(),
                        "results": [
                            { "model": "text-embedding-3", "input_tokens": (c[2] * 580000) as u64 }
                        ]
                    }));
                }
                serde_json::to_string(&json!({ "data": data, "has_more": false, "next_page": null }))
                    .unwrap()
            }),
        )
        // OpenRouter activity (30 published days: 2026-11-28 ..= 2026-12-27)
        .route(
            "/api/v1/activity",
            get(|| async {
                let start = Date::from_calendar_date(2026, Month::November, 28).unwrap();
                let end = Date::from_calendar_date(2026, Month::December, 27).unwrap();
                let mut data = Vec::new();
                for day in date_range_inclusive(start, end) {
                    let c = openrouter_cents(day);
                    let ds = format_date(day);
                    data.push(json!({ "date": ds, "model": "deepseek-chat", "usage": cents_to_usd_str(c[0]), "prompt_tokens": (c[0] * 40000) as u64 }));
                    data.push(json!({ "date": ds, "model": "qwen-coder", "usage": cents_to_usd_str(c[1]), "prompt_tokens": (c[1] * 34000) as u64 }));
                    data.push(json!({ "date": ds, "model": "gemini-flash", "usage": cents_to_usd_str(c[2]), "prompt_tokens": (c[2] * 73000) as u64 }));
                }
                serde_json::to_string(&json!({ "data": data })).unwrap()
            }),
        )
        // AWS Cost Explorer
        .route(
            "/",
            post(move |body: String| {
                let ds = ds_aws.clone();
                async move {
                    ds.aws_requests.fetch_add(1, Ordering::SeqCst);
                    let req: Value = serde_json::from_str(&body).unwrap();
                    let start = parse_date(req["TimePeriod"]["Start"].as_str().unwrap()).unwrap();
                    let end_excl = parse_date(req["TimePeriod"]["End"].as_str().unwrap()).unwrap();
                    let end = sub_days(end_excl, 1);
                    let mut results = Vec::new();
                    for day in date_range_inclusive(start, end) {
                        let c = aws_cents(day);
                        let next_d = day.next_day().unwrap();
                        results.push(json!({
                            "TimePeriod": { "Start": format_date(day), "End": format_date(next_d) },
                            "Estimated": true,
                            "Groups": [
                                { "Keys": ["Lightsail"], "Metrics": {
                                    "UnblendedCost": { "Amount": cents_to_usd_str(c[0]), "Unit": "USD" },
                                    "UsageQuantity": { "Amount": "24", "Unit": "hours" }
                                }},
                                { "Keys": ["S3"], "Metrics": {
                                    "UnblendedCost": { "Amount": cents_to_usd_str(c[1]), "Unit": "USD" },
                                    "UsageQuantity": { "Amount": "412", "Unit": "gb" }
                                }},
                                { "Keys": ["Route 53"], "Metrics": {
                                    "UnblendedCost": { "Amount": cents_to_usd_str(c[2]), "Unit": "USD" },
                                    "UsageQuantity": { "Amount": "3", "Unit": "zones" }
                                }}
                            ]
                        }));
                    }
                    serde_json::to_string(&json!({ "ResultsByTime": results })).unwrap()
                }
            }),
        )
        // FX (Frankfurter)
        .route(
            "/v1/{range}",
            get(move |Path(range): Path<String>| {
                let ds = ds_fx.clone();
                async move {
                    let (from, to) = range
                        .split_once("..")
                        .and_then(|(a, b)| Some((parse_date(a).ok()?, parse_date(b).ok()?)))
                        .unwrap();
                    let mut rates = serde_json::Map::new();
                    for day in date_range_inclusive(from, to) {
                        if let Some(&k) = ds.trading_k.get(&day) {
                            let scaled = 130025 + 10 * k;
                            let val_str = format!("{}.{:05}", scaled / 100000, scaled % 100000);
                            let v: Value = serde_json::from_str(&val_str).unwrap();
                            rates.insert(format_date(day), json!({ "SGD": v }));
                        }
                    }
                    serde_json::to_string(&json!({ "base": "USD", "rates": rates })).unwrap()
                }
            }),
        )
        // Yahoo Finance chart
        .route(
            "/v8/finance/chart/{symbol}",
            get(
                move |Path(symbol): Path<String>, Query(q): Query<HashMap<String, String>>| {
                    let ds = ds_yahoo.clone();
                    async move {
                        let p1: i64 = q
                            .get("period1")
                            .and_then(|s| s.parse().ok())
                            .unwrap_or_else(|| {
                                start_of_utc_day(parse_date("2026-12-19").unwrap()).unix_timestamp()
                            });
                        let p2: i64 = q
                            .get("period2")
                            .and_then(|s| s.parse().ok())
                            .unwrap_or_else(|| {
                                start_of_utc_day(parse_date("2026-12-29").unwrap()).unix_timestamp()
                            });
                        let from = OffsetDateTime::from_unix_timestamp(p1).unwrap().date();
                        let to = sub_days(OffsetDateTime::from_unix_timestamp(p2).unwrap().date(), 1);
                        let (ccy, gmtoffset, close_hr_utc) = if symbol == "D05.SI" {
                            ("SGD", 28800, 9)
                        } else {
                            ("USD", -18000, 21)
                        };
                        let qqq_hole_from = parse_date("2026-06-08").unwrap();
                        let qqq_hole_to = parse_date("2026-06-19").unwrap();

                        let mut timestamps = Vec::new();
                        let mut closes = Vec::new();
                        for day in date_range_inclusive(from, to) {
                            if symbol == "QQQ" && day >= qqq_hole_from && day <= qqq_hole_to {
                                continue;
                            }
                            if let Some(&k) = ds.trading_k.get(&day) {
                                let ts = start_of_utc_day(day).unix_timestamp() + close_hr_utc * 3600;
                                let cents = if symbol == "D05.SI" {
                                    6084 - 3 * k
                                } else {
                                    67726 - 25 * k
                                };
                                let v: Value =
                                    serde_json::from_str(&cents_to_usd_str(cents)).unwrap();
                                timestamps.push(ts);
                                closes.push(v);
                            }
                        }
                        serde_json::to_string(&json!({
                            "chart": {
                                "result": [{
                                    "meta": { "symbol": symbol, "currency": ccy, "gmtoffset": gmtoffset },
                                    "timestamp": timestamps,
                                    "indicators": { "quote": [{ "close": closes }] }
                                }],
                                "error": null
                            }
                        }))
                        .unwrap()
                    }
                },
            ),
        )
        // CoinGecko simple/price
        .route(
            "/api/v3/simple/price",
            get(|| async { r#"{"ethereum":{"usd":1522.92}}"# }),
        )
        // CoinGecko market_chart/range
        .route(
            "/api/v3/coins/{symbol}/market_chart/range",
            get(|Query(q): Query<HashMap<String, String>>| async move {
                let f_unix: i64 = q.get("from").unwrap().parse().unwrap();
                let t_unix: i64 = q.get("to").unwrap().parse().unwrap();
                let from = OffsetDateTime::from_unix_timestamp(f_unix).unwrap().date();
                let to = OffsetDateTime::from_unix_timestamp(t_unix)
                    .unwrap()
                    .date()
                    .min(parse_date("2026-12-28").unwrap());
                let dec28 = parse_date("2026-12-28").unwrap();
                let mut prices = Vec::new();
                for day in date_range_inclusive(from, to) {
                    let d = (dec28 - day).whole_days().max(0);
                    let cents = 152292 + 250 * d;
                    let v: Value = serde_json::from_str(&cents_to_usd_str(cents)).unwrap();
                    let ts_ms = (start_of_utc_day(day).unix_timestamp() + 4 * 3600) * 1000;
                    prices.push(json!([ts_ms, v]));
                }
                serde_json::to_string(&json!({ "prices": prices })).unwrap()
            }),
        )
}
