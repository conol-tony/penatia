//! Read queries for [`super::InsightsDb`].

use std::collections::{BTreeMap, HashMap, HashSet};

use deadpool_postgres::GenericClient;
use penatia_insights::activity::{GithubEventRow, GithubFacts, GithubIndex, GithubObsRow, RepoRow};
use penatia_insights::csv_dbs::{PARSER_ID, ParsedRow, parse_dbs_csv};
use penatia_insights::dates::{Day, Month};
use penatia_insights::digest::{
    ImportDigestRow, import_preview_digest, rule_preview_digest, sha256_hex,
};
use penatia_insights::money::{Decimal, Money};
use penatia_insights::personal::{
    BatchRow, LedgerFacts, SubscriptionDecisionRow, TxRow, compute_coverage_after,
    compute_personal, compute_review_summary, dbs_csv_coverage_info,
};
use penatia_insights::ports::{ImportPreviewParams, InsightsError};
use penatia_insights::rules::{
    RuleMatchType, StoredRule, find_matching_rule, merchant_key, pattern_from_merchant,
};
use penatia_insights::status::{
    CoverageReason, CoverageRow, CoverageState, SourceRow, derive_dbs_csv_source, derive_issues,
    derive_manual_source, derive_source_status, filter_sources,
};
use penatia_insights::types::{
    ActivityDayResponse, ActivityRepoResponse, ActivityResponse, Attention, AttentionLevel,
    AttentionView, BlockError, DayBasis, DaySpan, Envelope, ErrorKind, Flag, HoldingKind,
    ImportItemResult, ImportPreview, ImportPreviewItem, ImportPreviewRule, ImportWarning,
    PersonalResponse, PriceSource, RulePreviewResponse, Source, SourceAttentionReason, SourceKind,
    SourcesResponse, Status, SubscriptionDecisionKind, TodayClock, TodayPace, TodayResponse,
    TxFlow, WealthCcy, WealthResponse, WealthScope, WorkResponse,
};
use penatia_insights::wealth::{
    AccountRow, HoldingRow, PositionToday, SnapshotRow, ValuationRow, WealthFacts, compute_wealth,
};
use penatia_insights::work::{FxRate, ScheduledBill, WorkFacts, WorkObsRow, compute_work};

use super::{InsightsDb, map_pg_err, map_pool_err};

pub(crate) async fn load_today_clock<C: GenericClient>(
    client: &C,
    now_ms: i64,
) -> Result<TodayClock, InsightsError> {
    let row = client
        .query_opt(
            "SELECT value FROM activity.setting WHERE key = 'local_utc_offset_minutes'",
            &[],
        )
        .await
        .map_err(map_pg_err)?;
    let offset_minutes = row
        .and_then(|r| r.get::<_, String>(0).parse::<i32>().ok())
        .unwrap_or(480);
    Ok(TodayClock {
        utc: Day::from_utc_millis(now_ms),
        local: Day::from_local_millis(now_ms, offset_minutes),
        utc_offset_minutes: offset_minutes,
    })
}

pub(crate) async fn load_collector_sources<C: GenericClient>(
    client: &C,
    today: TodayClock,
    now_ms: i64,
) -> Result<Vec<(Source, i32)>, InsightsError> {
    let rows = client
        .query(
            "SELECT s.id, s.name, s.kind, s.sort, s.configured, s.interval_s, s.lag_s,
                    s.day_basis, s.estimated, s.note,
                    round(extract(epoch FROM s.last_attempt_at) * 1000)::bigint,
                    round(extract(epoch FROM s.last_success_at) * 1000)::bigint,
                    round(extract(epoch FROM s.last_failure_at) * 1000)::bigint,
                    round(extract(epoch FROM s.last_incomplete_at) * 1000)::bigint,
                    round(extract(epoch FROM s.next_attempt_at) * 1000)::bigint,
                    round(extract(epoch FROM s.data_as_of) * 1000)::bigint,
                    s.covered_through::text,
                    s.last_error_kind, s.last_error_status, s.last_error,
                    nc.day::text, nc.state, nc.reason,
                    round(extract(epoch FROM nc.fetched_at) * 1000)::bigint
             FROM activity.source s
             LEFT JOIN LATERAL (
                 SELECT c.day, c.state, c.reason, c.fetched_at
                 FROM activity.coverage c
                 WHERE c.source = s.id
                 ORDER BY c.day DESC
                 LIMIT 1
             ) nc ON true
             ORDER BY s.sort, s.id",
            &[],
        )
        .await
        .map_err(map_pg_err)?;

    let mut out = Vec::with_capacity(rows.len());
    for r in rows {
        let kind = match r.get::<_, &str>(2) {
            "activity" => SourceKind::Activity,
            "work" => SourceKind::Work,
            "fx" => SourceKind::Fx,
            "prices" => SourceKind::Prices,
            _ => SourceKind::Work,
        };
        let day_basis = match r.get::<_, &str>(7) {
            "local" => DayBasis::Local,
            _ => DayBasis::Utc,
        };
        let covered_through = r
            .get::<_, Option<String>>(16)
            .and_then(|s| Day::parse(&s).ok());
        let last_error_kind = r.get::<_, Option<&str>>(17).and_then(|k| match k {
            "auth" => Some(ErrorKind::Auth),
            "rate_limited" => Some(ErrorKind::RateLimited),
            "network" => Some(ErrorKind::Network),
            "upstream" => Some(ErrorKind::Upstream),
            "parse" => Some(ErrorKind::Parse),
            _ => None,
        });
        let lag_s: i32 = r.get(6);
        let srow = SourceRow {
            id: r.get(0),
            name: r.get(1),
            kind,
            sort: r.get(3),
            configured: r.get(4),
            interval_s: r.get(5),
            lag_s,
            day_basis,
            estimated: r.get(8),
            note: r.get(9),
            last_attempt_at: r.get(10),
            last_success_at: r.get(11),
            last_failure_at: r.get(12),
            last_incomplete_at: r.get(13),
            next_attempt_at: r.get(14),
            data_as_of: r.get(15),
            covered_through,
            last_error_kind,
            last_error_status: r.get(18),
            last_error: r.get(19),
        };
        let newest_cov = match (
            r.get::<_, Option<String>>(20),
            r.get::<_, Option<&str>>(21),
            r.get::<_, Option<&str>>(22),
            r.get::<_, Option<i64>>(23),
        ) {
            (Some(day_s), Some(st), reason_opt, Some(ts)) => {
                Day::parse(&day_s).ok().and_then(|day| {
                    let state = match st {
                        "complete" => Some(CoverageState::Complete),
                        "partial" => reason_opt
                            .and_then(CoverageReason::parse)
                            .map(CoverageState::Partial),
                        _ => None,
                    }?;
                    Some(CoverageRow {
                        day,
                        state,
                        fetched_at: ts,
                    })
                })
            }
            _ => None,
        };
        out.push((
            derive_source_status(&srow, newest_cov, today, now_ms),
            lag_s,
        ));
    }
    Ok(out)
}

