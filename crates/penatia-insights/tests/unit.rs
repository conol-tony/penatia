//! Comprehensive pure unit tests covering every bullet of Contract §6.1.

use std::collections::{BTreeMap, HashMap, HashSet};

use penatia_insights::activity::{
    GithubEventRow, GithubFacts, GithubIndex, GithubObsRow, RepoRow, event_link,
    validated_event_url,
};
use penatia_insights::csv_dbs::{CsvParseError, ParsedRow, parse_dbs_csv};
use penatia_insights::dates::{Day, Month};
use penatia_insights::digest::{ImportDigestRow, import_preview_digest, rule_preview_digest};
use penatia_insights::money::{Decimal, Money, convert_money, signed_percent_tenths};
use penatia_insights::personal::{
    BatchRow, LedgerFacts, TxRow, compute_personal, dbs_csv_coverage_info,
};
use penatia_insights::rules::{
    DupBank, DupBankKey, DupManual, DupTransition, RuleMatchType, StoredRule, find_matching_rule,
    pattern_from_merchant, plan_duplicate_changes,
};
use penatia_insights::shares::distribute_shares;
use penatia_insights::status::{
    CoverageReason, CoverageRow, CoverageState, DayClass, SourceRow, build_coverage, classify_day,
    derive_source_status,
};
use penatia_insights::types::{
    BudgetState, CiState, CreateTransactionRequest, DayBasis, DayState, Envelope, ErrorKind,
    ExcludeReason, Flag, HoldingKind, PatchField, PatchTransactionRequest, ProvisionalReason,
    RunResult, SourceKind, Status, TodayClock, WealthCcy, WealthScope,
};
use penatia_insights::wealth::{AccountRow, HoldingRow, SnapshotRow, WealthFacts, compute_wealth};
use penatia_insights::work::{
    ScheduledBill, WorkFacts, WorkObsRow, compute_budget_state, compute_work,
};

const T_MS: i64 = 1_798_420_320_000; // 2026-12-28T01:12:00Z

fn today_t() -> TodayClock {
    TodayClock {
        utc: Day::parse("2026-12-28").unwrap(),
        local: Day::parse("2026-12-28").unwrap(),
        utc_offset_minutes: 480,
    }
}

fn empty_envelope(today: TodayClock) -> Envelope {
    Envelope {
        as_of: T_MS,
        today,
        sources: Vec::new(),
        errors: BTreeMap::new(),
    }
}

fn base_source_row(id: &str, kind: SourceKind) -> SourceRow {
    SourceRow {
        id: id.to_owned(),
        name: id.to_owned(),
        kind,
        sort: 1,
        configured: true,
        interval_s: 3600,
        lag_s: 0,
        day_basis: DayBasis::Utc,
        estimated: false,
        note: None,
        last_attempt_at: Some(T_MS - 60_000),
        last_success_at: Some(T_MS - 60_000),
        last_failure_at: None,
        last_incomplete_at: None,
        next_attempt_at: Some(T_MS + 3_540_000),
        data_as_of: Some(T_MS - 60_000),
        covered_through: Some(Day::parse("2026-12-28").unwrap()),
        last_error_kind: None,
        last_error_status: None,
        last_error: None,
    }
}

// ============================================================================
// 1. Source status rule (every row of Contract §2.2 label table)
// ============================================================================

#[test]
fn status_rule_covers_every_label_table_row() {
    let today = today_t();
    let d28 = Day::parse("2026-12-28").unwrap();

    // 1. not_configured
    let mut r = base_source_row("github", SourceKind::Activity);
    r.configured = false;
    assert_eq!(
        derive_source_status(&r, None, today, T_MS).status,
        Status::NotConfigured
    );

    // 2. never attempted -> partial + awaiting (all three outcome times null)
    let mut r = base_source_row("github", SourceKind::Activity);
    r.last_attempt_at = None;
    r.last_success_at = None;
    r.last_failure_at = None;
    r.last_incomplete_at = None;
    r.covered_through = None;
    let s = derive_source_status(&r, None, today, T_MS);
    assert_eq!(s.status, Status::Partial);
    assert!(s.flags.contains(&Flag::Awaiting));

    // 3. first attempt was incomplete -> partial + incomplete (NOT awaiting!)
    let mut r = base_source_row("github", SourceKind::Activity);
    r.last_success_at = None;
    r.last_failure_at = None;
    r.last_incomplete_at = Some(T_MS - 60_000);
    let s = derive_source_status(&r, None, today, T_MS);
    assert_eq!(s.status, Status::Partial);
    assert!(s.flags.contains(&Flag::Incomplete));
    assert!(!s.flags.contains(&Flag::Awaiting));

    // 4. first failure -> error
    let mut r = base_source_row("github", SourceKind::Activity);
    r.last_success_at = None;
    r.last_failure_at = Some(T_MS - 60_000);
    r.last_error_kind = Some(ErrorKind::Network);
    let s = derive_source_status(&r, None, today, T_MS);
    assert_eq!(s.status, Status::Error);

    // 5. failure then success -> cleared (current)
    let mut r = base_source_row("github", SourceKind::Activity);
    r.last_failure_at = Some(T_MS - 120_000);
    r.last_success_at = Some(T_MS - 60_000);
    let s = derive_source_status(
        &r,
        Some(CoverageRow {
            day: d28,
            state: CoverageState::Complete,
            fetched_at: T_MS - 60_000,
        }),
        today,
        T_MS,
    );
    assert_eq!(s.status, Status::Current);
    assert!(s.error.is_none());

    // 6. successful response declaring incomplete results -> partial + incomplete
    let mut r = base_source_row("github", SourceKind::Activity);
    r.last_success_at = Some(T_MS - 120_000);
    r.last_incomplete_at = Some(T_MS - 60_000);
    let s = derive_source_status(
        &r,
        Some(CoverageRow {
            day: d28,
            state: CoverageState::Partial(CoverageReason::Incomplete),
            fetched_at: T_MS - 60_000,
        }),
        today,
        T_MS,
    );
    assert_eq!(s.status, Status::Partial);
    assert!(s.flags.contains(&Flag::Incomplete));

    // 7. stale by age (> 2*interval + lag)
    let mut r = base_source_row("aws", SourceKind::Work);
    r.interval_s = 86_400;
    r.estimated = true;
    r.last_success_at = Some(T_MS - 49 * 3600 * 1000);
    let s = derive_source_status(&r, None, today, T_MS);
    assert_eq!(s.status, Status::Stale);
    assert!(s.flags.contains(&Flag::Estimated));

    // 8. settling, pending, open
    let r = base_source_row("anthropic", SourceKind::Work);
    let s_set = derive_source_status(
        &r,
        Some(CoverageRow {
            day: d28,
            state: CoverageState::Partial(CoverageReason::Settling),
            fetched_at: T_MS,
        }),
        today,
        T_MS,
    );
    assert_eq!(s_set.status, Status::Partial);
    assert!(s_set.flags.contains(&Flag::Settling));

    let s_pen = derive_source_status(
        &r,
        Some(CoverageRow {
            day: d28,
            state: CoverageState::Partial(CoverageReason::Pending),
            fetched_at: T_MS,
        }),
        today,
        T_MS,
    );
    assert_eq!(s_pen.status, Status::Partial);
    assert!(s_pen.flags.contains(&Flag::Pending));

    let s_op = derive_source_status(
        &r,
        Some(CoverageRow {
            day: d28,
            state: CoverageState::Partial(CoverageReason::Open),
            fetched_at: T_MS,
        }),
        today,
        T_MS,
    );
    assert_eq!(s_op.status, Status::Current);
    assert!(s_op.flags.contains(&Flag::Open));
}

// ============================================================================
// 2. Coverage 7-row precedence table & row-order conflict resolution (§2.2)
// ============================================================================

#[test]
fn coverage_precedence_all_seven_rows_and_conflict_order() {
    let today = Day::parse("2026-12-28").unwrap();
    let yest = Day::parse("2026-12-27").unwrap();
    let old = Day::parse("2026-12-20").unwrap();

    let src_ok = derive_source_status(
        &base_source_row("github", SourceKind::Activity),
        None,
        today_t(),
        T_MS,
    );
    let cov = |day, state| {
        Some(CoverageRow {
            day,
            state,
            fetched_at: T_MS,
        })
    };

    // Row 1 (missing) beats effective_incomplete AND estimated
    let r1 = classify_day(&src_ok, 0, today, old, None, true, true);
    assert_eq!(r1.state, DayState::Missing);
    assert_eq!(r1.class, DayClass::Gap(ExcludeReason::Missing));
    assert!(!r1.counts_for_activity);

    // Row 2: effective_incomplete beats Complete + estimated
    let r2a = classify_day(
        &src_ok,
        0,
        today,
        yest,
        cov(yest, CoverageState::Complete),
        true,
        true,
    );
    assert_eq!(r2a.state, DayState::Incomplete);
    assert_eq!(r2a.class, DayClass::Gap(ExcludeReason::Incomplete));
    assert!(!r2a.counts_for_activity);

    // Row 2: open on yesterday (outside lag window) -> Incomplete
    let r2b = classify_day(
        &src_ok,
        0,
        today,
        yest,
        cov(yest, CoverageState::Partial(CoverageReason::Open)),
        false,
        false,
    );
    assert_eq!(r2b.state, DayState::Incomplete);
    assert!(!r2b.counts_for_activity);

    // Row 2: pending outside lag window -> Incomplete
    let r2c = classify_day(
        &src_ok,
        0,
        today,
        old,
        cov(old, CoverageState::Partial(CoverageReason::Pending)),
        false,
        false,
    );
    assert_eq!(r2c.state, DayState::Incomplete);

    // Row 3: pending inside lag window
    let r3 = classify_day(
        &src_ok,
        86_400,
        today,
        today,
        cov(today, CoverageState::Partial(CoverageReason::Pending)),
        false,
        false,
    );
    assert_eq!(r3.state, DayState::Pending);
    assert_eq!(r3.class, DayClass::Pending);
    assert!(!r3.include_stored_value);

    // Row 4: settling inside lag window
    let r4 = classify_day(
        &src_ok,
        86_400,
        today,
        today,
        cov(today, CoverageState::Partial(CoverageReason::Settling)),
        false,
        false,
    );
    assert_eq!(r4.state, DayState::Settling);
    assert_eq!(r4.class, DayClass::Provisional(ProvisionalReason::Settling));
    assert!(r4.include_stored_value);

    // Row 5: open on source_today -> counts_for_activity=true, absent_is_zero=false
    let r5 = classify_day(
        &src_ok,
        0,
        today,
        today,
        cov(today, CoverageState::Partial(CoverageReason::Open)),
        false,
        false,
    );
    assert_eq!(r5.state, DayState::Open);
    assert!(r5.counts_for_activity);
    assert!(!r5.absent_is_zero);

    // Row 6: complete + estimated
    let r6 = classify_day(
        &src_ok,
        0,
        today,
        yest,
        cov(yest, CoverageState::Complete),
        true,
        false,
    );
    assert_eq!(r6.state, DayState::Estimated);
    assert_eq!(r6.class, DayClass::Covered { estimated: true });
    assert!(r6.counts_for_activity);
    assert!(!r6.absent_is_zero);

    // Row 7: complete non-estimated
    let r7 = classify_day(
        &src_ok,
        0,
        today,
        yest,
        cov(yest, CoverageState::Complete),
        false,
        false,
    );
    assert_eq!(r7.state, DayState::Complete);
    assert_eq!(r7.class, DayClass::Covered { estimated: false });
    assert!(r7.counts_for_activity);
    assert!(r7.absent_is_zero);

    // Coverage aggregation reports isolated missing day in `excludes`
    let cov_agg = build_coverage(&[(&src_ok, &[(old, r1), (yest, r7)])]);
    assert!(cov_agg.partial);
    assert_eq!(cov_agg.excludes.len(), 1);
    assert_eq!(cov_agg.excludes[0].from, Some(old));
    assert_eq!(cov_agg.excludes[0].to, Some(old));
}

