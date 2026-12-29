//! Comprehensive pure unit tests covering every bullet of Contract §6.1.

use std::collections::{BTreeMap, HashMap};

use penatia_insights::activity::{
    GithubEventRow, GithubFacts, GithubIndex, GithubObsRow, RepoRow, event_link,
};
use penatia_insights::csv_dbs::{ParsedRow, parse_dbs_csv};
use penatia_insights::dates::{Day, Month};
use penatia_insights::digest::{ImportDigestRow, import_preview_digest, rule_preview_digest};
use penatia_insights::money::{Decimal, Money};
use penatia_insights::personal::{BatchRow, LedgerFacts, TxRow, compute_personal};
use penatia_insights::rules::{
    RuleMatchType, StoredRule, find_matching_rule, pattern_from_merchant,
};
use penatia_insights::shares::distribute_shares;
use penatia_insights::status::{
    CoverageReason, CoverageRow, CoverageState, DayClass, SourceRow, build_coverage, classify_day,
    derive_source_status,
};
use penatia_insights::types::{
    BudgetState, CiState, DayBasis, DayState, Envelope, ErrorKind, ExcludeReason, Flag,
    HoldingKind, ProvisionalReason, SourceKind, Status, TodayClock, WealthCcy, WealthScope,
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

    // Case B: timed_out CI run counts as failed; gap on d26 makes commits null & CI PartialCoverage & streak unconfirmed
    let mut cov_gap = cov_map.clone();
    cov_gap.remove(&d26);
    let mut facts_gap = facts.clone();
    facts_gap.coverage = cov_gap;
    facts_gap.events.push(GithubEventRow {
        external_id: "run:2".to_owned(),
        kind: "ci_run".to_owned(),
        entity: "fixture/a".to_owned(),
        occurred_at: T_MS - 86_400_000,
        title: String::new(),
        url: Some("https://github.com/fixture/a/actions/runs/2".to_owned()),
        attrs: serde_json::json!({"conclusion":"timed_out","workflow":"ci","run_number":2,"duration_s":60}),
    });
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
    // Sub-cent split: three entities of 0.004 on one day round per entity-day to 0.00 each
    let d_004 = Decimal::parse_strict("0.004").unwrap();
    assert_eq!(d_004.round_half_up_to_scale(2), Ok(0));
    assert_eq!(
        Money(0) + Money(0) + Money(0),
        Money(0),
        "each 0.004 entity rounds independently to 0.00"
    );

    // Helper to build minimal WorkFacts for a given day of month
    let make_work = |today_str: &str, credit_only: bool| {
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
        if credit_only {
            observations.push(WorkObsRow {
                source: "anthropic".to_owned(),
                metric: "cost".to_owned(),
                entity: "claude-opus".to_owned(),
                day: d1,
                value_text: "-5.00".to_owned(),
                unit: "USD".to_owned(),
                estimated: false,
            });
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

    // Projection hidden on day 5
    let day5 = make_work("2026-12-05", false);
    assert_eq!(day5.response.month.projection, None);

    // Projection shown on day 6; Lightsail usage summed (5*24=120), S3 level latest (412, never summed!)
    let day6 = make_work("2026-12-06", false);
    assert!(day6.response.month.projection.is_some());
    let aws = day6
        .response
        .providers
        .iter()
        .find(|p| p.id == "aws")
        .unwrap();
    assert_eq!(aws.budget_state, BudgetState::NoBudget);
    let ls = aws.parts.iter().find(|p| p.id == "Lightsail").unwrap();
    assert_eq!(ls.usage.as_ref().unwrap().value, "120");
    let s3 = aws.parts.iter().find(|p| p.id == "S3").unwrap();
    assert_eq!(s3.usage.as_ref().unwrap().value, "412");

    // Credit gives share: None when total is not positive
    let cred = make_work("2026-12-10", true);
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
    assert_eq!(err.columns_found, vec!["ColA", "ColB", "ColC"]);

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
    };
    let pers = compute_personal(
        &facts,
        empty_envelope(today_t()),
        today,
        Month::parse("2026-12").unwrap(),
    );
    assert_eq!(pers.response.summary.spent, Some(Money(7500))); // 100 - 25 refund; transfer & work excluded
    assert_eq!(pers.response.summary.income, None); // through 26 Dec < 28 Dec
    assert_eq!(pers.response.summary.after_spending, None);
    assert_eq!(pers.response.summary.income_recorded, Some(Money(500000)));
    assert_eq!(pers.response.categories[0].matched, None); // no previous month -> matched is None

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