pub(crate) async fn load_manual_sources<C: GenericClient>(
    client: &C,
    today_local: Day,
) -> Result<Vec<Source>, InsightsError> {
    let today_str = today_local.to_string();
    let rows = client
        .query(
            "SELECT h.id, h.name, h.liquid,
                    v.day::text, round(extract(epoch FROM v.fetched_at) * 1000)::bigint
             FROM wealth.holding h
             JOIN wealth.account a ON a.id = h.account_id
             LEFT JOIN LATERAL (
                 SELECT val.day, val.fetched_at
                 FROM wealth.valuation val
                 WHERE val.subject = 'bal:' || h.id
                   AND val.ccy = h.ccy
                   AND val.source = 'manual'
                   AND val.day <= ($1::text)::date
                 ORDER BY val.day DESC
                 LIMIT 1
             ) v ON true
             WHERE h.kind = 'manual'
               AND h.opened_on <= ($1::text)::date
               AND (h.closed_on IS NULL OR h.closed_on > ($1::text)::date)
             ORDER BY a.sort, h.sort, h.id",
            &[&today_str],
        )
        .await
        .map_err(map_pg_err)?;

    let mut out = Vec::with_capacity(rows.len());
    for r in rows {
        let id: String = r.get(0);
        let name: String = r.get(1);
        let liquid: bool = r.get(2);
        let latest = match (r.get::<_, Option<String>>(3), r.get::<_, Option<i64>>(4)) {
            (Some(ds), Some(ts)) => Day::parse(&ds).ok().map(|d| (d, ts)),
            _ => None,
        };
        out.push(derive_manual_source(
            &id,
            &name,
            liquid,
            latest,
            today_local,
        ));
    }
    Ok(out)
}

pub(crate) async fn load_ledger_facts<C: GenericClient>(
    client: &C,
    month_for_budget: Month,
) -> Result<LedgerFacts, InsightsError> {
    let batch_rows = client
        .query(
            "SELECT id, account, period_from::text, period_to::text,
                    round(extract(epoch FROM imported_at) * 1000)::bigint
             FROM ledger.import_batch
             ORDER BY id",
            &[],
        )
        .await
        .map_err(map_pg_err)?;
    let batches: Vec<BatchRow> = batch_rows
        .into_iter()
        .map(|r| BatchRow {
            id: r.get(0),
            account: r.get(1),
            period_from: r
                .get::<_, Option<String>>(2)
                .and_then(|s| Day::parse(&s).ok()),
            period_to: r
                .get::<_, Option<String>>(3)
                .and_then(|s| Day::parse(&s).ok()),
            imported_at: r.get(4),
        })
        .collect();

    let tx_rows = client
        .query(
            "SELECT t.id, t.version, t.account, t.booked_on::text, t.amount::text, t.ccy,
                    t.description, t.merchant, t.category, t.category_by, r.pattern,
                    t.flow, t.origin, t.status, t.duplicate_of, t.note
             FROM ledger.transaction t
             LEFT JOIN ledger.rule r ON r.id = t.rule_id
             ORDER BY t.booked_on DESC, t.id DESC",
            &[],
        )
        .await
        .map_err(map_pg_err)?;
    let mut transactions = Vec::with_capacity(tx_rows.len());
    for r in tx_rows {
        let day_s: String = r.get(3);
        let amt_s: String = r.get(4);
        let day = Day::parse(&day_s)
            .map_err(|e| InsightsError::Unavailable(format!("invalid booked_on: {e}")))?;
        let amount = Money::parse_sql(&amt_s)
            .map_err(|e| InsightsError::Unavailable(format!("invalid amount: {e}")))?;
        transactions.push(TxRow {
            id: r.get(0),
            version: r.get(1),
            account: r.get(2),
            booked_on: day,
            amount,
            ccy: r.get::<_, String>(5).trim().to_owned(),
            description: r.get(6),
            merchant: r.get(7),
            category: r.get(8),
            category_by: r.get(9),
            rule_pattern: r.get(10),
            flow: r.get(11),
            origin: r.get(12),
            status: r.get(13),
            duplicate_of: r.get(14),
            note: r.get(15),
        });
    }

    let dec_rows = client
        .query(
            "SELECT merchant_key, decision,
                    round(extract(epoch FROM decided_at) * 1000)::bigint
             FROM ledger.subscription_decision
             ORDER BY merchant_key",
            &[],
        )
        .await
        .map_err(map_pg_err)?;
    let decisions: Vec<SubscriptionDecisionRow> = dec_rows
        .into_iter()
        .filter_map(|r| {
            let decision = match r.get::<_, &str>(1) {
                "confirmed" => SubscriptionDecisionKind::Confirmed,
                "dismissed" => SubscriptionDecisionKind::Dismissed,
                _ => return None,
            };
            Some(SubscriptionDecisionRow {
                merchant_key: r.get(0),
                decision,
                decided_at: r.get(2),
            })
        })
        .collect();

    let cat_rows = client
        .query("SELECT name FROM ledger.category ORDER BY sort, name", &[])
        .await
        .map_err(map_pg_err)?;
    let categories: Vec<String> = cat_rows.into_iter().map(|r| r.get(0)).collect();

    let month_first_str = month_for_budget.first_day().to_string();
    let bud_row = client
        .query_opt(
            "SELECT amount::text FROM activity.budget
             WHERE scope = 'personal' AND effective_from <= ($1::text)::date
             ORDER BY effective_from DESC
             LIMIT 1",
            &[&month_first_str],
        )
        .await
        .map_err(map_pg_err)?;
    let budget = bud_row
        .and_then(|r| r.get::<_, Option<String>>(0))
        .and_then(|s| Money::parse_sql(&s).ok());

    Ok(LedgerFacts {
        batches,
        transactions,
        decisions,
        categories,
        budget,
    })
}

pub(crate) async fn load_rules<C: GenericClient>(
    client: &C,
) -> Result<Vec<StoredRule>, InsightsError> {
    let rows = client
        .query(
            "SELECT id, priority, match_type, pattern, pattern_key, category, flow, enabled
             FROM ledger.rule
             ORDER BY priority ASC, id ASC",
            &[],
        )
        .await
        .map_err(map_pg_err)?;
    let mut out = Vec::with_capacity(rows.len());
    for r in rows {
        let mt = RuleMatchType::parse(r.get::<_, &str>(2)).unwrap_or(RuleMatchType::Contains);
        out.push(StoredRule {
            id: r.get(0),
            priority: r.get(1),
            match_type: mt,
            pattern: r.get(3),
            pattern_key: r.get(4),
            category: r.get(5),
            flow: r.get(6),
            enabled: r.get(7),
        });
    }
    Ok(out)
}