// ============================================================================
// 3. Activity: gap, new-repo, open day, streak, CI states, event links
// ============================================================================

#[test]
fn activity_gap_new_repo_streaks_ci_and_event_links() {
    let today = Day::parse("2026-12-28").unwrap();
    let d27 = Day::parse("2026-12-27").unwrap();
    let d26 = Day::parse("2026-12-26").unwrap();

    let gh_src = derive_source_status(
        &base_source_row("github", SourceKind::Activity),
        Some(CoverageRow {
            day: today,
            state: CoverageState::Partial(CoverageReason::Open),
            fetched_at: T_MS - 300_000,
        }),
        today_t(),
        T_MS,
    );

    // Case A: Verified empty CI days -> CiState::NoRuns; open day counts in streak
    let mut cov_map = HashMap::new();
    for d in Day::range_inclusive(today.sub_days(6), d27) {
        cov_map.insert(
            d,
            CoverageRow {
                day: d,
                state: CoverageState::Complete,
                fetched_at: T_MS - 300_000,
            },
        );
    }
    cov_map.insert(
        today,
        CoverageRow {
            day: today,
            state: CoverageState::Partial(CoverageReason::Open),
            fetched_at: T_MS - 300_000,
        },
    );
    let obs = vec![
        GithubObsRow {
            metric: "commits".to_owned(),
            entity: "fixture/a".to_owned(),
            day: d27,
            value: 2,
        },
        GithubObsRow {
            metric: "commits".to_owned(),
            entity: "fixture/a".to_owned(),
            day: today,
            value: 1,
        },
        GithubObsRow {
            metric: "additions".to_owned(),
            entity: "fixture/a".to_owned(),
            day: today,
            value: 10,
        },
        GithubObsRow {
            metric: "deletions".to_owned(),
            entity: "fixture/a".to_owned(),
            day: today,
            value: 2,
        },
        GithubObsRow {
            metric: "reviews".to_owned(),
            entity: "fixture/a".to_owned(),
            day: today,
            value: 0,
        },
    ];
    let mut last_commit = HashMap::new();
    last_commit.insert("fixture/a".to_owned(), today);
    let facts = GithubFacts {
        source: gh_src.clone(),
        lag_s: 0,
        repos: vec![RepoRow {
            id: "fixture/a".to_owned(),
            name: "a".to_owned(),
            slot: Some(1),
            hidden: false,
            added_at: T_MS - 86_400_000 * 30,
        }],
        coverage: cov_map.clone(),
        observations: obs.clone(),
        events: vec![
            // skipped CI run is ignored; leaves NoRuns
            GithubEventRow {
                external_id: "run:1".to_owned(),
                kind: "ci_run".to_owned(),
                entity: "fixture/a".to_owned(),
                occurred_at: T_MS - 86_400_000,
                title: String::new(),
                url: Some("https://github.com/fixture/a/actions/runs/1".to_owned()),
                attrs: serde_json::json!({"conclusion":"skipped","workflow":"ci","run_number":1,"duration_s":0}),
            },
        ],
        last_commit_by_repo: last_commit,
    };
    let out = GithubIndex::new(&facts, today)
        .build_activity(empty_envelope(today_t()), "7d", None)
        .unwrap();
    assert_eq!(out.summary.as_ref().unwrap().commits.value, Some(3));
    assert_eq!(out.summary.as_ref().unwrap().streak.current, Some(2));
    assert!(!out.summary.as_ref().unwrap().streak.current_unconfirmed);
    assert_eq!(out.ci.as_ref().unwrap().state, CiState::NoRuns);

    // Case B1: fully covered span with 1 passed + 1 timed_out -> timed_out counts as failed (50%)
    let mut facts_to = facts.clone();
    facts_to.events.push(GithubEventRow {
        external_id: "run:2".to_owned(),
        kind: "ci_run".to_owned(),
        entity: "fixture/a".to_owned(),
        occurred_at: T_MS - 86_400_000,
        title: String::new(),
        url: Some("https://github.com/fixture/a/actions/runs/2".to_owned()),
        attrs: serde_json::json!({"conclusion":"timed_out","workflow":"ci","run_number":2,"duration_s":60}),
    });
    facts_to.events.push(GithubEventRow {
        external_id: "run:3".to_owned(),
        kind: "ci_run".to_owned(),
        entity: "fixture/a".to_owned(),
        occurred_at: T_MS - 86_400_000 - 1_000,
        title: String::new(),
        url: Some("https://github.com/fixture/a/actions/runs/3".to_owned()),
        attrs: serde_json::json!({"conclusion":"success","workflow":"ci","run_number":3,"duration_s":30}),
    });
    let out_to = GithubIndex::try_new(&facts_to, today)
        .unwrap()
        .build_activity(empty_envelope(today_t()), "7d", None)
        .unwrap();
    let ci_to = out_to.ci.as_ref().unwrap();
    assert_eq!(ci_to.state, CiState::Ok);
    assert_eq!(ci_to.passed, Some(1));
    assert_eq!(ci_to.failed, Some(1));
    assert_eq!(ci_to.pass_rate, Some(50));
    let runs_to = out_to.latest_runs.as_ref().unwrap();
    assert_eq!(runs_to.len(), 2);
    assert_eq!(runs_to[0].result, RunResult::Failed);
    assert!(runs_to[0].timed_out);

    // Case B2: gap on d26 makes commits null & CI PartialCoverage & streak unconfirmed
    let mut cov_gap = cov_map.clone();
    cov_gap.remove(&d26);
    let mut facts_gap = facts_to.clone();
    facts_gap.coverage = cov_gap;
    let out_gap = GithubIndex::new(&facts_gap, today)
        .build_activity(empty_envelope(today_t()), "7d", None)
        .unwrap();
    assert_eq!(out_gap.summary.as_ref().unwrap().commits.value, None);
    assert_eq!(out_gap.ci.as_ref().unwrap().state, CiState::PartialCoverage);
    assert_eq!(out_gap.ci.as_ref().unwrap().failed, None); // suppressed by partial coverage
    assert!(out_gap.summary.as_ref().unwrap().streak.current_unconfirmed);

    // Case C: new-repo added after fetched_at -> covered days become Incomplete, missing day stays Missing!
    let mut facts_nr = facts_gap.clone();
    facts_nr.repos.push(RepoRow {
        id: "fixture/new".to_owned(),
        name: "new".to_owned(),
        slot: Some(2),
        hidden: false,
        added_at: T_MS, // after fetched_at (T_MS - 300_000)
    });
    let out_nr = GithubIndex::new(&facts_nr, today)
        .build_activity(empty_envelope(today_t()), "7d", None)
        .unwrap();
    let hm = out_nr.heatmap.as_ref().unwrap();
    let idx_d26 = d26.days_since(hm.from) as usize;
    let idx_d27 = d27.days_since(hm.from) as usize;
    assert_eq!(
        hm.states[idx_d26],
        DayState::Missing,
        "missing must stay missing"
    );
    assert_eq!(
        hm.states[idx_d27],
        DayState::Incomplete,
        "covered day before new repo -> incomplete"
    );
    assert_eq!(out_nr.ci.as_ref().unwrap().state, CiState::NoCoverage);

    // Canonical event_link positive & negative
    assert_eq!(
        event_link(
            "github",
            "fixture/a",
            "pull_request",
            "pr:F1",
            &serde_json::json!({"number": 7})
        ),
        Some("https://github.com/fixture/a/pull/7".to_owned())
    );
    assert_eq!(
        event_link(
            "github",
            "fixture/a",
            "ci_run",
            "run:12345",
            &serde_json::json!({})
        ),
        Some("https://github.com/fixture/a/actions/runs/12345".to_owned())
    );
    assert_eq!(
        event_link(
            "github",
            "fixture/a",
            "pull_request",
            "pr:F1",
            &serde_json::json!({"number": 0})
        ),
        None
    );
    assert_eq!(
        event_link(
            "github",
            "fixture/a",
            "ci_run",
            "run:012",
            &serde_json::json!({})
        ),
        None
    );
    assert_eq!(
        event_link(
            "github",
            "../evil",
            "ci_run",
            "run:12",
            &serde_json::json!({})
        ),
        None
    );
}

// ============================================================================
// 4. Work: projection days 1-5, credits, sub-cent split, usage sum vs level
// ============================================================================