pub(crate) async fn load_github_facts<C: GenericClient>(
    client: &C,
    gh_source: Source,
    gh_lag_s: i32,
    today_utc: Day,
) -> Result<GithubFacts, InsightsError> {
    let repo_rows = client
        .query(
            "SELECT id, name, slot, hidden,
                    round(extract(epoch FROM added_at) * 1000)::bigint
             FROM activity.repo
             ORDER BY slot NULLS LAST, id",
            &[],
        )
        .await
        .map_err(map_pg_err)?;
    let repos: Vec<RepoRow> = repo_rows
        .into_iter()
        .map(|r| RepoRow {
            id: r.get(0),
            name: r.get(1),
            slot: r
                .get::<_, Option<i16>>(2)
                .and_then(|v| u8::try_from(v).ok()),
            hidden: r.get(3),
            added_at: r.get(4),
        })
        .collect();

    if gh_source.status == Status::NotConfigured {
        return Ok(GithubFacts {
            source: gh_source,
            lag_s: gh_lag_s,
            repos,
            coverage: HashMap::new(),
            observations: Vec::new(),
            events: Vec::new(),
            last_commit_by_repo: HashMap::new(),
        });
    }

    // Load 370 days of coverage & observations (covers 365-day heatmap + 90d previous window)
    let since_str = today_utc.sub_days(370).to_string();
    let today_str = today_utc.to_string();

    let cov_rows = client
        .query(
            "SELECT day::text, state, reason,
                    round(extract(epoch FROM fetched_at) * 1000)::bigint
             FROM activity.coverage
             WHERE source = 'github'
               AND day BETWEEN ($1::text)::date AND ($2::text)::date",
            &[&since_str, &today_str],
        )
        .await
        .map_err(map_pg_err)?;
    let mut coverage = HashMap::with_capacity(cov_rows.len());
    for r in cov_rows {
        let day_s: String = r.get(0);
        let Ok(day) = Day::parse(&day_s) else {
            continue;
        };
        let state = match (r.get::<_, &str>(1), r.get::<_, Option<&str>>(2)) {
            ("complete", _) => CoverageState::Complete,
            ("partial", Some(rs)) => match CoverageReason::parse(rs) {
                Some(reason) => CoverageState::Partial(reason),
                None => continue,
            },
            _ => continue,
        };
        coverage.insert(
            day,
            CoverageRow {
                day,
                state,
                fetched_at: r.get(3),
            },
        );
    }

    let obs_rows = client
        .query(
            "SELECT metric, entity, day::text, value::bigint
             FROM activity.observation
             WHERE source = 'github'
               AND day BETWEEN ($1::text)::date AND ($2::text)::date",
            &[&since_str, &today_str],
        )
        .await
        .map_err(map_pg_err)?;
    let observations: Vec<GithubObsRow> = obs_rows
        .into_iter()
        .filter_map(|r| {
            let day = Day::parse(&r.get::<_, String>(2)).ok()?;
            Some(GithubObsRow {
                metric: r.get(0),
                entity: r.get(1),
                day,
                value: r.get(3),
            })
        })
        .collect();

    let last_commit_rows = client
        .query(
            "SELECT entity, max(day)::text
             FROM activity.observation
             WHERE source = 'github' AND metric = 'commits' AND value > 0
               AND day <= ($1::text)::date
             GROUP BY entity",
            &[&today_str],
        )
        .await
        .map_err(map_pg_err)?;
    let mut last_commit_by_repo = HashMap::new();
    for r in last_commit_rows {
        if let Some(ds) = r.get::<_, Option<String>>(1)
            && let Ok(d) = Day::parse(&ds)
        {
            last_commit_by_repo.insert(r.get::<_, String>(0), d);
        }
    }

    let ev_rows = client
        .query(
            "SELECT external_id, kind, entity,
                    round(extract(epoch FROM occurred_at) * 1000)::bigint,
                    coalesce(title, ''), url, attrs::text
             FROM activity.event
             WHERE source = 'github'",
            &[],
        )
        .await
        .map_err(map_pg_err)?;
    let events: Vec<GithubEventRow> = ev_rows
        .into_iter()
        .map(|r| {
            let attrs_txt: String = r.get(6);
            let attrs = serde_json::from_str(&attrs_txt).unwrap_or(serde_json::Value::Null);
            GithubEventRow {
                external_id: r.get(0),
                kind: r.get(1),
                entity: r.get(2),
                occurred_at: r.get(3),
                title: r.get(4),
                url: r.get(5),
                attrs,
            }
        })
        .collect();

    Ok(GithubFacts {
        source: gh_source,
        lag_s: gh_lag_s,
        repos,
        coverage,
        observations,
        events,
        last_commit_by_repo,
    })
}

pub(crate) async fn load_work_facts<C: GenericClient>(
    client: &C,
    collector_sources: &[(Source, i32)],
    today: TodayClock,
    daily_from: Day,
    github_configured: bool,
    github_month_merged_prs: Option<i64>,
) -> Result<WorkFacts, InsightsError> {
    let work_sources: Vec<(Source, i32)> = collector_sources
        .iter()
        .filter(|(s, _)| s.kind == SourceKind::Work)
        .cloned()
        .collect();

    let prev_month_first = today.utc.month().prev().first_day();
    let cur_month_first = today.utc.month().first_day();
    let cur_month_last = today.utc.month().last_day();
    let span_from = daily_from.min(prev_month_first);
    let from_str = span_from.to_string();
    let today_utc_str = today.utc.to_string();
    let month_last_str = cur_month_last.to_string();
    let month_first_str = cur_month_first.to_string();

    let cov_rows = client
        .query(
            "SELECT source, day::text, state, reason,
                    round(extract(epoch FROM fetched_at) * 1000)::bigint
             FROM activity.coverage
             WHERE source IN ('anthropic', 'openai', 'openrouter', 'aws', 'fixed')
               AND day BETWEEN ($1::text)::date AND ($2::text)::date",
            &[&from_str, &today_utc_str],
        )
        .await
        .map_err(map_pg_err)?;
    let mut coverage = HashMap::with_capacity(cov_rows.len());
    for r in cov_rows {
        let src: String = r.get(0);
        let Ok(day) = Day::parse(&r.get::<_, String>(1)) else {
            continue;
        };
        let state = match (r.get::<_, &str>(2), r.get::<_, Option<&str>>(3)) {
            ("complete", _) => CoverageState::Complete,
            ("partial", Some(rs)) => match CoverageReason::parse(rs) {
                Some(reason) => CoverageState::Partial(reason),
                None => continue,
            },
            _ => continue,
        };
        coverage.insert(
            (src, day),
            CoverageRow {
                day,
                state,
                fetched_at: r.get(4),
            },
        );
    }

    let obs_rows = client
        .query(
            "SELECT source, metric, entity, day::text, value::text, unit, estimated
             FROM activity.observation
             WHERE source IN ('anthropic', 'openai', 'openrouter', 'aws', 'fixed')
               AND day BETWEEN ($1::text)::date AND ($2::text)::date",
            &[&from_str, &today_utc_str],
        )
        .await
        .map_err(map_pg_err)?;
    let observations: Vec<WorkObsRow> = obs_rows
        .into_iter()
        .filter_map(|r| {
            let day = Day::parse(&r.get::<_, String>(3)).ok()?;
            Some(WorkObsRow {
                source: r.get(0),
                metric: r.get(1),
                entity: r.get(2),
                day,
                value_text: r.get(4),
                unit: r.get(5),
                estimated: r.get(6),
            })
        })
        .collect();

    let bud_rows = client
        .query(
            "SELECT DISTINCT ON (scope) scope, amount::text
             FROM activity.budget
             WHERE scope IN ('anthropic', 'openai', 'openrouter', 'aws', 'fixed')
               AND effective_from <= ($1::text)::date
             ORDER BY scope, effective_from DESC",
            &[&month_first_str],
        )
        .await
        .map_err(map_pg_err)?;
    let mut budgets = HashMap::new();
    for r in bud_rows {
        let scope: String = r.get(0);
        let amt = r
            .get::<_, Option<String>>(1)
            .and_then(|s| Money::parse_sql(&s).ok());
        budgets.insert(scope, amt);
    }

    let bill_rows = client
        .query(
            "SELECT bill_id, name, day::text, amount::text
             FROM activity.bill_schedule(($1::text)::date, ($2::text)::date)",
            &[&from_str, &month_last_str],
        )
        .await
        .map_err(map_pg_err)?;
    let scheduled_bills: Vec<ScheduledBill> = bill_rows
        .into_iter()
        .filter_map(|r| {
            let day = Day::parse(&r.get::<_, String>(2)).ok()?;
            let amount = Money::parse_sql(&r.get::<_, String>(3)).ok()?;
            Some(ScheduledBill {
                bill_id: r.get(0),
                name: r.get(1),
                day,
                amount,
            })
        })
        .collect();

    let today_local_str = today.local.to_string();
    let fx_row = client
        .query_opt(
            "SELECT day::text, value::text
             FROM activity.observation
             WHERE source = 'fx' AND metric = 'rate' AND entity = 'USD/SGD'
               AND day <= ($1::text)::date
               AND (($1::text)::date - day) <= 5
             ORDER BY day DESC
             LIMIT 1",
            &[&today_local_str],
        )
        .await
        .map_err(map_pg_err)?;
    let latest_fx = fx_row.and_then(|r| {
        let day = Day::parse(&r.get::<_, String>(0)).ok()?;
        let rate_text: String = r.get(1);
        let rate = Decimal::parse_strict(rate_text.trim()).ok()?;
        Some(FxRate {
            day,
            rate_text,
            rate,
        })
    });

    Ok(WorkFacts {
        sources: work_sources,
        coverage,
        observations,
        budgets,
        scheduled_bills,
        latest_fx,
        github_configured,
        github_month_merged_prs,
    })
}

pub(crate) async fn load_wealth_facts<C: GenericClient>(
    client: &C,
    today_local: Day,
) -> Result<WealthFacts, InsightsError> {
    let today_str = today_local.to_string();
    // Ensure snapshots are filled up to today before every wealth read (A15)
    client
        .execute(
            "SELECT wealth.ensure_snapshots(($1::text)::date)",
            &[&today_str],
        )
        .await
        .map_err(map_pg_err)?;

    let acct_rows = client
        .query(
            "SELECT id, name, sort FROM wealth.account ORDER BY sort, id",
            &[],
        )
        .await
        .map_err(map_pg_err)?;
    let accounts: Vec<AccountRow> = acct_rows
        .into_iter()
        .map(|r| AccountRow {
            id: r.get(0),
            name: r.get(1),
            sort: r.get(2),
        })
        .collect();

    let hold_rows = client
        .query(
            "SELECT id, account_id, name, class, ccy, liquid, kind, symbol,
                    price_source, sort, opened_on::text, closed_on::text
             FROM wealth.holding
             ORDER BY sort, id",
            &[],
        )
        .await
        .map_err(map_pg_err)?;
    let holdings: Vec<HoldingRow> = hold_rows
        .into_iter()
        .filter_map(|r| {
            let opened_on = Day::parse(&r.get::<_, String>(10)).ok()?;
            let closed_on = r
                .get::<_, Option<String>>(11)
                .and_then(|s| Day::parse(&s).ok());
            let kind = match r.get::<_, &str>(6) {
                "manual" => HoldingKind::Manual,
                "market" => HoldingKind::Market,
                _ => return None,
            };
            let price_source = r.get::<_, Option<&str>>(8).and_then(PriceSource::parse);
            Some(HoldingRow {
                id: r.get(0),
                account_id: r.get(1),
                name: r.get(2),
                class: r.get(3),
                ccy: r.get::<_, String>(4).trim().to_owned(),
                liquid: r.get(5),
                kind,
                symbol: r.get(7),
                price_source,
                sort: r.get(9),
                opened_on,
                closed_on,
            })
        })
        .collect();

    if holdings.is_empty() {
        return Ok(WealthFacts {
            accounts,
            holdings,
            snapshots: Vec::new(),
            positions_today: HashMap::new(),
            valuations: Vec::new(),
        });
    }

    // Load snapshots covering 12m series plus the year-start anchor walkback (Dec 26 of prev year)
    let prev_year_anchor =
        Day::from_ymd(today_local.year() - 1, 12, 26).unwrap_or_else(|_| today_local.sub_days(380));
    let snap_from = today_local.sub_days(370).min(prev_year_anchor);
    let snap_from_str = snap_from.to_string();

    let snap_rows = client
        .query(
            "SELECT day::text, holding_id, value_native::text, ccy,
                    usd_sgd::text, fx_day::text, input_day::text, state
             FROM wealth.snapshot
             WHERE day BETWEEN ($1::text)::date AND ($2::text)::date",
            &[&snap_from_str, &today_str],
        )
        .await
        .map_err(map_pg_err)?;
    let snapshots: Vec<SnapshotRow> = snap_rows
        .into_iter()
        .filter_map(|r| {
            let day = Day::parse(&r.get::<_, String>(0)).ok()?;
            let value_native = r
                .get::<_, Option<String>>(2)
                .and_then(|s| Money::parse_sql(&s).ok());
            let usd_sgd = r.get::<_, Option<String>>(4).and_then(|s| {
                let d = Decimal::parse_strict(s.trim()).ok()?;
                Some((s, d))
            });
            let fx_day = r
                .get::<_, Option<String>>(5)
                .and_then(|s| Day::parse(&s).ok());
            let input_day = r
                .get::<_, Option<String>>(6)
                .and_then(|s| Day::parse(&s).ok());
            Some(SnapshotRow {
                day,
                holding_id: r.get(1),
                value_native,
                ccy: r.get::<_, String>(3).trim().to_owned(),
                usd_sgd,
                fx_day,
                input_day,
                state: r.get(7),
            })
        })
        .collect();

    let pos_rows = client
        .query(
            "SELECT DISTINCT ON (holding_id) holding_id, quantity::text, cost_total::text
             FROM wealth.position
             WHERE as_of <= ($1::text)::date
             ORDER BY holding_id, as_of DESC",
            &[&today_str],
        )
        .await
        .map_err(map_pg_err)?;
    let mut positions_today = HashMap::new();
    for r in pos_rows {
        let cost_total = r
            .get::<_, Option<String>>(2)
            .and_then(|s| Money::parse_sql(&s).ok());
        positions_today.insert(
            r.get::<_, String>(0),
            PositionToday {
                quantity_text: r.get(1),
                cost_total,
            },
        );
    }

    let val_rows = client
        .query(
            "SELECT subject, ccy, day::text, source, value::text,
                    round(extract(epoch FROM fetched_at) * 1000)::bigint
             FROM wealth.valuation
             WHERE day <= ($1::text)::date",
            &[&today_str],
        )
        .await
        .map_err(map_pg_err)?;
    let valuations: Vec<ValuationRow> = val_rows
        .into_iter()
        .filter_map(|r| {
            let day = Day::parse(&r.get::<_, String>(2)).ok()?;
            let source = PriceSource::parse(r.get::<_, &str>(3))?;
            Some(ValuationRow {
                subject: r.get(0),
                ccy: r.get::<_, String>(1).trim().to_owned(),
                day,
                source,
                value_text: r.get(4),
                fetched_at: r.get(5),
            })
        })
        .collect();

    Ok(WealthFacts {
        accounts,
        holdings,
        snapshots,
        positions_today,
        valuations,
    })
}

fn assemble_all_sources(
    collector: &[(Source, i32)],
    manual: Vec<Source>,
    dbs_csv: Source,
) -> Vec<Source> {
    let mut all = Vec::with_capacity(collector.len() + manual.len() + 1);
    for (s, _) in collector {
        all.push(s.clone());
    }
    all.extend(manual);
    all.push(dbs_csv);
    all
}