#[test]
fn work_projection_days_credits_subcent_and_usage() {
    // Helper to build minimal WorkFacts for a given day of month
    let make_work = |today_str: &str, mode: &str| {
        let today = Day::parse(today_str).unwrap();
        let clock = TodayClock {
            utc: today,
            local: today,
            utc_offset_minutes: 480,
        };
        let ids = ["anthropic", "openai", "openrouter", "aws", "fixed"];
        let mut sources = Vec::new();
        let mut coverage = HashMap::new();
        for &id in &ids {
            let mut sr = base_source_row(id, SourceKind::Work);
            sr.covered_through = Some(today);
            let s = derive_source_status(
                &sr,
                Some(CoverageRow {
                    day: today,
                    state: CoverageState::Complete,
                    fetched_at: T_MS,
                }),
                clock,
                T_MS,
            );
            sources.push((s, 0));
            for d in Day::range_inclusive(today.month().first_day(), today) {
                coverage.insert(
                    (id.to_owned(), d),
                    CoverageRow {
                        day: d,
                        state: CoverageState::Complete,
                        fetched_at: T_MS,
                    },
                );
            }
        }
        let mut observations = Vec::new();
        let d1 = today.month().first_day();
        if mode == "credit" {
            observations.push(WorkObsRow {
                source: "anthropic".to_owned(),
                metric: "cost".to_owned(),
                entity: "claude-opus".to_owned(),
                day: d1,
                value_text: "-5.00".to_owned(),
                unit: "USD".to_owned(),
                estimated: false,
            });
        } else if mode == "subcent" {
            // Real sub-cent split through compute_work: three entities at 0.004 on d1
            for ent in ["ent-a", "ent-b", "ent-c"] {
                observations.push(WorkObsRow {
                    source: "openai".to_owned(),
                    metric: "cost".to_owned(),
                    entity: ent.to_owned(),
                    day: d1,
                    value_text: "0.004".to_owned(),
                    unit: "USD".to_owned(),
                    estimated: false,
                });
            }
        } else {
            for d in Day::range_inclusive(d1, today.sub_days(1)) {
                observations.push(WorkObsRow {
                    source: "aws".to_owned(),
                    metric: "cost".to_owned(),
                    entity: "Lightsail".to_owned(),
                    day: d,
                    value_text: "1.00".to_owned(),
                    unit: "USD".to_owned(),
                    estimated: false,
                });
                observations.push(WorkObsRow {
                    source: "aws".to_owned(),
                    metric: "usage".to_owned(),
                    entity: "Lightsail".to_owned(),
                    day: d,
                    value_text: "24".to_owned(),
                    unit: "hours".to_owned(),
                    estimated: false,
                });
                observations.push(WorkObsRow {
                    source: "aws".to_owned(),
                    metric: "cost".to_owned(),
                    entity: "S3".to_owned(),
                    day: d,
                    value_text: "0.50".to_owned(),
                    unit: "USD".to_owned(),
                    estimated: false,
                });
                observations.push(WorkObsRow {
                    source: "aws".to_owned(),
                    metric: "level".to_owned(),
                    entity: "S3".to_owned(),
                    day: d,
                    value_text: "412".to_owned(),
                    unit: "gb".to_owned(),
                    estimated: false,
                });
            }
        }
        let scheduled_bills = vec![ScheduledBill {
            bill_id: "future-bill".to_owned(),
            name: "Future Bill".to_owned(),
            day: Day::parse("2026-12-20").unwrap(),
            amount: Money(1000),
        }];
        let facts = WorkFacts {
            sources,
            coverage,
            observations,
            budgets: HashMap::new(),
            scheduled_bills,
            latest_fx: None,
            github_configured: false,
            github_month_merged_prs: None,
        };
        compute_work(&facts, empty_envelope(clock), today, "mtd", true).unwrap()
    };

    // Real sub-cent split through production compute_work path (Finding 17 / Fable 11)
    let sub = make_work("2026-12-10", "subcent");
    let oai = sub
        .response
        .providers
        .iter()
        .find(|p| p.id == "openai")
        .unwrap();
    assert_eq!(oai.parts.len(), 3);
    for p in &oai.parts {
        assert_eq!(p.spent, Some(Money::ZERO));
    }
    assert_eq!(oai.spent, Some(Money::ZERO));

    // Projection hidden on day 5
    let day5 = make_work("2026-12-05", "normal");
    assert_eq!(day5.response.month.projection, None);

    // Projection shown on day 6 with exact arithmetic:
    // 5 settled days * $1.50/day = $7.50 -> 750 * 31 / 5 = 4650 cents + $10.00 scheduled bill = 5650 cents.
    let day6 = make_work("2026-12-06", "normal");
    let proj = day6.response.month.projection.as_ref().unwrap();
    assert_eq!(proj.amount, Money(5650));
    assert!(!proj.partial);
    let aws = day6
        .response
        .providers
        .iter()
        .find(|p| p.id == "aws")
        .unwrap();
    assert_eq!(aws.projection, Some(Money(4650)));
    assert_eq!(aws.budget_state, BudgetState::NoBudget);
    let ls = aws.parts.iter().find(|p| p.id == "Lightsail").unwrap();
    assert_eq!(ls.usage.as_ref().unwrap().value, "120");
    let s3 = aws.parts.iter().find(|p| p.id == "S3").unwrap();
    assert_eq!(s3.usage.as_ref().unwrap().value, "412");

    // Credit gives share: None when total is not positive
    let cred = make_work("2026-12-10", "credit");
    let anth = cred
        .response
        .providers
        .iter()
        .find(|p| p.id == "anthropic")
        .unwrap();
    assert_eq!(anth.spent, Some(Money(-500)));
    assert_eq!(anth.parts[0].share, None);

    // Budget states on unrounded amounts
    assert_eq!(
        compute_budget_state(Some(Money(9960)), Some(Money(10000)), false),
        BudgetState::Near
    );
    assert_eq!(
        compute_budget_state(Some(Money(10000)), Some(Money(10000)), false),
        BudgetState::At
    );
    assert_eq!(
        compute_budget_state(Some(Money(10001)), Some(Money(10000)), false),
        BudgetState::Over
    );
    assert_eq!(
        compute_budget_state(Some(Money(5000)), None, false),
        BudgetState::NoBudget
    );
}

// ============================================================================
// 5. Shares, CSV, Rules, Personal refund/transfer/income, and Digest drift
// ============================================================================