pub(crate) async fn get_sources(
    db: &InsightsDb,
    now_ms: i64,
) -> Result<SourcesResponse, InsightsError> {
    let client = db.pool.get().await.map_err(map_pool_err)?;
    let today = load_today_clock(&client, now_ms).await?;
    let collector = load_collector_sources(&client, today, now_ms).await?;
    let manual = load_manual_sources(&client, today.local).await?;

    let mut errors = BTreeMap::new();

    // Ledger block (review + dbs_csv synthetic source)
    let (review, dbs_csv) = match load_ledger_facts(&client, today.local.month()).await {
        Ok(lf) => {
            let rev = compute_review_summary(&lf.transactions);
            let (has_b, has_p, ct, last_at) =
                dbs_csv_coverage_info(&lf.batches, &lf.transactions, today.local);
            let src = derive_dbs_csv_source(has_b, has_p, ct, last_at);
            (Some(rev), src)
        }
        Err(_) => {
            errors.insert("review".to_owned(), BlockError::Unavailable);
            (None, derive_dbs_csv_source(false, false, None, None))
        }
    };

    // Today's holding exclusions for price:<holding_id> issues
    let holding_excludes_today = match load_wealth_facts(&client, today.local).await {
        Ok(wf) => {
            let dummy_env = Envelope {
                as_of: now_ms,
                today,
                sources: Vec::new(),
                errors: BTreeMap::new(),
            };
            compute_wealth(
                &wf,
                dummy_env,
                today.local,
                "7d",
                WealthCcy::Sgd,
                WealthScope::All,
            )
            .map(|c| c.holding_excludes_today)
            .unwrap_or_default()
        }
        Err(_) => Vec::new(),
    };

    let sources = assemble_all_sources(&collector, manual, dbs_csv);
    let (issues, worst) = derive_issues(&sources, &holding_excludes_today);
    let to_check = issues.len();

    Ok(SourcesResponse {
        envelope: Envelope {
            as_of: now_ms,
            today,
            sources,
            errors,
        },
        issues,
        to_check,
        worst,
        review,
    })
}

pub(crate) async fn get_today(
    db: &InsightsDb,
    now_ms: i64,
) -> Result<TodayResponse, InsightsError> {
    let client = db.pool.get().await.map_err(map_pool_err)?;
    let today = load_today_clock(&client, now_ms).await?;
    let collector = load_collector_sources(&client, today, now_ms).await?;
    let manual = load_manual_sources(&client, today.local).await?;

    let mut errors = BTreeMap::new();

    // 1. GitHub (shipped + month merged PRs for work)
    let gh_pair = collector.iter().find(|(s, _)| s.id == "github").cloned();
    let (shipped, gh_configured, gh_month_merged_prs) = match gh_pair {
        Some((gh_src, gh_lag)) => {
            let configured = gh_src.status != Status::NotConfigured;
            match load_github_facts(&client, gh_src, gh_lag, today.utc).await {
                Ok(facts) => {
                    let idx = GithubIndex::new(&facts, today.utc);
                    let sh = idx.build_shipped();
                    let merged = idx.month_merged_prs_if_covered();
                    (Some(sh), configured, merged)
                }
                Err(_) => {
                    errors.insert("shipped".to_owned(), BlockError::Unavailable);
                    (None, configured, None)
                }
            }
        }
        None => (None, false, None),
    };

    // 2. Work
    let work_res = match load_work_facts(
        &client,
        &collector,
        today,
        today.utc.month().first_day(),
        gh_configured,
        gh_month_merged_prs,
    )
    .await
    {
        Ok(wf) => {
            let dummy = Envelope {
                as_of: now_ms,
                today,
                sources: Vec::new(),
                errors: BTreeMap::new(),
            };
            compute_work(&wf, dummy, today.utc, "mtd", true).ok()
        }
        Err(_) => {
            errors.insert("work".to_owned(), BlockError::Unavailable);
            None
        }
    };

    // 3. Personal & Review
    let (personal_res, dbs_csv) = match load_ledger_facts(&client, today.local.month()).await {
        Ok(lf) => {
            let (has_b, has_p, ct, last_at) =
                dbs_csv_coverage_info(&lf.batches, &lf.transactions, today.local);
            let src = derive_dbs_csv_source(has_b, has_p, ct, last_at);
            let dummy = Envelope {
                as_of: now_ms,
                today,
                sources: Vec::new(),
                errors: BTreeMap::new(),
            };
            let pc = compute_personal(&lf, dummy, today.local, today.local.month());
            (Some(pc), src)
        }
        Err(_) => {
            errors.insert("personal".to_owned(), BlockError::Unavailable);
            errors.insert("review".to_owned(), BlockError::Unavailable);
            (None, derive_dbs_csv_source(false, false, None, None))
        }
    };

    // 4. Wealth (assets)
    let wealth_res = match load_wealth_facts(&client, today.local).await {
        Ok(wf) => {
            let dummy = Envelope {
                as_of: now_ms,
                today,
                sources: Vec::new(),
                errors: BTreeMap::new(),
            };
            compute_wealth(
                &wf,
                dummy,
                today.local,
                "30d",
                WealthCcy::Sgd,
                WealthScope::All,
            )
            .ok()
        }
        Err(_) => {
            errors.insert("assets".to_owned(), BlockError::Unavailable);
            None
        }
    };

    let all_sources = assemble_all_sources(&collector, manual, dbs_csv);

    // Build attention list (server order: crit, warn, info; stable within level)
    let mut attention: Vec<Attention> = Vec::new();
    let work_excludes: HashMap<String, (Option<Day>, Option<Day>)> = work_res
        .as_ref()
        .map(|w| {
            let mut m = HashMap::new();
            for ex in &w.response.month.coverage.excludes {
                m.entry(ex.source.clone()).or_insert((ex.from, ex.to));
            }
            m
        })
        .unwrap_or_default();

    for src in &all_sources {
        match src.kind {
            SourceKind::Activity | SourceKind::Work | SourceKind::Fx | SourceKind::Prices => {
                let reason = match src.status {
                    Status::Error => Some((AttentionLevel::Crit, SourceAttentionReason::Error)),
                    Status::Stale => Some((AttentionLevel::Warn, SourceAttentionReason::Stale)),
                    Status::NotConfigured => {
                        Some((AttentionLevel::Warn, SourceAttentionReason::NotConfigured))
                    }
                    Status::Partial if src.flags.contains(&Flag::Awaiting) => {
                        Some((AttentionLevel::Warn, SourceAttentionReason::Awaiting))
                    }
                    Status::Partial if src.flags.contains(&Flag::Incomplete) => {
                        Some((AttentionLevel::Warn, SourceAttentionReason::Incomplete))
                    }
                    _ => None,
                };
                if let Some((level, r)) = reason {
                    let view = match src.kind {
                        SourceKind::Activity => AttentionView::Activity,
                        SourceKind::Work => AttentionView::Work,
                        SourceKind::Fx | SourceKind::Prices => AttentionView::Wealth,
                        SourceKind::Ledger => AttentionView::Personal,
                        SourceKind::Manual => AttentionView::Wealth,
                    };
                    let (from, to) = work_excludes.get(&src.id).copied().unwrap_or((None, None));
                    attention.push(Attention::Source {
                        key: format!("source:{}", src.id),
                        level,
                        source: src.id.clone(),
                        name: src.name.clone(),
                        reason: r,
                        from,
                        to,
                        view,
                    });
                }
            }
            SourceKind::Ledger => {
                let reason = match src.status {
                    Status::NotConfigured => Some(SourceAttentionReason::NotConfigured),
                    Status::Partial => Some(SourceAttentionReason::Incomplete),
                    _ => None,
                };
                if let Some(r) = reason {
                    attention.push(Attention::Source {
                        key: "import:dbs_csv".to_owned(),
                        level: AttentionLevel::Warn,
                        source: src.id.clone(),
                        name: src.name.clone(),
                        reason: r,
                        from: None,
                        to: None,
                        view: AttentionView::Personal,
                    });
                }
            }
            SourceKind::Manual => {}
        }
    }

    if let Some(ref w) = wealth_res {
        attention.extend(w.attentions.clone());
    }
    if let Some(ref w) = work_res {
        attention.extend(w.budget_attentions.clone());
    }
    if let Some(ref p) = personal_res {
        attention.extend(p.attentions.clone());
    }
    if !gh_configured {
        attention.push(Attention::ActivityUnavailable {
            key: "activity".to_owned(),
            level: AttentionLevel::Info,
        });
    }

    let level_rank = |l: AttentionLevel| match l {
        AttentionLevel::Crit => 0u8,
        AttentionLevel::Warn => 1u8,
        AttentionLevel::Info => 2u8,
    };
    attention.sort_by_key(|a| level_rank(a.level()));

    let pace = Some(TodayPace {
        personal: personal_res.as_ref().and_then(|p| p.pace.clone()),
        work: work_res.as_ref().and_then(|w| w.pace.clone()),
    });

    Ok(TodayResponse {
        envelope: Envelope {
            as_of: now_ms,
            today,
            sources: all_sources,
            errors,
        },
        assets: wealth_res.and_then(|w| w.today_assets),
        work: work_res.map(|w| w.today_work),
        personal: personal_res.as_ref().map(|p| p.today_personal.clone()),
        pace,
        attention: Some(attention),
        shipped,
        review: personal_res.map(|p| p.review_summary),
    })
}