#[test]
fn shares_csv_rules_personal_and_digest_drift() {
    // Shares sum to 100.0
    let s = distribute_shares(&[Some(1), Some(1), Some(1)], 1000);
    assert_eq!(
        s,
        vec![
            Some("33.4".to_owned()),
            Some("33.3".to_owned()),
            Some("33.3".to_owned())
        ]
    );
    assert_eq!(
        distribute_shares(&[Some(0), Some(0)], 1000),
        vec![None, None]
    );

    // CSV: BOM, CRLF, both date formats, quoted comma, >2 decimals rejected, unknown layout
    let csv = "\u{feff}Transaction Date,Reference,Debit Amount,Credit Amount,Transaction Ref1,Transaction Ref2,Transaction Ref3\r\n\
               20 Dec 2026,POS,12.34,,\"Cafe, Orchard\",,\r\n\
               2026-12-21,POS,5.00,,Kopitiam,,\r\n\
               2026-12-21,POS,5.00,,Kopitiam,,\r\n\
               2026-12-22,POS,1.234,,Bad Decimals,,\r\n";
    let rows = parse_dbs_csv("dbs-savings", csv.as_bytes()).unwrap();
    assert_eq!(rows.len(), 4);
    assert!(
        matches!(&rows[0], ParsedRow::Valid { merchant, amount, .. } if merchant == "Cafe, Orchard" && *amount == Money(-1234))
    );
    // Two identical coffees have DISTINCT fingerprints (occ 1 vs occ 2)
    let (fp1, fp2) = match (&rows[1], &rows[2]) {
        (ParsedRow::Valid { fingerprint: a, .. }, ParsedRow::Valid { fingerprint: b, .. }) => {
            (a, b)
        }
        _ => panic!("expected two valid coffees"),
    };
    assert_ne!(fp1, fp2);
    assert!(matches!(&rows[3], ParsedRow::Rejected { .. }));

    // Unknown layout lists columns found
    let err = parse_dbs_csv("dbs-savings", b"ColA,ColB,ColC\n1,2,3\n").unwrap_err();
    assert_eq!(
        err,
        CsvParseError::UnknownLayout {
            columns_found: vec!["ColA".to_owned(), "ColB".to_owned(), "ColC".to_owned()],
            columns_required: vec![
                "Transaction Date".to_owned(),
                "Reference".to_owned(),
                "Debit Amount".to_owned(),
                "Credit Amount".to_owned(),
            ],
        }
    );

    // Rule precedence: lowest priority wins; pattern derivation strips trailing number
    assert_eq!(pattern_from_merchant("SQ *KIOSK 0174"), "SQ *KIOSK");
    assert_eq!(pattern_from_merchant("1234"), "1234");
    let rules = vec![
        StoredRule {
            id: 2,
            priority: 20,
            match_type: RuleMatchType::Contains,
            pattern: "GRAB".to_owned(),
            pattern_key: "GRAB".to_owned(),
            category: Some("Shopping".to_owned()),
            flow: None,
            enabled: true,
        },
        StoredRule {
            id: 1,
            priority: 5,
            match_type: RuleMatchType::Contains,
            pattern: "GRAB".to_owned(),
            pattern_key: "GRAB".to_owned(),
            category: Some("Transport".to_owned()),
            flow: None,
            enabled: true,
        },
    ];
    assert_eq!(
        find_matching_rule(&rules, "Grab ride")
            .unwrap()
            .category
            .as_deref(),
        Some("Transport")
    );

    // Personal: refund reduces category, transfer & work excluded, income_recorded shown while income null
    let today = Day::parse("2026-12-28").unwrap();
    let facts = LedgerFacts {
        batches: vec![BatchRow {
            id: 1,
            account: "dbs-savings".to_owned(),
            period_from: Some(Day::parse("2026-12-01").unwrap()),
            period_to: Some(Day::parse("2026-12-26").unwrap()),
            imported_at: T_MS,
        }],
        transactions: vec![
            TxRow {
                id: 1,
                version: 1,
                account: "dbs-savings".to_owned(),
                booked_on: Day::parse("2026-12-10").unwrap(),
                amount: Money(-10000),
                ccy: "SGD".to_owned(),
                description: "Shop".to_owned(),
                merchant: "Shop".to_owned(),
                category: Some("Shopping".to_owned()),
                category_by: Some("manual".to_owned()),
                rule_pattern: None,
                flow: "spend".to_owned(),
                origin: "csv".to_owned(),
                status: "posted".to_owned(),
                duplicate_of: None,
                note: String::new(),
            },
            TxRow {
                id: 2,
                version: 1,
                account: "dbs-savings".to_owned(),
                booked_on: Day::parse("2026-12-11").unwrap(),
                amount: Money(2500),
                ccy: "SGD".to_owned(),
                description: "Shop Refund".to_owned(),
                merchant: "Shop".to_owned(),
                category: Some("Shopping".to_owned()),
                category_by: Some("manual".to_owned()),
                rule_pattern: None,
                flow: "spend".to_owned(),
                origin: "csv".to_owned(),
                status: "posted".to_owned(),
                duplicate_of: None,
                note: String::new(),
            },
            TxRow {
                id: 3,
                version: 1,
                account: "dbs-savings".to_owned(),
                booked_on: Day::parse("2026-12-12").unwrap(),
                amount: Money(-50000),
                ccy: "SGD".to_owned(),
                description: "Card".to_owned(),
                merchant: "Card".to_owned(),
                category: None,
                category_by: None,
                rule_pattern: None,
                flow: "transfer".to_owned(),
                origin: "csv".to_owned(),
                status: "posted".to_owned(),
                duplicate_of: None,
                note: String::new(),
            },
            TxRow {
                id: 4,
                version: 1,
                account: "dbs-savings".to_owned(),
                booked_on: Day::parse("2026-12-12").unwrap(),
                amount: Money(-3000),
                ccy: "SGD".to_owned(),
                description: "API".to_owned(),
                merchant: "API".to_owned(),
                category: None,
                category_by: None,
                rule_pattern: None,
                flow: "work".to_owned(),
                origin: "csv".to_owned(),
                status: "posted".to_owned(),
                duplicate_of: None,
                note: String::new(),
            },
            TxRow {
                id: 5,
                version: 1,
                account: "dbs-savings".to_owned(),
                booked_on: Day::parse("2026-12-24").unwrap(),
                amount: Money(500000),
                ccy: "SGD".to_owned(),
                description: "Salary".to_owned(),
                merchant: "Salary".to_owned(),
                category: None,
                category_by: None,
                rule_pattern: None,
                flow: "income".to_owned(),
                origin: "csv".to_owned(),
                status: "posted".to_owned(),
                duplicate_of: None,
                note: String::new(),
            },
        ],
        decisions: Vec::new(),
        categories: vec!["Shopping".to_owned()],
        budget: None,
        meta: None,
    };
    let pers = compute_personal(
        &facts,
        empty_envelope(today_t()),
        today,
        Month::parse("2026-12").unwrap(),
    )
    .unwrap();
    assert_eq!(pers.response.summary.spent, Some(Money(7500))); // 100 - 25 refund; transfer & work excluded
    assert_eq!(pers.response.summary.income, None); // through 26 Dec < 28 Dec
    assert_eq!(pers.response.summary.after_spending, None);
    assert_eq!(pers.response.summary.income_recorded, Some(Money(500000)));
    assert_eq!(pers.response.categories[0].matched, None); // no previous month -> matched is None
    // Income row has counted = true per §2.3 while transfer/work have counted = false
    let salary_wire = pers
        .response
        .transactions
        .iter()
        .find(|t| t.merchant == "Salary")
        .unwrap();
    assert!(salary_wire.counted);
    let transfer_wire = pers
        .response
        .transactions
        .iter()
        .find(|t| t.merchant == "Card")
        .unwrap();
    assert!(!transfer_wire.counted);
    let work_wire = pers
        .response
        .transactions
        .iter()
        .find(|t| t.merchant == "API")
        .unwrap();
    assert!(!work_wire.counted);

    // Preview digest changes on version change, rule/flow/category change, duplicate pairing change, coverage change
    let rd1 = rule_preview_digest("CAFE", "Dining", None, &[(10, 1)]);
    let rd2 = rule_preview_digest("CAFE", "Dining", None, &[(10, 2)]);
    assert_ne!(rd1, rd2, "version change must change rule preview digest");

    let base_cov = vec![(
        Month::parse("2026-12").unwrap(),
        Some(Day::parse("2026-12-28").unwrap()),
    )];
    let other_cov = vec![(
        Month::parse("2026-12").unwrap(),
        Some(Day::parse("2026-12-26").unwrap()),
    )];
    let per = Some((
        Day::parse("2026-12-24").unwrap(),
        Day::parse("2026-12-28").unwrap(),
    ));
    let row_a = ImportDigestRow {
        line: 2,
        result: "new",
        fingerprint: Some("fp1".to_owned()),
        flow: Some("spend".to_owned()),
        category: Some("Dining".to_owned()),
        rule_id: Some(1),
        manual_id: None,
        manual_version: None,
    };
    let mut row_cat = row_a.clone();
    row_cat.category = Some("Shopping".to_owned());
    row_cat.rule_id = Some(2);
    let mut row_dup = row_a.clone();
    row_dup.result = "new_manual_match";
    row_dup.manual_id = Some(99);
    row_dup.manual_version = Some(1);

    let id1 = import_preview_digest(
        "sha",
        "dbs-savings",
        per,
        true,
        &base_cov,
        std::slice::from_ref(&row_a),
    );
    let id_cat = import_preview_digest("sha", "dbs-savings", per, true, &base_cov, &[row_cat]);
    let id_dup = import_preview_digest("sha", "dbs-savings", per, true, &base_cov, &[row_dup]);
    let id_cov = import_preview_digest("sha", "dbs-savings", per, true, &other_cov, &[row_a]);
    assert_ne!(
        id1, id_cat,
        "category/rule change must change import digest"
    );
    assert_ne!(
        id1, id_dup,
        "duplicate pairing change must change import digest"
    );
    assert_ne!(id1, id_cov, "coverage change must change import digest");
}

// ============================================================================
// 6. Wealth: three change anchors with 5-day walk-back (and null past 5 days)
// ============================================================================

#[test]
fn wealth_change_anchors_five_day_walkback_and_null_limit() {
    let today = Day::parse("2026-12-28").unwrap();
    let d_day_wb = Day::parse("2026-12-22").unwrap(); // 5 days before 27 Dec (max walk-back!)
    let d_month_wb = Day::parse("2026-11-26").unwrap(); // 4 days before 30 Nov (inside limit)
    let d_year_too_far = Day::parse("2025-12-25").unwrap(); // 6 days before 31 Dec 2025 (past 5-day limit -> null!)

    let snap = |day, cents| SnapshotRow {
        day,
        holding_id: "sgd".to_owned(),
        value_native: Some(Money(cents)),
        ccy: "SGD".to_owned(),
        usd_sgd: None,
        fx_day: None,
        input_day: Some(day),
        state: "ok".to_owned(),
    };
    let facts = WealthFacts {
        accounts: vec![AccountRow {
            id: "a1".to_owned(),
            name: "Cash".to_owned(),
            sort: 1,
        }],
        holdings: vec![HoldingRow {
            id: "sgd".to_owned(),
            account_id: "a1".to_owned(),
            name: "SGD".to_owned(),
            class: "cash".to_owned(),
            ccy: "SGD".to_owned(),
            liquid: true,
            kind: HoldingKind::Manual,
            symbol: None,
            price_source: None,
            sort: 1,
            opened_on: Day::parse("2025-01-01").unwrap(),
            closed_on: None,
        }],
        snapshots: vec![
            snap(d_year_too_far, 80000),
            snap(d_month_wb, 90000),
            snap(d_day_wb, 95000),
            snap(today, 100000),
        ],
        positions_today: HashMap::new(),
        valuations: Vec::new(),
    };

    let res = compute_wealth(
        &facts,
        empty_envelope(today_t()),
        today,
        "12m",
        WealthCcy::Sgd,
        WealthScope::All,
    )
    .unwrap();
    let ch = res.response.changes.as_ref().unwrap();
    assert_eq!(ch.day.since, Some(d_day_wb));
    assert_eq!(ch.day.amount, Some(Money(5000)));
    assert_eq!(ch.month.since, Some(d_month_wb));
    assert_eq!(ch.month.amount, Some(Money(10000)));
    // 6 days before 2025-12-31 exceeds the 5-day walk-back -> null
    assert_eq!(ch.year.since, None);
    assert_eq!(ch.year.amount, None);
    assert_eq!(ch.year.percent, None);
}

// ============================================================================
// 7. Contract §8.5 CSV SHA-256, preview digests, and pattern/merchant_key checks
// ============================================================================

const CLEAN_CSV: &str = "\
Transaction Date,Reference,Debit Amount,Credit Amount,Transaction Ref1,Transaction Ref2,Transaction Ref3
26 Dec 2026,POS,64.85,,NTUC FairPrice,,
26 Dec 2026,ICT,128.00,,PAYNOW 8841 LIM,,
25 Dec 2026,POS,18.40,,Grab ride,,
25 Dec 2026,POS,186.20,,Burnt Ends,,
24 Dec 2026,POS,19.90,,SQ *KIOSK 0291,,
28 Dec 2026,POS,32.90,,SHOPEE SG,,
27 Dec 2026,POS,14.60,,Grab ride,,
27 Dec 2026,POS,8.40,,Ya Kun Kaya Toast,,
";

const DIRTY_CSV: &str = "\
Transaction Date,Reference,Debit Amount,Credit Amount,Transaction Ref1,Transaction Ref2,Transaction Ref3
26 Dec 2026,POS,64.85,,NTUC FairPrice,,
26 Dec 2026,ICT,128.00,,PAYNOW 8841 LIM,,
25 Dec 2026,POS,18.40,,Grab ride,,
25 Dec 2026,POS,186.20,,Burnt Ends,,
24 Dec 2026,POS,19.90,,SQ *KIOSK 0291,,
28 Dec 2026,POS,32.90,,SHOPEE SG,,
27 Dec 2026,POS,14.60,,Grab ride,,
27 Dec 2026,POS,8.40,,Ya Kun Kaya Toast,,
,POS,5.00,,Unknown,,
";

#[test]
fn fixture_csv_sha256_and_a15_preview_digest_match_contract_8_5() {
    use penatia_insights::digest::sha256_hex;

    assert_eq!(DIRTY_CSV.len(), 432);
    assert_eq!(
        sha256_hex(DIRTY_CSV.as_bytes()),
        "1129c192f59e82d8719a5fba0e18886fb53436213c4ae6c1f480a921f5ca7db6"
    );
    assert_eq!(CLEAN_CSV.len(), 411);
    let clean_sha = sha256_hex(CLEAN_CSV.as_bytes());
    assert_eq!(
        clean_sha,
        "6a24d7ea15ccb32ecda34552dc320edb3e31259e84a280530f982b8f90363d02"
    );

    let rows = parse_dbs_csv("dbs-savings", CLEAN_CSV.as_bytes()).unwrap();
    assert_eq!(rows.len(), 8);
    let rule_ids: [Option<i64>; 8] = [
        Some(1),
        None,
        Some(9),
        Some(8),
        None,
        None,
        Some(9),
        Some(4),
    ];
    let cats: [Option<&str>; 8] = [
        Some("Groceries"),
        None,
        Some("Transport"),
        Some("Dining"),
        None,
        None,
        Some("Transport"),
        Some("Dining"),
    ];
    let digest_rows: Vec<ImportDigestRow> = rows
        .into_iter()
        .enumerate()
        .map(|(i, r)| match r {
            ParsedRow::Valid {
                line, fingerprint, ..
            } => ImportDigestRow {
                line,
                result: if i < 5 { "duplicate" } else { "new" },
                fingerprint: Some(fingerprint),
                flow: Some("spend".to_owned()),
                category: cats[i].map(str::to_owned),
                rule_id: rule_ids[i],
                manual_id: None,
                manual_version: None,
            },
            ParsedRow::Rejected { .. } => unreachable!(),
        })
        .collect();
    let digest = import_preview_digest(
        &clean_sha,
        "dbs-savings",
        Some((
            Day::parse("2026-12-24").unwrap(),
            Day::parse("2026-12-28").unwrap(),
        )),
        true,
        &[(
            Month::parse("2026-12").unwrap(),
            Some(Day::parse("2026-12-28").unwrap()),
        )],
        &digest_rows,
    );
    assert_eq!(
        digest,
        "7d8017c6c92a667aba1109f984efddffd547416c842851ee57d09d8a31f2ec7a"
    );
}

#[test]
fn dirty_csv_rejects_line_10_missing_date() {
    let rows = parse_dbs_csv("dbs-savings", DIRTY_CSV.as_bytes()).unwrap();
    assert_eq!(rows.len(), 9);
    assert_eq!(
        rows[8],
        ParsedRow::Rejected {
            line: 10,
            reason: "missing date".to_owned(),
        }
    );
}

#[test]
fn a11_rule_preview_digest_matches_contract_8_5() {
    let digest = rule_preview_digest("SQ *KIOSK", "Dining", None, &[(114, 1)]);
    assert_eq!(
        digest,
        "b6007eb82d0cacd878b74ecd76f3ff6ddeadbe40467c2ec7d1e78f2e63b04d24"
    );
}

#[test]
fn pattern_and_merchant_key_normalization() {
    use penatia_insights::rules::merchant_key;
    assert_eq!(pattern_from_merchant("SQ *KIOSK 0174"), "SQ *KIOSK");
    assert_eq!(pattern_from_merchant("GRAB 123"), "GRAB");
    assert_eq!(pattern_from_merchant("12345"), "12345");
    assert_eq!(pattern_from_merchant("NTUC FairPrice"), "NTUC FairPrice");
    assert_eq!(pattern_from_merchant("PAYNOW 8841 LIM"), "PAYNOW 8841 LIM");
    assert_eq!(merchant_key("  Simply   Fitness "), "SIMPLY FITNESS");
    assert_eq!(merchant_key("SQ *KIOSK 0174"), "SQ *KIOSK 0174");
}

// ============================================================================
// 8. Moved sample-bearing tests (Finding 20 / Fable 26)
// ============================================================================

#[test]
fn wealth_eth_rounding_order_and_pl_and_work_fx() {
    // ETH: 13.3 * 1522.92 = 20254.836 -> native US$20254.84 -> * 1.30025 = 26336.3557 -> S$26336.36
    let qty = Decimal::parse_strict("13.3").unwrap();
    let price = Decimal::parse_strict("1522.92").unwrap();
    let native_raw = Decimal::new(qty.mantissa * price.mantissa, qty.scale + price.scale);
    let native = Money(
        native_raw
            .round_half_up_to_scale(2)
            .unwrap()
            .try_into()
            .unwrap(),
    );
    assert_eq!(native.to_wire(), "20254.84");
    let fx = Decimal::parse_strict("1.30025").unwrap();
    let sgd = convert_money(native, "USD", "SGD", Some(fx)).unwrap();
    assert_eq!(sgd.to_wire(), "26336.36");

    // P/L percentages
    assert_eq!(
        signed_percent_tenths(589_200, 1_236_000).as_deref(),
        Some("+47.7")
    );
    assert_eq!(
        signed_percent_tenths(232_908, 647_530).as_deref(),
        Some("+36.0")
    );
    assert_eq!(
        signed_percent_tenths(-384_516, 2_410_000).as_deref(),
        Some("-16.0")
    );

    // Work indicative FX: 488.29 * 1.30025 = 634.8990725 -> 634.90
    let work_sgd = convert_money(Money(48_829), "USD", "SGD", Some(fx)).unwrap();
    assert_eq!(work_sgd.to_wire(), "634.90");
}

#[test]
fn canonical_event_link_accepts_valid_and_rejects_malformed() {
    use serde_json::json;
    assert_eq!(
        event_link(
            "github",
            "fixture/penatia",
            "pull_request",
            "pr:F101",
            &json!({"number": 101})
        )
        .as_deref(),
        Some("https://github.com/fixture/penatia/pull/101")
    );
    assert_eq!(
        event_link(
            "github",
            "fixture/penatia",
            "ci_run",
            "run:7300000000",
            &json!({"run_number": 41000})
        )
        .as_deref(),
        Some("https://github.com/fixture/penatia/actions/runs/7300000000")
    );
    for (src, ent, kind, ext, attrs) in [
        ("gitlab", "fixture/penatia", "ci_run", "run:1", json!({})),
        ("github", "../penatia", "ci_run", "run:1", json!({})),
        ("github", "fixture/.", "ci_run", "run:1", json!({})),
        (
            "github",
            "user@github.com/repo",
            "ci_run",
            "run:1",
            json!({}),
        ),
        (
            "github",
            "fixture/penatia?x=1",
            "ci_run",
            "run:1",
            json!({}),
        ),
        (
            "github",
            "fixture/penatia#frag",
            "ci_run",
            "run:1",
            json!({}),
        ),
        ("github", "fixture/penatia", "ci_run", "run:0", json!({})),
        ("github", "fixture/penatia", "ci_run", "run:01", json!({})),
        (
            "github",
            "fixture/penatia",
            "pull_request",
            "pr:",
            json!({"number": 1}),
        ),
        (
            "github",
            "fixture/penatia",
            "pull_request",
            "pr:F0",
            json!({"number": 0}),
        ),
        (
            "github",
            "fixture/penatia",
            "pull_request",
            "pr:F1",
            json!({"number": "1"}),
        ),
    ] {
        assert_eq!(event_link(src, ent, kind, ext, &attrs), None);
    }
    assert_eq!(
        validated_event_url(
            "github",
            "fixture/penatia",
            "ci_run",
            "run:7300000000",
            &json!({}),
            Some("https://evil.example/fixture/penatia/actions/runs/7300000000")
        ),
        None
    );
}

#[test]
fn shorter_previous_month_comparison_march_vs_february() {
    let batches = vec![
        BatchRow {
            id: 1,
            account: "dbs-savings".to_owned(),
            period_from: Some(Day::parse("2026-02-01").unwrap()),
            period_to: Some(Day::parse("2026-02-28").unwrap()),
            imported_at: 1000,
        },
        BatchRow {
            id: 2,
            account: "dbs-savings".to_owned(),
            period_from: Some(Day::parse("2026-03-01").unwrap()),
            period_to: Some(Day::parse("2026-03-31").unwrap()),
            imported_at: 2000,
        },
    ];
    let txs = vec![
        TxRow {
            id: 1,
            version: 1,
            account: "dbs-savings".to_owned(),
            booked_on: Day::parse("2026-02-15").unwrap(),
            amount: Money(-10000),
            ccy: "SGD".to_owned(),
            description: "Cafe".to_owned(),
            merchant: "Cafe".to_owned(),
            category: Some("Dining".to_owned()),
            category_by: Some("manual".to_owned()),
            rule_pattern: None,
            flow: "spend".to_owned(),
            origin: "csv".to_owned(),
            status: "posted".to_owned(),
            duplicate_of: None,
            note: String::new(),
        },
        TxRow {
            id: 2,
            version: 1,
            account: "dbs-savings".to_owned(),
            booked_on: Day::parse("2026-03-31").unwrap(),
            amount: Money(-15000),
            ccy: "SGD".to_owned(),
            description: "Cafe".to_owned(),
            merchant: "Cafe".to_owned(),
            category: Some("Dining".to_owned()),
            category_by: Some("manual".to_owned()),
            rule_pattern: None,
            flow: "spend".to_owned(),
            origin: "csv".to_owned(),
            status: "posted".to_owned(),
            duplicate_of: None,
            note: String::new(),
        },
    ];
    let facts = LedgerFacts {
        batches,
        transactions: txs,
        decisions: Vec::new(),
        categories: vec!["Dining".to_owned()],
        budget: None,
        meta: None,
    };
    let clock = TodayClock {
        utc: Day::parse("2026-03-31").unwrap(),
        local: Day::parse("2026-03-31").unwrap(),
        utc_offset_minutes: 480,
    };
    let res = compute_personal(
        &facts,
        empty_envelope(clock),
        Day::parse("2026-03-31").unwrap(),
        Month::parse("2026-03").unwrap(),
    )
    .unwrap();
    let cmp = res.response.summary.compared.unwrap();
    assert_eq!(cmp.days, 31);
    assert_eq!(cmp.current, Money(15000));
    assert_eq!(cmp.previous, Money(10000));
    assert_eq!(cmp.previous_month, Month::parse("2026-02").unwrap());
}

// ============================================================================
// 9. Review Round 1 regression tests (Findings 2, 9, 10, 12, 13, 15, 16; Fable 3, 4, 7, 8, 11, 16, 17, 27)
// ============================================================================