pub(crate) async fn get_activity(
    db: &InsightsDb,
    now_ms: i64,
    range: &str,
    repo: Option<&str>,
) -> Result<ActivityResponse, InsightsError> {
    let client = db.pool.get().await.map_err(map_pool_err)?;
    let today = load_today_clock(&client, now_ms).await?;
    let collector = load_collector_sources(&client, today, now_ms).await?;
    let (gh_src, gh_lag) = collector
        .iter()
        .find(|(s, _)| s.id == "github")
        .cloned()
        .ok_or_else(|| InsightsError::Unavailable("missing github source".to_owned()))?;
    let envelope = Envelope {
        as_of: now_ms,
        today,
        sources: vec![gh_src.clone()],
        errors: BTreeMap::new(),
    };
    let facts = load_github_facts(&client, gh_src, gh_lag, today.utc).await?;
    let idx = GithubIndex::new(&facts, today.utc);
    idx.build_activity(envelope, range, repo).map_err(|msg| {
        if msg == "unknown repo" {
            InsightsError::NotFound("unknown repository".to_owned())
        } else {
            InsightsError::BadRequest {
                field: Some("range".to_owned()),
                message: msg.to_owned(),
            }
        }
    })
}

pub(crate) async fn get_activity_day(
    db: &InsightsDb,
    now_ms: i64,
    day: Day,
    repo: Option<&str>,
) -> Result<ActivityDayResponse, InsightsError> {
    let client = db.pool.get().await.map_err(map_pool_err)?;
    let today = load_today_clock(&client, now_ms).await?;
    let collector = load_collector_sources(&client, today, now_ms).await?;
    let (gh_src, gh_lag) = collector
        .iter()
        .find(|(s, _)| s.id == "github")
        .cloned()
        .ok_or_else(|| InsightsError::Unavailable("missing github source".to_owned()))?;
    let envelope = Envelope {
        as_of: now_ms,
        today,
        sources: vec![gh_src.clone()],
        errors: BTreeMap::new(),
    };
    let facts = load_github_facts(&client, gh_src, gh_lag, today.utc).await?;
    let idx = GithubIndex::new(&facts, today.utc);
    idx.build_activity_day(envelope, day, repo).map_err(|msg| {
        if msg == "unknown repo" {
            InsightsError::NotFound("unknown repository".to_owned())
        } else {
            InsightsError::BadRequest {
                field: Some("day".to_owned()),
                message: msg.to_owned(),
            }
        }
    })
}

pub(crate) async fn get_activity_repo(
    db: &InsightsDb,
    now_ms: i64,
    repo: &str,
    range: &str,
) -> Result<ActivityRepoResponse, InsightsError> {
    let client = db.pool.get().await.map_err(map_pool_err)?;
    let today = load_today_clock(&client, now_ms).await?;
    let collector = load_collector_sources(&client, today, now_ms).await?;
    let (gh_src, gh_lag) = collector
        .iter()
        .find(|(s, _)| s.id == "github")
        .cloned()
        .ok_or_else(|| InsightsError::Unavailable("missing github source".to_owned()))?;
    let envelope = Envelope {
        as_of: now_ms,
        today,
        sources: vec![gh_src.clone()],
        errors: BTreeMap::new(),
    };
    let facts = load_github_facts(&client, gh_src, gh_lag, today.utc).await?;
    let idx = GithubIndex::new(&facts, today.utc);
    idx.build_activity_repo(envelope, repo, range)
        .map_err(|msg| {
            if msg == "unknown repo" {
                InsightsError::NotFound("unknown repository".to_owned())
            } else {
                InsightsError::BadRequest {
                    field: Some("range".to_owned()),
                    message: msg.to_owned(),
                }
            }
        })
}

pub(crate) async fn get_spending_work(
    db: &InsightsDb,
    now_ms: i64,
    range: &str,
    include_fixed: bool,
) -> Result<WorkResponse, InsightsError> {
    let client = db.pool.get().await.map_err(map_pool_err)?;
    let today = load_today_clock(&client, now_ms).await?;
    let daily_range =
        penatia_insights::work::resolve_work_range(range, today.utc).ok_or_else(|| {
            InsightsError::BadRequest {
                field: Some("range".to_owned()),
                message: "invalid range".to_owned(),
            }
        })?;
    let collector = load_collector_sources(&client, today, now_ms).await?;
    let (gh_src, gh_lag) = collector
        .iter()
        .find(|(s, _)| s.id == "github")
        .cloned()
        .ok_or_else(|| InsightsError::Unavailable("missing github source".to_owned()))?;
    let gh_configured = gh_src.status != Status::NotConfigured;
    let gh_facts = load_github_facts(&client, gh_src, gh_lag, today.utc).await?;
    let gh_idx = GithubIndex::new(&gh_facts, today.utc);
    let gh_merged = gh_idx.month_merged_prs_if_covered();

    let work_facts = load_work_facts(
        &client,
        &collector,
        today,
        daily_range.from,
        gh_configured,
        gh_merged,
    )
    .await?;

    let all_collector: Vec<Source> = collector.iter().map(|(s, _)| s.clone()).collect();
    let dep_sources = filter_sources(
        &all_collector,
        &[
            "github",
            "anthropic",
            "openai",
            "openrouter",
            "aws",
            "fixed",
            "fx",
        ],
        false,
    );
    let envelope = Envelope {
        as_of: now_ms,
        today,
        sources: dep_sources,
        errors: BTreeMap::new(),
    };
    compute_work(&work_facts, envelope, today.utc, range, include_fixed)
        .map(|c| c.response)
        .map_err(|msg| InsightsError::BadRequest {
            field: Some("range".to_owned()),
            message: msg.to_owned(),
        })
}

pub(crate) async fn get_spending_personal(
    db: &InsightsDb,
    now_ms: i64,
    month: Option<Month>,
) -> Result<PersonalResponse, InsightsError> {
    let client = db.pool.get().await.map_err(map_pool_err)?;
    let today = load_today_clock(&client, now_ms).await?;
    let req_month = month.unwrap_or_else(|| today.local.month());
    let lf = load_ledger_facts(&client, req_month).await?;
    let (has_b, has_p, ct, last_at) =
        dbs_csv_coverage_info(&lf.batches, &lf.transactions, today.local);
    let dbs_csv = derive_dbs_csv_source(has_b, has_p, ct, last_at);
    let envelope = Envelope {
        as_of: now_ms,
        today,
        sources: vec![dbs_csv],
        errors: BTreeMap::new(),
    };
    Ok(compute_personal(&lf, envelope, today.local, req_month).response)
}