#[test]
fn coverage_precedence_overlaps_ties_lag_and_estimated_aws() {
    let today = Day::parse("2026-12-28").unwrap();
    let d27 = Day::parse("2026-12-27").unwrap();
    let d26 = Day::parse("2026-12-26").unwrap();
    let d25 = Day::parse("2026-12-25").unwrap();
    let clock = today_t();

    // Tie: last_incomplete_at == last_success_at -> NOT incomplete (rule 4b requires ok_at < inc_at)
    let mut r = base_source_row("github", SourceKind::Activity);
    r.last_success_at = Some(T_MS - 60_000);
    r.last_incomplete_at = Some(T_MS - 60_000);
    let s = derive_source_status(&r, None, clock, T_MS);
    assert_eq!(s.status, Status::Current);
    assert!(!s.flags.contains(&Flag::Incomplete));

    // Lagging covered_through WITHOUT prior last_success_at -> Stale (Finding 9)
    let mut r = base_source_row("aws", SourceKind::Work);
    r.interval_s = 86_400;
    r.lag_s = 0;
    r.last_success_at = None;
    r.last_incomplete_at = Some(T_MS - 60_000);
    r.covered_through = Some(Day::parse("2026-12-20").unwrap());
    let s = derive_source_status(&r, None, clock, T_MS);
    assert_eq!(s.status, Status::Stale);

    // Retained coverage row beyond covered_through under Error / Stale -> overridden to Gap(Error/Stale)
    let mut err_row = base_source_row("openai", SourceKind::Work);
    err_row.last_failure_at = Some(T_MS - 1_000);
    err_row.covered_through = Some(d26);
    let err_src = derive_source_status(&err_row, None, clock, T_MS);
    assert_eq!(err_src.status, Status::Error);
    let retained_cov = Some(CoverageRow {
        day: d27,
        state: CoverageState::Complete,
        fetched_at: T_MS - 2_000,
    });
    let cls = classify_day(&err_src, 0, today, d27, retained_cov, false, false);
    assert_eq!(cls.state, DayState::Missing);
    assert_eq!(cls.class, DayClass::Gap(ExcludeReason::Error));
    assert!(!cls.include_stored_value);

    // Null covered_through under Stale overrides retained coverage row on any day
    let mut stale_null = base_source_row("aws", SourceKind::Work);
    stale_null.interval_s = 3600;
    stale_null.last_success_at = Some(T_MS - 10 * 3600 * 1000);
    stale_null.covered_through = None;
    let stale_src = derive_source_status(&stale_null, None, clock, T_MS);
    assert_eq!(stale_src.status, Status::Stale);
    let cls2 = classify_day(&stale_src, 0, today, d25, retained_cov, false, false);
    assert_eq!(cls2.class, DayClass::Gap(ExcludeReason::Stale));

    // Lag window boundary: lag_s = 0 -> at least 1 day (today and yesterday ordinary; 2 days ago incomplete)
    let ok_src = derive_source_status(
        &base_source_row("openrouter", SourceKind::Work),
        None,
        clock,
        T_MS,
    );
    let c_yest = classify_day(
        &ok_src,
        0,
        today,
        d27,
        Some(CoverageRow {
            day: d27,
            state: CoverageState::Partial(CoverageReason::Pending),
            fetched_at: T_MS,
        }),
        false,
        false,
    );
    assert_eq!(c_yest.state, DayState::Pending);
    let c_d26 = classify_day(
        &ok_src,
        0,
        today,
        d26,
        Some(CoverageRow {
            day: d26,
            state: CoverageState::Partial(CoverageReason::Pending),
            fetched_at: T_MS,
        }),
        false,
        false,
    );
    assert_eq!(c_d26.state, DayState::Incomplete);

    // lag_s = 86_401 -> ceil(86401/86400) = 2 days (d26 ordinary, d25 incomplete)
    let c_d26_lag = classify_day(
        &ok_src,
        86_401,
        today,
        d26,
        Some(CoverageRow {
            day: d26,
            state: CoverageState::Partial(CoverageReason::Settling),
            fetched_at: T_MS,
        }),
        false,
        false,
    );
    assert_eq!(c_d26_lag.state, DayState::Settling);
    let c_d25_lag = classify_day(
        &ok_src,
        86_401,
        today,
        d25,
        Some(CoverageRow {
            day: d25,
            state: CoverageState::Partial(CoverageReason::Settling),
            fetched_at: T_MS,
        }),
        false,
        false,
    );
    assert_eq!(c_d25_lag.state, DayState::Incomplete);

    // GitHub open day missing an explicit zero metric for one visible repo -> falls to Row 2 (Incomplete)
    let gh_src = derive_source_status(
        &base_source_row("github", SourceKind::Activity),
        Some(CoverageRow {
            day: today,
            state: CoverageState::Partial(CoverageReason::Open),
            fetched_at: T_MS,
        }),
        clock,
        T_MS,
    );
    let mut gh_cov = HashMap::new();
    gh_cov.insert(
        today,
        CoverageRow {
            day: today,
            state: CoverageState::Partial(CoverageReason::Open),
            fetched_at: T_MS,
        },
    );
    let gh_facts = GithubFacts {
        source: gh_src,
        lag_s: 0,
        repos: vec![RepoRow {
            id: "fixture/a".to_owned(),
            name: "a".to_owned(),
            slot: Some(1),
            hidden: false,
            added_at: T_MS - 10_000,
        }],
        coverage: gh_cov,
        observations: vec![
            // Missing `reviews` metric on open today!
            GithubObsRow {
                metric: "commits".to_owned(),
                entity: "fixture/a".to_owned(),
                day: today,
                value: 1,
            },
            GithubObsRow {
                metric: "additions".to_owned(),
                entity: "fixture/a".to_owned(),
                day: today,
                value: 5,
            },
            GithubObsRow {
                metric: "deletions".to_owned(),
                entity: "fixture/a".to_owned(),
                day: today,
                value: 0,
            },
        ],
        events: Vec::new(),
        last_commit_by_repo: HashMap::new(),
    };
    let idx = GithubIndex::try_new(&gh_facts, today).unwrap();
    assert_eq!(idx.classify(today).state, DayState::Incomplete);
}

#[test]
fn aws_complete_empty_days_measure_zero_and_fixed_completeness_and_pace() {
    let today = Day::parse("2026-12-28").unwrap();
    let clock = today_t();
    let mut sources = Vec::new();
    let mut coverage = HashMap::new();
    for id in ["anthropic", "openai", "openrouter", "aws", "fixed"] {
        let mut sr = base_source_row(id, SourceKind::Work);
        sr.estimated = id == "aws";
        sr.covered_through = Some(today);
        if id == "openrouter" {
            sr.configured = false;
        }
        let s = derive_source_status(
            &sr,
            Some(CoverageRow {
                day: today,
                state: CoverageState::Complete,
                fetched_at: T_MS,
            }),
            clock,
            T_MS,
        );
        sources.push((s, 0));
        if id != "openrouter" {
            for d in Day::range_inclusive(Day::parse("2026-12-01").unwrap(), today) {
                coverage.insert(
                    (id.to_owned(), d),
                    CoverageRow {
                        day: d,
                        state: CoverageState::Complete,
                        fetched_at: T_MS,
                    },
                );
            }
        }
    }

    // AWS: 10 days with $1.00 final (estimated = false) observations; days 11..=28 complete empty -> $0.00!
    // Fixed: scheduled bill due Dec 10 with NO posted row -> Dec 10 effectively incomplete, daily value None!
    let mut observations = Vec::new();
    for dom in 1..=10 {
        let d = Day::from_ymd(2026, 12, dom).unwrap();
        observations.push(WorkObsRow {
            source: "aws".to_owned(),
            metric: "cost".to_owned(),
            entity: "EC2".to_owned(),
            day: d,
            value_text: "1.0000000000000000000".to_owned(), // 19 trailing frac digits (Finding 10!)
            unit: "USD".to_owned(),
            estimated: false,
        });
    }
    let scheduled_bills = vec![ScheduledBill {
        bill_id: "new-bill".to_owned(),
        name: "New Bill".to_owned(),
        day: Day::parse("2026-12-10").unwrap(),
        amount: Money(2000),
    }];

    let facts = WorkFacts {
        sources,
        coverage,
        observations,
        budgets: HashMap::new(),
        scheduled_bills,
        latest_fx: None,
        github_configured: false,
        github_month_merged_prs: None,
    };
    let out = compute_work(&facts, empty_envelope(clock), today, "mtd", true).unwrap();

    // AWS: settled_days = 27 (NOT 10!), projection = round(1000 * 31 / 27) = 1148 cents, NOT in coverage.estimated!
    let aws = out
        .response
        .providers
        .iter()
        .find(|p| p.id == "aws")
        .unwrap();
    assert_eq!(aws.spent, Some(Money(1000)));
    assert_eq!(aws.settled_days, 27);
    assert_eq!(aws.projection, Some(Money(1148)));
    assert!(out.response.month.coverage.estimated.is_empty());
    let aws_series = out
        .response
        .daily
        .series
        .iter()
        .find(|s| s.provider == "aws")
        .unwrap();
    assert_eq!(aws_series.values[15], Some(Money::ZERO));
    assert_eq!(aws_series.states[15], DayState::Complete);

    // Fixed: Dec 10 is effectively Incomplete with value None (never 0.00!)
    let fixed_series = out
        .response
        .daily
        .series
        .iter()
        .find(|s| s.provider == "fixed")
        .unwrap();
    assert_eq!(fixed_series.states[9], DayState::Incomplete);
    assert_eq!(fixed_series.values[9], None);

    // Work pace is Some(...) even though openrouter is not_configured (Finding 16)
    let pace = out
        .pace
        .as_ref()
        .expect("pace.work must be Some when spend measured");
    assert_eq!(pace.delta, None);
    assert!(!pace.coverage.excludes.is_empty());
}

#[test]
fn numeric_parsing_overflow_and_malformed_events_propagate_errors() {
    // 19 trailing fractional zeros parse cleanly via parse_sql (Finding 10)
    assert_eq!(
        Money::parse_sql("1.2300000000000000000").unwrap(),
        Money(123)
    );

    // Malformed cost observation in Work returns Err instead of silently 0.00
    let today = Day::parse("2026-12-28").unwrap();
    let clock = today_t();
    let sources: Vec<_> = ["anthropic", "openai", "openrouter", "aws", "fixed"]
        .into_iter()
        .map(|id| {
            (
                derive_source_status(&base_source_row(id, SourceKind::Work), None, clock, T_MS),
                0,
            )
        })
        .collect();
    let bad_facts = WorkFacts {
        sources,
        coverage: HashMap::new(),
        observations: vec![WorkObsRow {
            source: "aws".to_owned(),
            metric: "cost".to_owned(),
            entity: "S3".to_owned(),
            day: today,
            value_text: "not-a-number".to_owned(),
            unit: "USD".to_owned(),
            estimated: false,
        }],
        budgets: HashMap::new(),
        scheduled_bills: Vec::new(),
        latest_fx: None,
        github_configured: false,
        github_month_merged_prs: None,
    };
    assert!(compute_work(&bad_facts, empty_envelope(clock), today, "mtd", true).is_err());

    // Malformed GitHub event attrs returns Err from GithubIndex::try_new
    let gh_facts = GithubFacts {
        source: derive_source_status(
            &base_source_row("github", SourceKind::Activity),
            None,
            clock,
            T_MS,
        ),
        lag_s: 0,
        repos: Vec::new(),
        coverage: HashMap::new(),
        observations: Vec::new(),
        events: vec![GithubEventRow {
            external_id: "pr:F1".to_owned(),
            kind: "pull_request".to_owned(),
            entity: "fixture/a".to_owned(),
            occurred_at: T_MS,
            title: "Bad PR".to_owned(),
            url: None,
            attrs: serde_json::json!({"number": "not-int", "state": "open"}),
        }],
        last_commit_by_repo: HashMap::new(),
    };
    assert!(GithubIndex::try_new(&gh_facts, today).is_err());
}