pub(crate) async fn preview_rule_in_client<C: GenericClient>(
    client: &C,
    transaction_id: i64,
    category: &str,
) -> Result<(RulePreviewResponse, Option<StoredRule>, Vec<i64>), InsightsError> {
    // Verify category exists in ledger.category
    let cat_exists = client
        .query_opt(
            "SELECT 1 FROM ledger.category WHERE name = $1",
            &[&category],
        )
        .await
        .map_err(map_pg_err)?
        .is_some();
    if !cat_exists {
        return Err(InsightsError::Invalid {
            field: Some("category".to_owned()),
            message: "unknown category".to_owned(),
        });
    }

    let target = client
        .query_opt(
            "SELECT id, merchant, status FROM ledger.transaction WHERE id = $1",
            &[&transaction_id],
        )
        .await
        .map_err(map_pg_err)?
        .ok_or_else(|| InsightsError::NotFound("transaction not found".to_owned()))?;
    let status: &str = target.get(2);
    if status == "superseded" {
        return Err(InsightsError::NotFound("transaction not found".to_owned()));
    }
    let merchant: String = target.get(1);
    let pattern = pattern_from_merchant(&merchant);
    let pattern_key = pattern.to_uppercase();

    // Existing contains rule with this pattern_key (if any)
    let rules = load_rules(client).await?;
    let existing = rules
        .into_iter()
        .find(|r| r.match_type == RuleMatchType::Contains && r.pattern_key == pattern_key);

    // Other counted, uncategorised spend/refund rows across all months whose merchant contains pattern (case-insensitive)
    let rows = client
        .query(
            "SELECT t.id, t.version, t.account, t.booked_on::text, t.amount::text, t.ccy,
                    t.description, t.merchant, t.category, t.category_by, r.pattern,
                    t.flow, t.origin, t.status, t.duplicate_of, t.note
             FROM ledger.transaction t
             LEFT JOIN ledger.rule r ON r.id = t.rule_id
             WHERE t.id <> $1
               AND t.status <> 'superseded'
               AND t.duplicate_of IS NULL
               AND t.flow = 'spend'
               AND t.category IS NULL
             ORDER BY t.booked_on DESC, t.id DESC",
            &[&transaction_id],
        )
        .await
        .map_err(map_pg_err)?;

    let mut matches = Vec::new();
    let mut digest_pairs = Vec::new();
    let mut match_ids = Vec::new();

    for r in rows {
        let m: String = r.get(7);
        if !m.to_uppercase().contains(&pattern_key) {
            continue;
        }
        let day = Day::parse(&r.get::<_, String>(3))
            .map_err(|e| InsightsError::Unavailable(e.to_owned()))?;
        let amount = Money::parse_sql(&r.get::<_, String>(4))
            .map_err(|e| InsightsError::Unavailable(e.to_owned()))?;
        let tx_row = TxRow {
            id: r.get(0),
            version: r.get(1),
            account: r.get(2),
            booked_on: day,
            amount,
            ccy: r.get::<_, String>(5).trim().to_owned(),
            description: r.get(6),
            merchant: m,
            category: r.get(8),
            category_by: r.get(9),
            rule_pattern: r.get(10),
            flow: r.get(11),
            origin: r.get(12),
            status: r.get(13),
            duplicate_of: r.get(14),
            note: r.get(15),
        };
        digest_pairs.push((tx_row.id, tx_row.version));
        match_ids.push(tx_row.id);
        matches.push(tx_row.to_wire());
    }

    let preview = rule_preview_digest(&pattern_key, category, existing.as_ref(), &digest_pairs);
    Ok((
        RulePreviewResponse {
            pattern,
            matches,
            preview,
        },
        existing,
        match_ids,
    ))
}

pub(crate) async fn preview_rule(
    db: &InsightsDb,
    _now_ms: i64,
    transaction_id: i64,
    category: &str,
) -> Result<RulePreviewResponse, InsightsError> {
    let client = db.pool.get().await.map_err(map_pool_err)?;
    let (resp, _, _) = preview_rule_in_client(&client, transaction_id, category).await?;
    Ok(resp)
}

/// Planned row inside a CSV import preview / commit.
#[derive(Clone, Debug)]
pub(crate) struct PlannedImportRow {
    pub line: usize,
    pub result: ImportItemResult,
    pub day: Option<Day>,
    pub description: Option<String>,
    pub reference: Option<String>,
    pub merchant: Option<String>,
    pub amount: Option<Money>,
    pub fingerprint: Option<String>,
    pub stored_flow: Option<String>,
    pub wire_flow: Option<TxFlow>,
    pub category: Option<String>,
    pub rule_id: Option<i64>,
    pub rule_pattern: Option<String>,
    pub manual_match_id: Option<i64>,
    pub manual_match_version: Option<i32>,
    pub reason: Option<String>,
}

pub(crate) struct ImportPlan {
    pub preview: ImportPreview,
    pub rows: Vec<PlannedImportRow>,
    pub file_sha256_bytes: [u8; 32],
}