#[test]
fn personal_past_full_month_oct31_split_period_daily_and_subscription_candidate() {
    let today = Day::parse("2026-12-28").unwrap();
    let batches = vec![
        BatchRow {
            id: 1,
            account: "dbs-savings".to_owned(),
            period_from: Some(Day::parse("2026-10-01").unwrap()),
            period_to: Some(Day::parse("2026-10-31").unwrap()),
            imported_at: 1000,
        },
        BatchRow {
            id: 2,
            account: "dbs-savings".to_owned(),
            period_from: Some(Day::parse("2026-11-01").unwrap()),
            period_to: Some(Day::parse("2026-11-30").unwrap()),
            imported_at: 2000,
        },
        // Split December period: 1..10 and 20..26 (gap 11..19)
        BatchRow {
            id: 3,
            account: "dbs-savings".to_owned(),
            period_from: Some(Day::parse("2026-12-01").unwrap()),
            period_to: Some(Day::parse("2026-12-10").unwrap()),
            imported_at: 3000,
        },
        BatchRow {
            id: 4,
            account: "dbs-savings".to_owned(),
            period_from: Some(Day::parse("2026-12-20").unwrap()),
            period_to: Some(Day::parse("2026-12-26").unwrap()),
            imported_at: 4000,
        },
    ];
    let mk_tx =
        |id, day: &str, cents, merchant: &str, cat: Option<&str>, flow: &str, origin: &str| TxRow {
            id,
            version: 1,
            account: "dbs-savings".to_owned(),
            booked_on: Day::parse(day).unwrap(),
            amount: Money(cents),
            ccy: "SGD".to_owned(),
            description: merchant.to_owned(),
            merchant: merchant.to_owned(),
            category: cat.map(str::to_owned),
            category_by: cat.map(|_| "manual".to_owned()),
            rule_pattern: None,
            flow: flow.to_owned(),
            origin: origin.to_owned(),
            status: if origin == "manual" {
                "provisional"
            } else {
                "posted"
            }
            .to_owned(),
            duplicate_of: None,
            note: String::new(),
        };
    let txs = vec![
        // Oct 31 charge (31st day of longer previous month!)
        mk_tx(
            1,
            "2026-10-31",
            -5000,
            "Oct31Shop",
            Some("Shopping"),
            "spend",
            "csv",
        ),
        mk_tx(
            2,
            "2026-11-15",
            -3000,
            "NovShop",
            Some("Shopping"),
            "spend",
            "csv",
        ),
        // Regular subscription on 11th across Oct, Nov, Dec + unrelated larger purchase on Dec 20!
        mk_tx(
            3,
            "2026-10-11",
            -2990,
            "Gym Club",
            Some("Health"),
            "spend",
            "csv",
        ),
        mk_tx(
            4,
            "2026-11-11",
            -2990,
            "Gym Club",
            Some("Health"),
            "spend",
            "csv",
        ),
        mk_tx(
            5,
            "2026-12-11",
            -2990,
            "Gym Club",
            Some("Health"),
            "spend",
            "csv",
        ),
        mk_tx(
            6,
            "2026-12-20",
            -19900,
            "Gym Club",
            Some("Health"),
            "spend",
            "csv",
        ),
        // Uncovered Dec 15 bank-only row -> TodayPersonal.daily[14] MUST be None!
        mk_tx(
            7,
            "2026-12-15",
            -1200,
            "BankOnly",
            Some("Dining"),
            "spend",
            "csv",
        ),
        // Uncovered Dec 16 manual transfer row -> TodayPersonal.daily[15] MUST be Some(0.00)!
        mk_tx(
            8,
            "2026-12-16",
            -4000,
            "ManualXfer",
            None,
            "transfer",
            "manual",
        ),
    ];
    let facts = LedgerFacts {
        batches: batches.clone(),
        transactions: txs.clone(),
        decisions: Vec::new(),
        categories: vec![
            "Shopping".to_owned(),
            "Health".to_owned(),
            "Dining".to_owned(),
        ],
        budget: None,
        meta: None,
    };

    // Full Nov vs full Oct includes Oct 31 in compared AND categories[].previous (Finding 12 / Fable 8)
    let nov = compute_personal(
        &facts,
        empty_envelope(today_t()),
        today,
        Month::parse("2026-11").unwrap(),
    )
    .unwrap();
    let cmp = nov.response.summary.compared.unwrap();
    assert_eq!(cmp.days, 30);
    assert_eq!(cmp.current, Money(5990));
    assert_eq!(cmp.previous, Money(7990)); // 50.00 (Oct 31) + 29.90 (Oct 11)
    let shop = nov
        .response
        .categories
        .iter()
        .find(|c| c.name == "Shopping")
        .unwrap();
    assert_eq!(shop.previous, Some(Money(5000)));

    // Split December coverage: dbs_csv covered_through reaches Dec 26 (latest verified range)
    let (_, has_prefix, ct, _) = dbs_csv_coverage_info(&batches, &txs, today);
    assert!(has_prefix);
    assert_eq!(ct, Some(Day::parse("2026-12-26").unwrap()));

    // December view: TodayPersonal.daily and subscription candidate despite Dec 20 unrelated charge
    let dec = compute_personal(
        &facts,
        empty_envelope(today_t()),
        today,
        Month::parse("2026-12").unwrap(),
    )
    .unwrap();
    assert_eq!(
        dec.today_personal.daily.values[14], None,
        "uncovered bank-only day must be None"
    );
    assert_eq!(
        dec.today_personal.daily.values[15],
        Some(Money::ZERO),
        "uncovered day with manual transfer -> Some(0.00)"
    );
    let cand = dec
        .response
        .subscriptions
        .candidate
        .expect("Gym Club candidate must not be hidden by Dec 20 purchase");
    assert_eq!(cand.merchant_key, "GYM CLUB");
    assert_eq!(cand.amount, Money(2990));
    assert_eq!(
        cand.charges,
        vec![
            Day::parse("2026-10-11").unwrap(),
            Day::parse("2026-11-11").unwrap(),
            Day::parse("2026-12-11").unwrap(),
        ]
    );
}