pub(crate) async fn build_import_plan<C: GenericClient>(
    client: &C,
    params: &ImportPreviewParams,
    csv_bytes: &[u8],
    today_local: Day,
) -> Result<ImportPlan, InsightsError> {
    let parsed =
        parse_dbs_csv(&params.account, csv_bytes).map_err(|u| InsightsError::UnknownLayout {
            columns_found: u.columns_found,
            columns_required: u.columns_required,
        })?;

    let file_sha256_bytes = penatia_insights::digest::sha256_bytes(csv_bytes);
    let file_sha256 = sha256_hex(csv_bytes);

    let rules = load_rules(client).await?;
    let lf = load_ledger_facts(client, today_local.month()).await?;

    // Existing fingerprints in ledger.transaction
    let fp_rows = client
        .query("SELECT fingerprint FROM ledger.transaction", &[])
        .await
        .map_err(map_pg_err)?;
    let existing_fps: HashSet<String> = fp_rows.into_iter().map(|r| r.get(0)).collect();

    // Unmatched provisional manual rows for this account (for new_manual_match preview)
    let mut available_manuals: Vec<&TxRow> = lf
        .transactions
        .iter()
        .filter(|t| {
            t.account == params.account
                && t.origin == "manual"
                && t.status == "provisional"
                && t.duplicate_of.is_none()
                && t.flow == "spend"
        })
        .collect();
    available_manuals.sort_by_key(|t| t.id);

    let mut used_manual_ids: HashSet<i64> = HashSet::new();
    let mut planned = Vec::with_capacity(parsed.len());
    let mut valid_days = Vec::new();
    let mut n_new = 0_i64;
    let mut n_dup = 0_i64;
    let mut n_rej = 0_i64;

    for row in parsed {
        match row {
            ParsedRow::Rejected { line, reason } => {
                n_rej += 1;
                planned.push(PlannedImportRow {
                    line,
                    result: ImportItemResult::Rejected,
                    day: None,
                    description: None,
                    reference: None,
                    merchant: None,
                    amount: None,
                    fingerprint: None,
                    stored_flow: None,
                    wire_flow: None,
                    category: None,
                    rule_id: None,
                    rule_pattern: None,
                    manual_match_id: None,
                    manual_match_version: None,
                    reason: Some(reason),
                });
            }
            ParsedRow::Valid {
                line,
                day,
                description,
                reference,
                merchant,
                amount,
                fingerprint,
            } => {
                valid_days.push(day);
                // Evaluate rule match even for duplicates (§2.3: "Include the parsed flow, category and rule even for duplicates.")
                let matched_rule = find_matching_rule(&rules, &merchant);
                let (stored_flow, wire_flow, category, rule_id, rule_pattern) = match matched_rule {
                    Some(r) => {
                        if let Some(ref fl) = r.flow {
                            // Verify sign compatibility with flow rule
                            let valid_sign = match fl.as_str() {
                                "income" => amount.is_positive(),
                                "work" => amount.is_negative(),
                                "transfer" => true,
                                _ => false,
                            };
                            if valid_sign {
                                let wf = match fl.as_str() {
                                    "income" => TxFlow::Income,
                                    "work" => TxFlow::Work,
                                    _ => TxFlow::Transfer,
                                };
                                (fl.clone(), wf, None, Some(r.id), Some(r.pattern.clone()))
                            } else {
                                let wf = if amount.is_positive() {
                                    TxFlow::Refund
                                } else {
                                    TxFlow::Spend
                                };
                                ("spend".to_owned(), wf, None, None, None)
                            }
                        } else {
                            let wf = if amount.is_positive() {
                                TxFlow::Refund
                            } else {
                                TxFlow::Spend
                            };
                            (
                                "spend".to_owned(),
                                wf,
                                r.category.clone(),
                                Some(r.id),
                                Some(r.pattern.clone()),
                            )
                        }
                    }
                    None => {
                        let wf = if amount.is_positive() {
                            TxFlow::Refund
                        } else {
                            TxFlow::Spend
                        };
                        ("spend".to_owned(), wf, None, None, None)
                    }
                };

                // Duplicate fingerprint takes precedence over manual matching (§2.3)
                if existing_fps.contains(&fingerprint) {
                    n_dup += 1;
                    planned.push(PlannedImportRow {
                        line,
                        result: ImportItemResult::Duplicate,
                        day: Some(day),
                        description: Some(description),
                        reference: Some(reference),
                        merchant: Some(merchant),
                        amount: Some(amount),
                        fingerprint: Some(fingerprint),
                        stored_flow: Some(stored_flow),
                        wire_flow: Some(wire_flow),
                        category,
                        rule_id,
                        rule_pattern,
                        manual_match_id: None,
                        manual_match_version: None,
                        reason: None,
                    });
                    continue;
                }

                // Check for provisional manual match (same account, merchant_key, signed amount, |days| <= 2, closest date then lowest id)
                let mkey = merchant_key(&merchant);
                let best_manual = if stored_flow == "spend" {
                    available_manuals
                        .iter()
                        .copied()
                        .filter(|m| {
                            !used_manual_ids.contains(&m.id)
                                && merchant_key(&m.merchant) == mkey
                                && m.amount == amount
                                && (m.booked_on.days_since(day)).abs() <= 2
                        })
                        .min_by_key(|m| ((m.booked_on.days_since(day)).abs(), m.id))
                } else {
                    None
                };

                n_new += 1;
                let (result, manual_match_id, manual_match_version) = match best_manual {
                    Some(m) => {
                        used_manual_ids.insert(m.id);
                        (
                            ImportItemResult::NewManualMatch,
                            Some(m.id),
                            Some(m.version),
                        )
                    }
                    None => (ImportItemResult::New, None, None),
                };

                planned.push(PlannedImportRow {
                    line,
                    result,
                    day: Some(day),
                    description: Some(description),
                    reference: Some(reference),
                    merchant: Some(merchant),
                    amount: Some(amount),
                    fingerprint: Some(fingerprint),
                    stored_flow: Some(stored_flow),
                    wire_flow: Some(wire_flow),
                    category,
                    rule_id,
                    rule_pattern,
                    manual_match_id,
                    manual_match_version,
                    reason: None,
                });
            }
        }
    }

    let period_certified = params.period.is_some() && n_rej == 0;
    let warning = (n_rej > 0).then_some(ImportWarning::RejectedRows);
    let coverage_after = compute_coverage_after(
        &lf.batches,
        &lf.transactions,
        &params.account,
        params.period,
        period_certified,
        &valid_days,
    );
    let rows_from = valid_days.iter().copied().min();
    let rows_to = valid_days.iter().copied().max();

    let digest_cov: Vec<(Month, Option<Day>)> = coverage_after
        .iter()
        .map(|c| (c.month, c.through))
        .collect();
    let digest_rows: Vec<ImportDigestRow> = planned
        .iter()
        .map(|r| ImportDigestRow {
            line: r.line,
            result: r.result.as_str(),
            fingerprint: r.fingerprint.clone(),
            flow: r.wire_flow.map(|f| f.as_str().to_owned()),
            category: r.category.clone(),
            rule_id: r.rule_id,
            manual_id: r.manual_match_id,
            manual_version: r.manual_match_version,
        })
        .collect();
    let preview_digest = import_preview_digest(
        &file_sha256,
        &params.account,
        params.period,
        period_certified,
        &digest_cov,
        &digest_rows,
    );

    let items: Vec<ImportPreviewItem> = planned
        .iter()
        .map(|r| ImportPreviewItem {
            line: r.line,
            result: r.result,
            day: r.day,
            merchant: r.merchant.clone(),
            amount: r.amount,
            flow: r.wire_flow,
            category: r.category.clone(),
            rule: r.rule_id.map(|id| ImportPreviewRule {
                id: id.to_string(),
                pattern: r.rule_pattern.clone().unwrap_or_default(),
            }),
            manual_match: r.manual_match_id.map(|id| id.to_string()),
            reason: r.reason.clone(),
        })
        .collect();

    let preview = ImportPreview {
        file_name: params.name.clone(),
        account: params.account.clone(),
        sha256: file_sha256,
        parser: PARSER_ID.to_owned(),
        preview: preview_digest,
        rows: n_new + n_dup + n_rej,
        new: n_new,
        duplicate: n_dup,
        rejected: n_rej,
        period: params.period.map(|(from, to)| DaySpan { from, to }),
        period_certified,
        warning,
        coverage_after,
        rows_from,
        rows_to,
        items,
    };

    Ok(ImportPlan {
        preview,
        rows: planned,
        file_sha256_bytes,
    })
}

pub(crate) async fn preview_import(
    db: &InsightsDb,
    now_ms: i64,
    params: ImportPreviewParams,
    csv_bytes: Vec<u8>,
) -> Result<ImportPreview, InsightsError> {
    let client = db.pool.get().await.map_err(map_pool_err)?;
    let today = load_today_clock(&client, now_ms).await?;
    let plan = build_import_plan(&client, &params, &csv_bytes, today.local).await?;
    Ok(plan.preview)
}

pub(crate) async fn get_wealth(
    db: &InsightsDb,
    now_ms: i64,
    range: &str,
    ccy: WealthCcy,
    scope: WealthScope,
) -> Result<WealthResponse, InsightsError> {
    let client = db.pool.get().await.map_err(map_pool_err)?;
    let today = load_today_clock(&client, now_ms).await?;
    let collector = load_collector_sources(&client, today, now_ms).await?;
    let manual = load_manual_sources(&client, today.local).await?;
    let wf = load_wealth_facts(&client, today.local).await?;

    let all_collector: Vec<Source> = collector.iter().map(|(s, _)| s.clone()).collect();
    let mut dep_sources = filter_sources(&all_collector, &["fx", "yahoo", "coingecko"], false);
    dep_sources.extend(manual);

    let envelope = Envelope {
        as_of: now_ms,
        today,
        sources: dep_sources,
        errors: BTreeMap::new(),
    };
    compute_wealth(&wf, envelope, today.local, range, ccy, scope)
        .map(|c| c.response)
        .map_err(|msg| InsightsError::BadRequest {
            field: Some("range".to_owned()),
            message: msg.to_owned(),
        })
}