#[test]
fn csv_strict_quoting_multiline_large_bank_amount_and_serde_validation() {
    // Multiline quoted description + large bank amount (> manual 9,999,999 cap) + bad quoting cases
    let csv = concat!(
        "Transaction Date,Reference,Debit Amount,Credit Amount,Transaction Ref1,Transaction Ref2,Transaction Ref3\n",
        "20 Dec 2026,POS,15000000.00,,\"Cafe\nOrchard\",,\n",
        "21 Dec 2026,POS,10.00,,\"Stray\"after,,\n",
        "22 Dec 2026,POS,10.00,,Unquoted\"Quote,,\n",
        "23 Dec 2026,POS,10.00,,\"Unclosed EOF,,\n",
    );
    let rows = parse_dbs_csv("dbs-savings", csv.as_bytes()).unwrap();
    assert_eq!(rows.len(), 4);
    assert!(matches!(
        &rows[0],
        ParsedRow::Valid { merchant, amount, .. } if merchant == "Cafe Orchard" && *amount == Money(-1_500_000_000)
    ));
    assert!(matches!(&rows[1], ParsedRow::Rejected { line: 4, .. }));
    assert!(matches!(&rows[2], ParsedRow::Rejected { line: 5, .. }));
    assert!(matches!(&rows[3], ParsedRow::Rejected { line: 6, .. }));

    // Non-UTF-8 -> InvalidUtf8 (not UnknownLayout)
    assert_eq!(
        parse_dbs_csv("dbs-savings", &[0xff, 0xfe]),
        Err(CsvParseError::InvalidUtf8)
    );

    // Duplicate required header column rejected
    let dup_hdr = b"Transaction Date,Transaction Date,Reference,Debit Amount,Credit Amount\n";
    assert!(matches!(
        parse_dbs_csv("dbs-savings", dup_hdr),
        Err(CsvParseError::UnknownLayout { .. })
    ));

    // CreateTransactionRequest: missing `category` fails; explicit `null` succeeds; `"account": null` fails
    let missing_cat = r#"{"client_id":"00000000-0000-4000-8000-000000000001","merchant":"X","amount":"1.00","day":"2026-12-28","flow":"spend","note":""}"#;
    assert!(serde_json::from_str::<CreateTransactionRequest>(missing_cat).is_err());
    let null_cat = r#"{"client_id":"00000000-0000-4000-8000-000000000001","merchant":"X","amount":"1.00","day":"2026-12-28","flow":"spend","category":null,"note":""}"#;
    assert!(serde_json::from_str::<CreateTransactionRequest>(null_cat).is_ok());
    let null_acct = r#"{"client_id":"00000000-0000-4000-8000-000000000001","merchant":"X","amount":"1.00","day":"2026-12-28","flow":"spend","category":null,"note":"","account":null}"#;
    assert!(serde_json::from_str::<CreateTransactionRequest>(null_acct).is_err());

    // PatchTransactionRequest: explicit null on flow/note/merchant/amount/day fails; category: null succeeds
    for bad in [
        r#"{"expected_version":1,"flow":null}"#,
        r#"{"expected_version":1,"note":null}"#,
        r#"{"expected_version":1,"merchant":null}"#,
        r#"{"expected_version":1,"amount":null}"#,
        r#"{"expected_version":1,"day":null}"#,
    ] {
        assert!(
            serde_json::from_str::<PatchTransactionRequest>(bad).is_err(),
            "expected err for {bad}"
        );
    }
    let ok_patch: PatchTransactionRequest =
        serde_json::from_str(r#"{"expected_version":1,"category":null}"#).unwrap();
    assert!(matches!(ok_patch.category, PatchField::Null));
}

#[test]
fn deterministic_duplicate_planner_handles_order_ties_and_income() {
    let m_spend = DupManual {
        id: 10,
        account: "dbs-savings".to_owned(),
        booked_on: Day::parse("2026-12-24").unwrap(),
        amount: Money(-2000),
        merchant_key: "CAFE".to_owned(),
        current_duplicate_of: None,
    };
    let m_income = DupManual {
        id: 11,
        account: "dbs-savings".to_owned(),
        booked_on: Day::parse("2026-12-24").unwrap(),
        amount: Money(500_000),
        merchant_key: "SALARY".to_owned(),
        current_duplicate_of: None,
    };
    // Competing CSV rows in worst order (26th line 2, 24th line 3) -> MUST pick 24th (line 3)!
    let banks_rev = vec![
        DupBank {
            key: DupBankKey::PendingLine(2),
            account: "dbs-savings".to_owned(),
            booked_on: Day::parse("2026-12-26").unwrap(),
            amount: Money(-2000),
            merchant_key: "CAFE".to_owned(),
        },
        DupBank {
            key: DupBankKey::PendingLine(3),
            account: "dbs-savings".to_owned(),
            booked_on: Day::parse("2026-12-24").unwrap(),
            amount: Money(-2000),
            merchant_key: "CAFE".to_owned(),
        },
        DupBank {
            key: DupBankKey::PendingLine(4),
            account: "dbs-savings".to_owned(),
            booked_on: Day::parse("2026-12-24").unwrap(),
            amount: Money(500_000),
            merchant_key: "SALARY".to_owned(),
        },
    ];
    let pending = |line| DupBankKey::PendingLine(line);
    let plan = plan_duplicate_changes(
        &[m_spend.clone(), m_income],
        &banks_rev,
        &HashSet::new(),
        &HashSet::new(),
        &HashSet::from([pending(2), pending(3), pending(4)]),
    );
    assert_eq!(
        plan,
        [
            DupTransition {
                manual_id: 10,
                bank: Some(pending(3))
            },
            DupTransition {
                manual_id: 11,
                bank: Some(pending(4))
            },
        ]
    );

    // Excluded pair skips Existing(100) and matches Existing(101)
    let banks_ex = vec![
        DupBank {
            key: DupBankKey::Existing(100),
            account: "dbs-savings".to_owned(),
            booked_on: Day::parse("2026-12-24").unwrap(),
            amount: Money(-2000),
            merchant_key: "CAFE".to_owned(),
        },
        DupBank {
            key: DupBankKey::Existing(101),
            account: "dbs-savings".to_owned(),
            booked_on: Day::parse("2026-12-25").unwrap(),
            amount: Money(-2000),
            merchant_key: "CAFE".to_owned(),
        },
    ];
    let mut excluded = HashSet::new();
    excluded.insert((10, 100));
    let plan2 = plan_duplicate_changes(
        &[m_spend],
        &banks_ex,
        &excluded,
        &HashSet::from([10]),
        &HashSet::new(),
    );
    assert_eq!(
        plan2,
        [DupTransition {
            manual_id: 10,
            bank: Some(DupBankKey::Existing(101))
        }]
    );
}

fn dup_manual(id: i64, day: &str, current: Option<i64>) -> DupManual {
    DupManual {
        id,
        account: "dbs-savings".to_owned(),
        booked_on: Day::parse(day).unwrap(),
        amount: Money(-1500),
        merchant_key: "EDGE CAFE".to_owned(),
        current_duplicate_of: current,
    }
}

fn dup_bank(id: i64, day: &str) -> DupBank {
    DupBank {
        key: DupBankKey::Existing(id),
        account: "dbs-savings".to_owned(),
        booked_on: Day::parse(day).unwrap(),
        amount: Money(-1500),
        merchant_key: "EDGE CAFE".to_owned(),
    }
}

#[test]
fn duplicate_planner_changes_only_pairs_a_change_reaches() {
    let to = |manual_id, bank: Option<i64>| DupTransition {
        manual_id,
        bank: bank.map(DupBankKey::Existing),
    };
    let none = HashSet::new();
    let no_banks = HashSet::new();

    // An untouched pair whose bank row was not supplied is never cleared.
    let lone = [dup_manual(1, "2026-12-07", Some(100))];
    assert_eq!(
        plan_duplicate_changes(&lone, &[], &none, &HashSet::new(), &no_banks),
        []
    );

    // Manual 2 waits because manual 1 holds the only bank row. Touching manual 2
    // must not hand it the claimed row: both are one day away, manual 1 is older.
    let manuals = [
        dup_manual(1, "2026-12-06", Some(100)),
        dup_manual(2, "2026-12-08", None),
    ];
    let banks = [dup_bank(100, "2026-12-07")];
    assert_eq!(
        plan_duplicate_changes(&manuals, &banks, &none, &HashSet::from([2]), &no_banks),
        []
    );

    // A closer manual row takes the bank row, and the displaced one moves on to
    // the next free bank row instead of losing its pair.
    let manuals = [
        dup_manual(1, "2026-12-06", Some(100)),
        dup_manual(2, "2026-12-07", None),
    ];
    let banks = [dup_bank(100, "2026-12-07"), dup_bank(101, "2026-12-04")];
    assert_eq!(
        plan_duplicate_changes(&manuals, &banks, &none, &HashSet::from([2]), &no_banks),
        [to(1, Some(101)), to(2, Some(100))]
    );

    // An edit that moves manual 1 away releases its bank row to the waiting one.
    let manuals = [
        dup_manual(1, "2026-12-20", Some(100)),
        dup_manual(2, "2026-12-08", None),
    ];
    let banks = [dup_bank(100, "2026-12-07")];
    assert_eq!(
        plan_duplicate_changes(&manuals, &banks, &none, &HashSet::from([1]), &no_banks),
        [to(1, None), to(2, Some(100))]
    );
}

#[test]
fn duplicate_planner_is_one_to_one_and_stable_on_dense_days() {
    // Same merchant and amount every day: added one bank row at a time, the
    // incremental result must equal planning everything at once.
    let days: Vec<String> = (1..=20).map(|d| format!("2026-12-{d:02}")).collect();
    let mut manuals: Vec<DupManual> = days
        .iter()
        .step_by(2)
        .enumerate()
        .map(|(i, d)| dup_manual(i as i64 + 1, d, None))
        .collect();
    let all_banks: Vec<DupBank> = days
        .iter()
        .rev()
        .step_by(3)
        .enumerate()
        .map(|(i, d)| dup_bank(i as i64 + 100, d))
        .collect();
    let keys = |banks: &[DupBank]| banks.iter().map(|b| b.key).collect::<HashSet<_>>();
    let at_once = plan_duplicate_changes(
        &manuals,
        &all_banks,
        &HashSet::new(),
        &HashSet::new(),
        &keys(&all_banks),
    );
    for n in 1..=all_banks.len() {
        let touched = keys(&all_banks[n - 1..n]);
        for t in plan_duplicate_changes(
            &manuals,
            &all_banks[..n],
            &HashSet::new(),
            &HashSet::new(),
            &touched,
        ) {
            let m = manuals.iter_mut().find(|m| m.id == t.manual_id).unwrap();
            m.current_duplicate_of = t.bank.map(|k| match k {
                DupBankKey::Existing(id) => id,
                DupBankKey::PendingLine(_) => unreachable!(),
            });
        }
        let held: Vec<i64> = manuals
            .iter()
            .filter_map(|m| m.current_duplicate_of)
            .collect();
        assert_eq!(held.len(), held.iter().collect::<HashSet<_>>().len());
    }
    let step_by_step: Vec<DupTransition> = manuals
        .iter()
        .filter(|m| m.current_duplicate_of.is_some())
        .map(|m| DupTransition {
            manual_id: m.id,
            bank: m.current_duplicate_of.map(DupBankKey::Existing),
        })
        .collect();
    assert_eq!(step_by_step, at_once);
    assert_eq!(at_once.len(), all_banks.len());
}

#[test]
fn wealth_excludes_snapshots_outside_holding_lifetime() {
    let today = Day::parse("2026-12-28").unwrap();
    let before_open = Day::parse("2026-12-20").unwrap();
    let opened = Day::parse("2026-12-25").unwrap();
    let facts = WealthFacts {
        accounts: vec![AccountRow {
            id: "a1".to_owned(),
            name: "Cash".to_owned(),
            sort: 1,
        }],
        holdings: vec![HoldingRow {
            id: "sgd".to_owned(),
            account_id: "a1".to_owned(),
            name: "SGD".to_owned(),
            class: "cash".to_owned(),
            ccy: "SGD".to_owned(),
            liquid: true,
            kind: HoldingKind::Manual,
            symbol: None,
            price_source: None,
            sort: 1,
            opened_on: opened,
            closed_on: None,
        }],
        snapshots: vec![
            // Stale snapshot before opened_on MUST be ignored!
            SnapshotRow {
                day: before_open,
                holding_id: "sgd".to_owned(),
                value_native: Some(Money(50000)),
                ccy: "SGD".to_owned(),
                usd_sgd: None,
                fx_day: None,
                input_day: Some(before_open),
                state: "ok".to_owned(),
            },
            SnapshotRow {
                day: today,
                holding_id: "sgd".to_owned(),
                value_native: Some(Money(100000)),
                ccy: "SGD".to_owned(),
                usd_sgd: None,
                fx_day: None,
                input_day: Some(today),
                state: "ok".to_owned(),
            },
        ],
        positions_today: HashMap::new(),
        valuations: Vec::new(),
    };
    let res = compute_wealth(
        &facts,
        empty_envelope(today_t()),
        today,
        "30d",
        WealthCcy::Sgd,
        WealthScope::All,
    )
    .unwrap();
    let series = res.response.series.unwrap();
    let idx = before_open.days_since(series.range.from) as usize;
    assert_eq!(
        series.values[idx], None,
        "snapshot before opened_on must be excluded"
    );
}

#[test]
fn wealth_allocation_matches_contract_8_6() {
    // Property 120000.00, Cash 71143.29, CPF 51000.00, Equities 29699.90, Crypto 26336.36
    let vals = [
        Some(12_000_000),
        Some(7_114_329),
        Some(5_100_000),
        Some(2_969_990),
        Some(2_633_636),
    ];
    let out = penatia_insights::shares::distribute_shares(&vals, 1000);
    let strs: Vec<&str> = out.iter().map(|o| o.as_deref().unwrap()).collect();
    assert_eq!(strs, ["40.2", "23.9", "17.1", "10.0", "8.8"]);
}
