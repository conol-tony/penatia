//! Read queries for [`super::InsightsDb`].
//!
//! Every multi-statement read executes inside a `REPEATABLE READ READ ONLY`
//! transaction (after any required `wealth.ensure_snapshots` fill), binds
//! temporal cutoffs (`fetched_at <= as_of`, `occurred_at <= fetched_at`,
//! `day <= source_today`), pushes indexed bounds into SQL, and propagates
//! decode/overflow errors honestly (Findings 6, 7, 8, 10, 12, 16; Fable 2, 6, 9).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use deadpool_postgres::GenericClient;
use penatia_insights::activity::{GithubEventRow, GithubFacts, GithubIndex, GithubObsRow, RepoRow};
use penatia_insights::csv_dbs::{CsvParseError, PARSER_ID, ParsedRow, parse_dbs_csv};
use penatia_insights::dates::{Day, Month, format_utc_rfc3339};
use penatia_insights::digest::{
    ImportDigestRow, import_preview_digest, rule_preview_digest, sha256_hex,
};
use penatia_insights::money::{Decimal, Money};
use penatia_insights::personal::{
    BatchRow, LedgerFacts, LedgerMeta, SubscriptionDecisionRow, TxRow, compute_coverage_after,
    compute_personal, dbs_csv_coverage_info,
};
use penatia_insights::ports::{ImportPreviewParams, InsightsError};
use penatia_insights::rules::{
    DupBank, DupBankKey, DupManual, RuleMatchType, StoredRule, find_matching_rule, merchant_key,
    pattern_from_merchant, plan_duplicates,
};
use penatia_insights::status::{
    CoverageReason, CoverageRow, CoverageState, SourceRow, derive_dbs_csv_source, derive_issues,
    derive_manual_source, derive_source_status, filter_sources,
};
use penatia_insights::types::{
    ActivityDayResponse, ActivityRepoResponse, ActivityResponse, Attention, AttentionLevel,
    AttentionView, BlockError, DayBasis, DaySpan, DayState, Envelope, ErrorKind, ExcludeReason,
    Flag, HoldingKind, ImportItemResult, ImportPreview, ImportPreviewItem, ImportPreviewRule,
    ImportWarning, PersonalResponse, PriceSource, ReviewSummary, RulePreviewResponse, Source,
    SourceAttentionReason, SourceKind, SourcesResponse, Status, SubscriptionDecisionKind,
    TodayClock, TodayPace, TodayResponse, TxFlow, WealthCcy, WealthResponse, WealthScope,
    WorkResponse,
};
use penatia_insights::wealth::{
    AccountRow, HoldingRow, PositionToday, SnapshotRow, ValuationRow, WealthFacts, compute_wealth,
};
use penatia_insights::work::{FxRate, ScheduledBill, WorkFacts, WorkObsRow, compute_work};

use super::{InsightsDb, map_pg_err, map_pool_err};

/// Default per-block statement timeout in milliseconds for aggregate reads
/// (`GET /today`), leaving headroom inside the 4-second request deadline.
const BLOCK_TIMEOUT_MS: u64 = 1_200;

async fn begin_read_snapshot(
    client: &mut deadpool_postgres::Object,
) -> Result<deadpool_postgres::Transaction<'_>, InsightsError> {
    client
        .build_transaction()
        .isolation_level(tokio_postgres::IsolationLevel::RepeatableRead)
        .read_only(true)
        .start()
        .await
        .map_err(map_pg_err)
}

fn block_error_kind(err: &InsightsError) -> BlockError {
    match err {
        InsightsError::Timeout(_) => BlockError::Timeout,
        _ => BlockError::Unavailable,
    }
}

/// Parse PostgreSQL `SHOW statement_timeout` text (e.g. `"5s"`, `"1200ms"`, `"0"`)
/// into milliseconds (`None` if disabled / `0`).
fn parse_pg_timeout_ms(raw: &str) -> Option<u64> {
    let s = raw.trim();
    if s == "0" {
        return None;
    }
    if let Some(ms) = s.strip_suffix("ms") {
        return ms.trim().parse::<u64>().ok().filter(|&v| v > 0);
    }
    if let Some(sec) = s.strip_suffix('s') {
        return sec
            .trim()
            .parse::<u64>()
            .ok()
            .filter(|&v| v > 0)
            .map(|v| v.saturating_mul(1_000));
    }
    if let Some(min) = s.strip_suffix("min") {
        return min
            .trim()
            .parse::<u64>()
            .ok()
            .filter(|&v| v > 0)
            .map(|v| v.saturating_mul(60_000));
    }
    s.parse::<u64>().ok().filter(|&v| v > 0)
}

async fn effective_block_timeout_ms<C: GenericClient>(client: &C) -> Result<u64, InsightsError> {
    let row = client
        .query_one("SHOW statement_timeout", &[])
        .await
        .map_err(map_pg_err)?;
    let raw: String = row.get(0);
    Ok(match parse_pg_timeout_ms(&raw) {
        Some(existing) => existing.min(BLOCK_TIMEOUT_MS),
        None => BLOCK_TIMEOUT_MS,
    })
}

async fn ensure_wealth_snapshots(
    client: &mut deadpool_postgres::Object,
    today_local: Day,
    timeout_ms: Option<u64>,
) -> Result<(), InsightsError> {
    let today_str = today_local.to_string();
    let tx = client.transaction().await.map_err(map_pg_err)?;
    if let Some(ms) = timeout_ms {
        tx.batch_execute(&format!("SET LOCAL statement_timeout = '{ms}ms'"))
            .await
            .map_err(map_pg_err)?;
    }
    tx.execute(
        "SELECT wealth.ensure_snapshots(($1::text)::date)",
        &[&today_str],
    )
    .await
    .map_err(map_pg_err)?;
    tx.commit().await.map_err(map_pg_err)?;
    Ok(())
}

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
    let offset_minutes = match row {
        Some(r) => r.get::<_, String>(0).trim().parse::<i32>().map_err(|_| {
            InsightsError::Unavailable("invalid local_utc_offset_minutes setting".to_owned())
        })?,
        None => 480,
    };
    let utc = Day::try_from_utc_millis(now_ms)
        .map_err(|_| InsightsError::Unavailable("invalid evaluation timestamp".to_owned()))?;
    let local = Day::try_from_local_millis(now_ms, offset_minutes)
        .map_err(|_| InsightsError::Unavailable("invalid local_utc_offset_minutes".to_owned()))?;
    Ok(TodayClock {
        utc,
        local,
        utc_offset_minutes: offset_minutes,
    })
}

pub(crate) async fn load_collector_sources<C: GenericClient>(
    client: &C,
    today: TodayClock,
    now_ms: i64,
) -> Result<Vec<(Source, i32)>, InsightsError> {
    let as_of_str = format_utc_rfc3339(now_ms);
    let today_local_str = today.local.to_string();
    let today_utc_str = today.utc.to_string();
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
                   AND c.fetched_at <= ($1::text)::timestamptz
                   AND c.day <= CASE WHEN s.day_basis = 'local'
                                     THEN ($2::text)::date
                                     ELSE ($3::text)::date END
                 ORDER BY c.day DESC
                 LIMIT 1
             ) nc ON true
             ORDER BY s.sort, s.id",
            &[&as_of_str, &today_local_str, &today_utc_str],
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
            _ => {
                return Err(InsightsError::Unavailable(
                    "invalid activity.source kind".to_owned(),
                ));
            }
        };
        let day_basis = match r.get::<_, &str>(7) {
            "local" => DayBasis::Local,
            "utc" => DayBasis::Utc,
            _ => {
                return Err(InsightsError::Unavailable(
                    "invalid activity.source day_basis".to_owned(),
                ));
            }
        };
        let covered_through = match r.get::<_, Option<String>>(16) {
            Some(s) => Some(Day::parse(&s).map_err(|_| {
                InsightsError::Unavailable("invalid covered_through date".to_owned())
            })?),
            None => None,
        };
        let last_error_kind = match r.get::<_, Option<&str>>(17) {
            Some("auth") => Some(ErrorKind::Auth),
            Some("rate_limited") => Some(ErrorKind::RateLimited),
            Some("network") => Some(ErrorKind::Network),
            Some("upstream") => Some(ErrorKind::Upstream),
            Some("parse") => Some(ErrorKind::Parse),
            Some(_) => {
                return Err(InsightsError::Unavailable(
                    "invalid last_error_kind".to_owned(),
                ));
            }
            None => None,
        };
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
            (None, None, None, None) => None,
            (Some(day_s), Some(st), reason_opt, Some(ts)) => {
                let day = Day::parse(&day_s)
                    .map_err(|_| InsightsError::Unavailable("invalid coverage day".to_owned()))?;
                let state = match st {
                    "complete" => CoverageState::Complete,
                    "partial" => {
                        let reason =
                            reason_opt.and_then(CoverageReason::parse).ok_or_else(|| {
                                InsightsError::Unavailable("invalid coverage reason".to_owned())
                            })?;
                        CoverageState::Partial(reason)
                    }
                    _ => {
                        return Err(InsightsError::Unavailable(
                            "invalid coverage state".to_owned(),
                        ));
                    }
                };
                Some(CoverageRow {
                    day,
                    state,
                    fetched_at: ts,
                })
            }
            _ => {
                return Err(InsightsError::Unavailable(
                    "corrupt coverage join row".to_owned(),
                ));
            }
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
    now_ms: i64,
) -> Result<Vec<Source>, InsightsError> {
    let today_str = today_local.to_string();
    let as_of_str = format_utc_rfc3339(now_ms);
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
                   AND val.fetched_at <= ($2::text)::timestamptz
                 ORDER BY val.day DESC
                 LIMIT 1
             ) v ON true
             WHERE h.kind = 'manual'
               AND h.opened_on <= ($1::text)::date
               AND (h.closed_on IS NULL OR h.closed_on > ($1::text)::date)
             ORDER BY a.sort, h.sort, h.id",
            &[&today_str, &as_of_str],
        )
        .await
        .map_err(map_pg_err)?;

    let mut out = Vec::with_capacity(rows.len());
    for r in rows {
        let id: String = r.get(0);
        let name: String = r.get(1);
        let liquid: bool = r.get(2);
        let latest = match (r.get::<_, Option<String>>(3), r.get::<_, Option<i64>>(4)) {
            (None, None) => None,
            (Some(ds), Some(ts)) => {
                let d = Day::parse(&ds)
                    .map_err(|_| InsightsError::Unavailable("invalid valuation day".to_owned()))?;
                Some((d, ts))
            }
            _ => {
                return Err(InsightsError::Unavailable(
                    "corrupt manual valuation join".to_owned(),
                ));
            }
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

pub(crate) fn decode_tx_row(r: &tokio_postgres::Row) -> Result<TxRow, InsightsError> {
    let day = Day::parse(&r.get::<_, String>(3))
        .map_err(|_| InsightsError::Unavailable("invalid transaction date".to_owned()))?;
    let amount = Money::parse_sql(&r.get::<_, String>(4))
        .map_err(|_| InsightsError::Unavailable("invalid transaction amount".to_owned()))?;
    Ok(TxRow {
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
    })
}

pub(crate) async fn load_import_batches<C: GenericClient>(
    client: &C,
) -> Result<Vec<BatchRow>, InsightsError> {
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
    let mut batches = Vec::with_capacity(batch_rows.len());
    for r in batch_rows {
        let period_from =
            match r.get::<_, Option<String>>(2) {
                Some(s) => Some(Day::parse(&s).map_err(|_| {
                    InsightsError::Unavailable("invalid batch period_from".to_owned())
                })?),
                None => None,
            };
        let period_to =
            match r.get::<_, Option<String>>(3) {
                Some(s) => Some(Day::parse(&s).map_err(|_| {
                    InsightsError::Unavailable("invalid batch period_to".to_owned())
                })?),
                None => None,
            };
        batches.push(BatchRow {
            id: r.get(0),
            account: r.get(1),
            period_from,
            period_to,
            imported_at: r.get(4),
        });
    }
    Ok(batches)
}

/// Load compact per-(account, month) bank-row presence for `dbs_csv` status and
/// `coverage` calculations without scanning individual transactions.
pub(crate) async fn load_bank_month_summaries<C: GenericClient>(
    client: &C,
    today_local: Day,
) -> Result<Vec<TxRow>, InsightsError> {
    let today_str = today_local.to_string();
    let rows = client
        .query(
            "SELECT account, max(booked_on)::text
             FROM ledger.transaction
             WHERE status <> 'superseded'
               AND origin = 'csv'
               AND booked_on <= ($1::text)::date
             GROUP BY account, date_trunc('month', booked_on)",
            &[&today_str],
        )
        .await
        .map_err(map_pg_err)?;
    let mut out = Vec::with_capacity(rows.len());
    for r in rows {
        let acct: String = r.get(0);
        let max_day_s: String = r.get(1);
        let booked_on = Day::parse(&max_day_s)
            .map_err(|_| InsightsError::Unavailable("invalid booked_on".to_owned()))?;
        out.push(TxRow {
            id: 0,
            version: 1,
            account: acct,
            booked_on,
            amount: Money::ZERO,
            ccy: "SGD".to_owned(),
            description: String::new(),
            merchant: String::new(),
            category: None,
            category_by: None,
            rule_pattern: None,
            flow: "spend".to_owned(),
            origin: "csv".to_owned(),
            status: "posted".to_owned(),
            duplicate_of: None,
            note: String::new(),
        });
    }
    Ok(out)
}

/// Load `dbs_csv` synthetic source and global `ReviewSummary` for `GET /sources`
/// using strictly bounded grouped SQL queries (Finding 6 / Fable 2).
async fn load_sources_ledger_summary<C: GenericClient>(
    client: &C,
    today_local: Day,
) -> Result<(ReviewSummary, Source), InsightsError> {
    let batches = load_import_batches(client).await?;
    let bank_summaries = load_bank_month_summaries(client, today_local).await?;
    let today_str = today_local.to_string();
    let rev_row = client
        .query_one(
            "SELECT
                 count(*) FILTER (WHERE duplicate_of IS NULL AND flow = 'spend' AND category IS NULL),
                 count(*) FILTER (WHERE duplicate_of IS NOT NULL),
                 max(to_char(booked_on, 'YYYY-MM')) FILTER (WHERE duplicate_of IS NOT NULL OR (flow = 'spend' AND category IS NULL))
             FROM ledger.transaction
             WHERE status <> 'superseded'
               AND NOT (origin = 'csv' AND booked_on > ($1::text)::date)",
            &[&today_str],
        )
        .await
        .map_err(map_pg_err)?;
    let uncategorised: i64 = rev_row.get(0);
    let duplicates: i64 = rev_row.get(1);
    let first_month = match rev_row.get::<_, Option<String>>(2) {
        Some(s) => Some(
            Month::parse(&s)
                .map_err(|_| InsightsError::Unavailable("invalid review month".to_owned()))?,
        ),
        None => None,
    };
    let review = ReviewSummary {
        total: uncategorised + duplicates,
        uncategorised,
        duplicates,
        first_month,
    };
    let (has_b, has_p, ct, last_at) = dbs_csv_coverage_info(&batches, &bank_summaries, today_local);
    let dbs_csv = derive_dbs_csv_source(has_b, has_p, ct, last_at);
    Ok((review, dbs_csv))
}

/// Load bounded ledger facts for a requested Personal month (or Today's current
/// month), using grouped SQL aggregates for global metadata and loading only
/// the 3-month window plus referenced duplicate partners and latest
/// subscription history rows (Finding 6 / Fable 2).
pub(crate) async fn load_personal_facts<C: GenericClient>(
    client: &C,
    today_local: Day,
    req_month: Month,
) -> Result<(LedgerFacts, Source), InsightsError> {
    let batches = load_import_batches(client).await?;
    let today_str = today_local.to_string();
    let req_month_str = req_month.to_string();

    // 1. Bounded window: [req_month - 2 months, req_month end] (covers prev_month,
    //    req_month, and 3-consecutive-month subscription candidate window)
    let win_from = req_month.prev().prev().first_day().to_string();
    let win_to = req_month.last_day().to_string();
    let req_from = req_month.first_day().to_string();
    let req_to = req_month.last_day().to_string();

    let tx_rows = client
        .query(
            "WITH base_rows AS (
                 SELECT t.id
                 FROM ledger.transaction t
                 WHERE t.status <> 'superseded'
                   AND t.booked_on BETWEEN ($1::text)::date AND ($2::text)::date
                   AND NOT (t.origin = 'csv' AND t.booked_on > ($3::text)::date)
             ),
             dup_partners AS (
                 SELECT t.duplicate_of AS id
                 FROM ledger.transaction t
                 WHERE t.status <> 'superseded'
                   AND t.booked_on BETWEEN ($4::text)::date AND ($5::text)::date
                   AND t.duplicate_of IS NOT NULL
                   AND NOT (t.origin = 'csv' AND t.booked_on > ($3::text)::date)
             ),
             sub_history AS (
                 SELECT id FROM (
                     SELECT t.id,
                            row_number() OVER (
                                PARTITION BY upper(regexp_replace(btrim(t.merchant), '\\s+', ' ', 'g'))
                                ORDER BY t.booked_on DESC, t.id DESC
                            ) AS rn
                     FROM ledger.transaction t
                     WHERE t.status <> 'superseded'
                       AND t.duplicate_of IS NULL
                       AND t.flow = 'spend'
                       AND t.amount < 0
                       AND t.booked_on <= ($2::text)::date
                       AND NOT (t.origin = 'csv' AND t.booked_on > ($3::text)::date)
                       AND (
                           t.category = 'Subscriptions'
                           OR upper(regexp_replace(btrim(t.merchant), '\\s+', ' ', 'g'))
                              IN (SELECT merchant_key FROM ledger.subscription_decision)
                       )
                 ) ranked
                 WHERE rn <= 3
             ),
             all_ids AS (
                 SELECT id FROM base_rows
                 UNION
                 SELECT id FROM dup_partners
                 UNION
                 SELECT id FROM sub_history
             )
             SELECT t.id, t.version, t.account, t.booked_on::text, t.amount::text, t.ccy,
                    t.description, t.merchant, t.category, t.category_by, r.pattern,
                    t.flow, t.origin, t.status, t.duplicate_of, t.note
             FROM ledger.transaction t
             JOIN all_ids a ON a.id = t.id
             LEFT JOIN ledger.rule r ON r.id = t.rule_id
             ORDER BY t.booked_on DESC, t.id DESC",
            &[&win_from, &win_to, &today_str, &req_from, &req_to],
        )
        .await
        .map_err(map_pg_err)?;

    let mut transactions = Vec::with_capacity(tx_rows.len());
    for r in &tx_rows {
        transactions.push(decode_tx_row(r)?);
    }

    // 2. SQL aggregates for global metadata
    let month_rows = client
        .query(
            "SELECT DISTINCT to_char(booked_on, 'YYYY-MM')
             FROM ledger.transaction
             WHERE status <> 'superseded'
               AND NOT (origin = 'csv' AND booked_on > ($1::text)::date)",
            &[&today_str],
        )
        .await
        .map_err(map_pg_err)?;
    let mut months = Vec::with_capacity(month_rows.len());
    for r in month_rows {
        let s: String = r.get(0);
        months.push(
            Month::parse(&s)
                .map_err(|_| InsightsError::Unavailable("invalid month key".to_owned()))?,
        );
    }

    let acct_rows = client
        .query("SELECT DISTINCT account FROM ledger.transaction", &[])
        .await
        .map_err(map_pg_err)?;
    let accounts: Vec<String> = acct_rows.into_iter().map(|r| r.get(0)).collect();

    let recent_rows = client
        .query(
            "SELECT merchant FROM (
                 SELECT DISTINCT ON (merchant) merchant, booked_on, id
                 FROM ledger.transaction
                 WHERE status <> 'superseded'
                   AND flow = 'spend'
                   AND NOT (origin = 'csv' AND booked_on > ($1::text)::date)
                 ORDER BY merchant, booked_on DESC, id DESC
             ) s
             ORDER BY booked_on DESC, id DESC
             LIMIT 14",
            &[&today_str],
        )
        .await
        .map_err(map_pg_err)?;
    let merchants_recent: Vec<String> = recent_rows.into_iter().map(|r| r.get(0)).collect();

    let rev_row = client
        .query_one(
            "SELECT
                 count(*) FILTER (WHERE duplicate_of IS NULL AND flow = 'spend' AND category IS NULL),
                 count(*) FILTER (WHERE duplicate_of IS NOT NULL),
                 max(to_char(booked_on, 'YYYY-MM')) FILTER (WHERE duplicate_of IS NOT NULL OR (flow = 'spend' AND category IS NULL)),
                 max(to_char(booked_on, 'YYYY-MM')) FILTER (WHERE to_char(booked_on, 'YYYY-MM') <> $2 AND (duplicate_of IS NOT NULL OR (flow = 'spend' AND category IS NULL)))
             FROM ledger.transaction
             WHERE status <> 'superseded'
               AND NOT (origin = 'csv' AND booked_on > ($1::text)::date)",
            &[&today_str, &req_month_str],
        )
        .await
        .map_err(map_pg_err)?;
    let uncategorised: i64 = rev_row.get(0);
    let duplicates: i64 = rev_row.get(1);
    let first_month = match rev_row.get::<_, Option<String>>(2) {
        Some(s) => Some(
            Month::parse(&s)
                .map_err(|_| InsightsError::Unavailable("invalid review month".to_owned()))?,
        ),
        None => None,
    };
    let next_review_month = match rev_row.get::<_, Option<String>>(3) {
        Some(s) => Some(
            Month::parse(&s)
                .map_err(|_| InsightsError::Unavailable("invalid next review month".to_owned()))?,
        ),
        None => None,
    };
    let review_summary = ReviewSummary {
        total: uncategorised + duplicates,
        uncategorised,
        duplicates,
        first_month,
    };

    let hist_row = client
        .query_one(
            "SELECT count(DISTINCT date_trunc('month', booked_on)) >= 2
             FROM ledger.transaction
             WHERE status <> 'superseded'
               AND booked_on <= ($1::text)::date
               AND NOT (origin = 'csv' AND booked_on > ($2::text)::date)",
            &[&win_to, &today_str],
        )
        .await
        .map_err(map_pg_err)?;
    let has_two_history_months: bool = hist_row.get(0);

    // 3. Decisions, categories, personal budget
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
    let mut decisions = Vec::with_capacity(dec_rows.len());
    for r in dec_rows {
        let decision = match r.get::<_, &str>(1) {
            "confirmed" => SubscriptionDecisionKind::Confirmed,
            "dismissed" => SubscriptionDecisionKind::Dismissed,
            _ => {
                return Err(InsightsError::Unavailable(
                    "invalid subscription decision".to_owned(),
                ));
            }
        };
        decisions.push(SubscriptionDecisionRow {
            merchant_key: r.get(0),
            decision,
            decided_at: r.get(2),
        });
    }

    let cat_rows = client
        .query("SELECT name FROM ledger.category ORDER BY sort, name", &[])
        .await
        .map_err(map_pg_err)?;
    let categories: Vec<String> = cat_rows.into_iter().map(|r| r.get(0)).collect();

    let month_first_str = req_month.first_day().to_string();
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
    let budget = match bud_row.and_then(|r| r.get::<_, Option<String>>(0)) {
        Some(s) => Some(
            Money::parse_sql(&s)
                .map_err(|_| InsightsError::Unavailable("invalid personal budget".to_owned()))?,
        ),
        None => None,
    };

    // 4. Synthetic dbs_csv source for envelope
    let bank_summaries = load_bank_month_summaries(client, today_local).await?;
    let (has_b, has_p, ct, last_at) = dbs_csv_coverage_info(&batches, &bank_summaries, today_local);
    let dbs_csv = derive_dbs_csv_source(has_b, has_p, ct, last_at);

    Ok((
        LedgerFacts {
            batches,
            transactions,
            decisions,
            categories,
            budget,
            meta: Some(LedgerMeta {
                months,
                accounts,
                merchants_recent,
                review_summary,
                next_review_month,
                has_two_history_months,
            }),
        },
        dbs_csv,
    ))
}

/// Bounded subscription loader used by `put_subscription` (Finding 6 / Fable 2).
pub(crate) async fn load_subscription_facts<C: GenericClient>(
    client: &C,
    today_local: Day,
    viewing_month: Month,
) -> Result<(Vec<TxRow>, Vec<SubscriptionDecisionRow>, bool), InsightsError> {
    let (lf, _) = load_personal_facts(client, today_local, viewing_month).await?;
    let has_two = lf.meta.as_ref().is_some_and(|m| m.has_two_history_months);
    Ok((lf.transactions, lf.decisions, has_two))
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
        let mt = RuleMatchType::parse(r.get::<_, &str>(2))
            .ok_or_else(|| InsightsError::Unavailable("invalid rule match_type".to_owned()))?;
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

/// Query scope for bounded GitHub reads (Finding 6 / Fable 2).
struct GithubLoadScope {
    obs_from: Day,
    obs_to: Day,
    ev_from: Day,
    ev_to: Day,
    include_ci_runs: bool,
    include_last_commit: bool,
    repo_entity: Option<String>,
}

async fn load_github_facts_bounded<C: GenericClient>(
    client: &C,
    gh_source: Source,
    gh_lag_s: i32,
    now_ms: i64,
    today_utc: Day,
    scope: GithubLoadScope,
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
    let mut repos = Vec::with_capacity(repo_rows.len());
    for r in repo_rows {
        let slot = match r.get::<_, Option<i16>>(2) {
            Some(v) => Some(
                u8::try_from(v)
                    .map_err(|_| InsightsError::Unavailable("invalid repo slot".to_owned()))?,
            ),
            None => None,
        };
        repos.push(RepoRow {
            id: r.get(0),
            name: r.get(1),
            slot,
            hidden: r.get(3),
            added_at: r.get(4),
        });
    }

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

    let as_of_str = format_utc_rfc3339(now_ms);
    let obs_from_str = scope.obs_from.to_string();
    let obs_to_str = scope.obs_to.min(today_utc).to_string();
    let today_str = today_utc.to_string();

    let cov_rows = client
        .query(
            "SELECT day::text, state, reason,
                    round(extract(epoch FROM fetched_at) * 1000)::bigint
             FROM activity.coverage
             WHERE source = 'github'
               AND day BETWEEN ($1::text)::date AND ($2::text)::date
               AND fetched_at <= ($3::text)::timestamptz",
            &[&obs_from_str, &obs_to_str, &as_of_str],
        )
        .await
        .map_err(map_pg_err)?;
    let mut coverage = HashMap::with_capacity(cov_rows.len());
    for r in cov_rows {
        let day = Day::parse(&r.get::<_, String>(0))
            .map_err(|_| InsightsError::Unavailable("invalid github coverage day".to_owned()))?;
        let state = match (r.get::<_, &str>(1), r.get::<_, Option<&str>>(2)) {
            ("complete", _) => CoverageState::Complete,
            ("partial", Some(rs)) => {
                let reason = CoverageReason::parse(rs).ok_or_else(|| {
                    InsightsError::Unavailable("invalid github coverage reason".to_owned())
                })?;
                CoverageState::Partial(reason)
            }
            _ => {
                return Err(InsightsError::Unavailable(
                    "invalid github coverage state".to_owned(),
                ));
            }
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
               AND day BETWEEN ($1::text)::date AND ($2::text)::date
               AND fetched_at <= ($3::text)::timestamptz",
            &[&obs_from_str, &obs_to_str, &as_of_str],
        )
        .await
        .map_err(map_pg_err)?;
    let mut observations = Vec::with_capacity(obs_rows.len());
    for r in obs_rows {
        let day = Day::parse(&r.get::<_, String>(2))
            .map_err(|_| InsightsError::Unavailable("invalid github obs day".to_owned()))?;
        observations.push(GithubObsRow {
            metric: r.get(0),
            entity: r.get(1),
            day,
            value: r.get(3),
        });
    }

    let mut last_commit_by_repo = HashMap::new();
    if scope.include_last_commit {
        let last_commit_rows = client
            .query(
                "SELECT entity, max(day)::text
                 FROM activity.observation
                 WHERE source = 'github' AND metric = 'commits' AND value > 0
                   AND day <= ($1::text)::date
                   AND fetched_at <= ($2::text)::timestamptz
                 GROUP BY entity",
                &[&today_str, &as_of_str],
            )
            .await
            .map_err(map_pg_err)?;
        for r in last_commit_rows {
            if let Some(ds) = r.get::<_, Option<String>>(1) {
                let d = Day::parse(&ds).map_err(|_| {
                    InsightsError::Unavailable("invalid last_commit date".to_owned())
                })?;
                last_commit_by_repo.insert(r.get::<_, String>(0), d);
            }
        }
    }

    let ev_start_ts = format!("{}T00:00:00Z", scope.ev_from);
    let ev_end_ts = format!("{}T00:00:00Z", scope.ev_to.min(today_utc).add_days(1));

    let mut events = Vec::new();
    if scope.include_ci_runs {
        let ci_rows = client
            .query(
                "SELECT external_id, kind, entity,
                        round(extract(epoch FROM occurred_at) * 1000)::bigint,
                        coalesce(title, ''), url, attrs::text
                 FROM activity.event
                 WHERE source = 'github'
                   AND kind = 'ci_run'
                   AND occurred_at >= ($1::text)::timestamptz
                   AND occurred_at < ($2::text)::timestamptz
                   AND fetched_at <= ($3::text)::timestamptz
                   AND occurred_at <= fetched_at
                   AND occurred_at <= ($3::text)::timestamptz
                   AND ($4::text IS NULL OR entity = $4)",
                &[&ev_start_ts, &ev_end_ts, &as_of_str, &scope.repo_entity],
            )
            .await
            .map_err(map_pg_err)?;
        for r in ci_rows {
            let attrs_txt: String = r.get(6);
            let attrs = serde_json::from_str(&attrs_txt)
                .map_err(|_| InsightsError::Unavailable("invalid event attrs JSON".to_owned()))?;
            events.push(GithubEventRow {
                external_id: r.get(0),
                kind: r.get(1),
                entity: r.get(2),
                occurred_at: r.get(3),
                title: r.get(4),
                url: r.get(5),
                attrs,
            });
        }
    }

    let pr_rows = client
        .query(
            "SELECT external_id, kind, entity,
                    round(extract(epoch FROM occurred_at) * 1000)::bigint,
                    coalesce(title, ''), url, attrs::text
             FROM activity.event
             WHERE source = 'github'
               AND kind = 'pull_request'
               AND fetched_at <= ($3::text)::timestamptz
               AND occurred_at <= fetched_at
               AND occurred_at <= ($3::text)::timestamptz
               AND ($4::text IS NULL OR entity = $4)
               AND (
                   (occurred_at >= ($1::text)::timestamptz AND occurred_at < ($2::text)::timestamptz)
                   OR (attrs->>'opened_at' >= $1 AND attrs->>'opened_at' < $2)
                   OR (attrs->>'merged_at' >= $1 AND attrs->>'merged_at' < $2)
                   OR (attrs->>'closed_at' >= $1 AND attrs->>'closed_at' < $2)
               )",
            &[&ev_start_ts, &ev_end_ts, &as_of_str, &scope.repo_entity],
        )
        .await
        .map_err(map_pg_err)?;
    for r in pr_rows {
        let attrs_txt: String = r.get(6);
        let attrs = serde_json::from_str(&attrs_txt)
            .map_err(|_| InsightsError::Unavailable("invalid event attrs JSON".to_owned()))?;
        events.push(GithubEventRow {
            external_id: r.get(0),
            kind: r.get(1),
            entity: r.get(2),
            occurred_at: r.get(3),
            title: r.get(4),
            url: r.get(5),
            attrs,
        });
    }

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
    now_ms: i64,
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
    let as_of_str = format_utc_rfc3339(now_ms);

    let cov_rows = client
        .query(
            "SELECT source, day::text, state, reason,
                    round(extract(epoch FROM fetched_at) * 1000)::bigint
             FROM activity.coverage
             WHERE source IN ('anthropic', 'openai', 'openrouter', 'aws', 'fixed')
               AND day BETWEEN ($1::text)::date AND ($2::text)::date
               AND fetched_at <= ($3::text)::timestamptz",
            &[&from_str, &today_utc_str, &as_of_str],
        )
        .await
        .map_err(map_pg_err)?;
    let mut coverage = HashMap::with_capacity(cov_rows.len());
    for r in cov_rows {
        let src: String = r.get(0);
        let day = Day::parse(&r.get::<_, String>(1))
            .map_err(|_| InsightsError::Unavailable("invalid work coverage day".to_owned()))?;
        let state = match (r.get::<_, &str>(2), r.get::<_, Option<&str>>(3)) {
            ("complete", _) => CoverageState::Complete,
            ("partial", Some(rs)) => {
                let reason = CoverageReason::parse(rs).ok_or_else(|| {
                    InsightsError::Unavailable("invalid work coverage reason".to_owned())
                })?;
                CoverageState::Partial(reason)
            }
            _ => {
                return Err(InsightsError::Unavailable(
                    "invalid work coverage state".to_owned(),
                ));
            }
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
               AND day BETWEEN ($1::text)::date AND ($2::text)::date
               AND fetched_at <= ($3::text)::timestamptz",
            &[&from_str, &today_utc_str, &as_of_str],
        )
        .await
        .map_err(map_pg_err)?;
    let mut observations = Vec::with_capacity(obs_rows.len());
    for r in obs_rows {
        let day = Day::parse(&r.get::<_, String>(3))
            .map_err(|_| InsightsError::Unavailable("invalid work obs day".to_owned()))?;
        observations.push(WorkObsRow {
            source: r.get(0),
            metric: r.get(1),
            entity: r.get(2),
            day,
            value_text: r.get(4),
            unit: r.get(5),
            estimated: r.get(6),
        });
    }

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
        let amt = match r.get::<_, Option<String>>(1) {
            Some(s) => Some(
                Money::parse_sql(&s)
                    .map_err(|_| InsightsError::Unavailable("invalid work budget".to_owned()))?,
            ),
            None => None,
        };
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
    let mut scheduled_bills = Vec::with_capacity(bill_rows.len());
    for r in bill_rows {
        let day = Day::parse(&r.get::<_, String>(2))
            .map_err(|_| InsightsError::Unavailable("invalid bill schedule day".to_owned()))?;
        let amount = Money::parse_sql(&r.get::<_, String>(3))
            .map_err(|_| InsightsError::Unavailable("invalid bill schedule amount".to_owned()))?;
        scheduled_bills.push(ScheduledBill {
            bill_id: r.get(0),
            name: r.get(1),
            day,
            amount,
        });
    }

    let today_local_str = today.local.to_string();
    let fx_row = client
        .query_opt(
            "SELECT day::text, value::text
             FROM activity.observation
             WHERE source = 'fx' AND metric = 'rate' AND entity = 'USD/SGD'
               AND day <= ($1::text)::date
               AND (($1::text)::date - day) <= 5
               AND fetched_at <= ($2::text)::timestamptz
             ORDER BY day DESC
             LIMIT 1",
            &[&today_local_str, &as_of_str],
        )
        .await
        .map_err(map_pg_err)?;
    let latest_fx = match fx_row {
        Some(r) => {
            let day = Day::parse(&r.get::<_, String>(0))
                .map_err(|_| InsightsError::Unavailable("invalid fx day".to_owned()))?;
            let rate_text: String = r.get(1);
            let rate = Decimal::parse_sql(rate_text.trim())
                .map_err(|_| InsightsError::Unavailable("invalid fx rate".to_owned()))?;
            Some(FxRate {
                day,
                rate_text,
                rate,
            })
        }
        None => None,
    };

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

/// Load wealth facts bounded to `series_from..=today_local` plus the three
/// 6-day change anchor windows (or only `today_local` when `include_anchors == false`),
/// and bounded valuations (all `bal:` for open manual holdings + top 10 rows per
/// `(subject, ccy)` for market holdings). Caller must call `ensure_wealth_snapshots`
/// first when outside a write transaction.
pub(crate) async fn load_wealth_facts_bounded<C: GenericClient>(
    client: &C,
    today_local: Day,
    series_from: Day,
    now_ms: i64,
    include_anchors: bool,
) -> Result<WealthFacts, InsightsError> {
    let today_str = today_local.to_string();
    let as_of_str = format_utc_rfc3339(now_ms);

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
    let mut holdings = Vec::with_capacity(hold_rows.len());
    for r in hold_rows {
        let opened_on = Day::parse(&r.get::<_, String>(10))
            .map_err(|_| InsightsError::Unavailable("invalid holding opened_on".to_owned()))?;
        let closed_on =
            match r.get::<_, Option<String>>(11) {
                Some(s) => Some(Day::parse(&s).map_err(|_| {
                    InsightsError::Unavailable("invalid holding closed_on".to_owned())
                })?),
                None => None,
            };
        let kind = match r.get::<_, &str>(6) {
            "manual" => HoldingKind::Manual,
            "market" => HoldingKind::Market,
            _ => {
                return Err(InsightsError::Unavailable(
                    "invalid holding kind".to_owned(),
                ));
            }
        };
        let price_source = match r.get::<_, Option<&str>>(8) {
            Some(s) => Some(PriceSource::parse(s).ok_or_else(|| {
                InsightsError::Unavailable("invalid holding price_source".to_owned())
            })?),
            None => None,
        };
        holdings.push(HoldingRow {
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
        });
    }

    if holdings.is_empty() {
        return Ok(WealthFacts {
            accounts,
            holdings,
            snapshots: Vec::new(),
            positions_today: HashMap::new(),
            valuations: Vec::new(),
        });
    }

    let snap_rows = if include_anchors {
        let s_from = series_from.to_string();
        let d_hi = today_local.sub_days(1);
        let d_lo = d_hi.sub_days(5);
        let m_hi = today_local.month().prev().last_day();
        let m_lo = m_hi.sub_days(5);
        let y_hi = Day::from_ymd(today_local.year() - 1, 12, 31)
            .map_err(|_| InsightsError::Unavailable("invalid anchor date".to_owned()))?;
        let y_lo = y_hi.sub_days(5);
        client
            .query(
                "SELECT day::text, holding_id, value_native::text, ccy,
                        usd_sgd::text, fx_day::text, input_day::text, state
                 FROM wealth.snapshot
                 WHERE (day BETWEEN ($1::text)::date AND ($2::text)::date)
                    OR (day BETWEEN ($3::text)::date AND ($4::text)::date)
                    OR (day BETWEEN ($5::text)::date AND ($6::text)::date)
                    OR (day BETWEEN ($7::text)::date AND ($8::text)::date)",
                &[
                    &s_from,
                    &today_str,
                    &d_lo.to_string(),
                    &d_hi.to_string(),
                    &m_lo.to_string(),
                    &m_hi.to_string(),
                    &y_lo.to_string(),
                    &y_hi.to_string(),
                ],
            )
            .await
            .map_err(map_pg_err)?
    } else {
        client
            .query(
                "SELECT day::text, holding_id, value_native::text, ccy,
                        usd_sgd::text, fx_day::text, input_day::text, state
                 FROM wealth.snapshot
                 WHERE day = ($1::text)::date",
                &[&today_str],
            )
            .await
            .map_err(map_pg_err)?
    };

    let mut snapshots = Vec::with_capacity(snap_rows.len());
    for r in snap_rows {
        let day = Day::parse(&r.get::<_, String>(0))
            .map_err(|_| InsightsError::Unavailable("invalid snapshot day".to_owned()))?;
        let value_native = match r.get::<_, Option<String>>(2) {
            Some(s) => Some(Money::parse_sql(&s).map_err(|_| {
                InsightsError::Unavailable("invalid snapshot value_native".to_owned())
            })?),
            None => None,
        };
        let usd_sgd = match r.get::<_, Option<String>>(4) {
            Some(s) => {
                let d = Decimal::parse_sql(s.trim()).map_err(|_| {
                    InsightsError::Unavailable("invalid snapshot usd_sgd".to_owned())
                })?;
                Some((s, d))
            }
            None => None,
        };
        let fx_day =
            match r.get::<_, Option<String>>(5) {
                Some(s) => Some(Day::parse(&s).map_err(|_| {
                    InsightsError::Unavailable("invalid snapshot fx_day".to_owned())
                })?),
                None => None,
            };
        let input_day = match r.get::<_, Option<String>>(6) {
            Some(s) => Some(Day::parse(&s).map_err(|_| {
                InsightsError::Unavailable("invalid snapshot input_day".to_owned())
            })?),
            None => None,
        };
        snapshots.push(SnapshotRow {
            day,
            holding_id: r.get(1),
            value_native,
            ccy: r.get::<_, String>(3).trim().to_owned(),
            usd_sgd,
            fx_day,
            input_day,
            state: r.get(7),
        });
    }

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
        let cost_total = match r.get::<_, Option<String>>(2) {
            Some(s) => Some(Money::parse_sql(&s).map_err(|_| {
                InsightsError::Unavailable("invalid position cost_total".to_owned())
            })?),
            None => None,
        };
        positions_today.insert(
            r.get::<_, String>(0),
            PositionToday {
                quantity_text: r.get(1),
                cost_total,
            },
        );
    }

    // Load all bal: rows for active manual holdings + latest 10 rows per (subject, ccy)
    // for active market holdings (covers 5 distinct days even when every day has both
    // fetched and manual quotes, plus last_good fallback).
    let mut bal_subjects: Vec<String> = Vec::new();
    let mut px_subjects: Vec<String> = Vec::new();
    for h in &holdings {
        if h.opened_on <= today_local && h.closed_on.is_none_or(|c| today_local < c) {
            match h.kind {
                HoldingKind::Manual => bal_subjects.push(format!("bal:{}", h.id)),
                HoldingKind::Market => {
                    if let Some(ref sym) = h.symbol {
                        let s = format!("px:{sym}");
                        if !px_subjects.contains(&s) {
                            px_subjects.push(s);
                        }
                    }
                }
            }
        }
    }

    let mut valuations = Vec::new();
    if !bal_subjects.is_empty() {
        let rows = client
            .query(
                "SELECT subject, ccy, day::text, source, value::text,
                        round(extract(epoch FROM fetched_at) * 1000)::bigint
                 FROM wealth.valuation
                 WHERE subject = ANY($1)
                   AND source = 'manual'
                   AND day <= ($2::text)::date
                   AND fetched_at <= ($3::text)::timestamptz",
                &[&bal_subjects, &today_str, &as_of_str],
            )
            .await
            .map_err(map_pg_err)?;
        for r in rows {
            let day = Day::parse(&r.get::<_, String>(2))
                .map_err(|_| InsightsError::Unavailable("invalid valuation day".to_owned()))?;
            let source = PriceSource::parse(r.get::<_, &str>(3))
                .ok_or_else(|| InsightsError::Unavailable("invalid valuation source".to_owned()))?;
            valuations.push(ValuationRow {
                subject: r.get(0),
                ccy: r.get::<_, String>(1).trim().to_owned(),
                day,
                source,
                value_text: r.get(4),
                fetched_at: r.get(5),
            });
        }
    }
    if !px_subjects.is_empty() {
        let rows = client
            .query(
                "SELECT subject, ccy, day::text, source, value::text, fetched_ms
                 FROM (
                     SELECT subject, ccy, day, source, value,
                            round(extract(epoch FROM fetched_at) * 1000)::bigint AS fetched_ms,
                            row_number() OVER (
                                PARTITION BY subject, ccy, source
                                ORDER BY day DESC
                            ) AS rn
                     FROM wealth.valuation
                     WHERE subject = ANY($1)
                       AND day <= ($2::text)::date
                       AND fetched_at <= ($3::text)::timestamptz
                 ) ranked
                 WHERE rn <= 5",
                &[&px_subjects, &today_str, &as_of_str],
            )
            .await
            .map_err(map_pg_err)?;
        for r in rows {
            let day = Day::parse(&r.get::<_, String>(2))
                .map_err(|_| InsightsError::Unavailable("invalid valuation day".to_owned()))?;
            let source = PriceSource::parse(r.get::<_, &str>(3))
                .ok_or_else(|| InsightsError::Unavailable("invalid valuation source".to_owned()))?;
            valuations.push(ValuationRow {
                subject: r.get(0),
                ccy: r.get::<_, String>(1).trim().to_owned(),
                day,
                source,
                value_text: r.get(4),
                fetched_at: r.get(5),
            });
        }
    }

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
    dbs_csv: Option<Source>,
) -> Vec<Source> {
    let mut all =
        Vec::with_capacity(collector.len() + manual.len() + usize::from(dbs_csv.is_some()));
    for (s, _) in collector {
        all.push(s.clone());
    }
    all.extend(manual);
    if let Some(d) = dbs_csv {
        all.push(d);
    }
    all
}

pub(crate) async fn get_sources(
    db: &InsightsDb,
    now_ms: i64,
) -> Result<SourcesResponse, InsightsError> {
    let mut client = db.pool.get().await.map_err(map_pool_err)?;
    let today_pre = load_today_clock(&client, now_ms).await?;
    // Wealth is required on /sources (only `review` is a named block in `errors`, §2.3 & Fable 6).
    ensure_wealth_snapshots(&mut client, today_pre.local, None).await?;

    let tx = begin_read_snapshot(&mut client).await?;
    let today = load_today_clock(&tx, now_ms).await?;
    let collector = load_collector_sources(&tx, today, now_ms).await?;
    let manual = load_manual_sources(&tx, today.local, now_ms).await?;

    let mut errors = BTreeMap::new();

    // Isolated optional `review` block (Finding 8 / Fable 6):
    // never synthesize dbs_csv as `not_configured` when the ledger fails!
    tx.batch_execute("SAVEPOINT blk_review")
        .await
        .map_err(map_pg_err)?;
    let (review, dbs_csv) = match load_sources_ledger_summary(&tx, today.local).await {
        Ok((rev, src)) => {
            tx.batch_execute("RELEASE SAVEPOINT blk_review")
                .await
                .map_err(map_pg_err)?;
            (Some(rev), Some(src))
        }
        Err(e) => {
            tx.batch_execute("ROLLBACK TO SAVEPOINT blk_review")
                .await
                .map_err(map_pg_err)?;
            errors.insert("review".to_owned(), block_error_kind(&e));
            (None, None)
        }
    };

    // Today's holding exclusions for price:<holding_id> issues (required — propagates 503 on failure).
    let wf = load_wealth_facts_bounded(&tx, today.local, today.local, now_ms, false).await?;
    let dummy_env = Envelope {
        as_of: now_ms,
        today,
        sources: Vec::new(),
        errors: BTreeMap::new(),
    };
    let holding_excludes_today = compute_wealth(
        &wf,
        dummy_env,
        today.local,
        "7d",
        WealthCcy::Sgd,
        WealthScope::All,
    )
    .map_err(|_| InsightsError::Unavailable("wealth computation failed".to_owned()))?
    .holding_excludes_today;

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

fn attention_reason_to_exclude_reason(r: SourceAttentionReason) -> ExcludeReason {
    match r {
        SourceAttentionReason::Error => ExcludeReason::Error,
        SourceAttentionReason::Stale => ExcludeReason::Stale,
        SourceAttentionReason::NotConfigured => ExcludeReason::NotConfigured,
        SourceAttentionReason::Awaiting => ExcludeReason::Awaiting,
        SourceAttentionReason::Incomplete => ExcludeReason::Incomplete,
    }
}

pub(crate) async fn get_today(
    db: &InsightsDb,
    now_ms: i64,
) -> Result<TodayResponse, InsightsError> {
    let mut client = db.pool.get().await.map_err(map_pool_err)?;
    let today_pre = load_today_clock(&client, now_ms).await?;
    let block_ms = effective_block_timeout_ms(&client).await?;

    // Best-effort ensure_snapshots before REPEATABLE READ snapshot; failures
    // surface only on the `assets` (and dependent `attention`) block.
    let wealth_ensure_err = ensure_wealth_snapshots(&mut client, today_pre.local, Some(block_ms))
        .await
        .err()
        .map(|e| block_error_kind(&e));

    let tx = begin_read_snapshot(&mut client).await?;
    let today = load_today_clock(&tx, now_ms).await?;
    let collector = load_collector_sources(&tx, today, now_ms).await?;
    // Manual sources come from wealth tables; if wealth failed during ensure_snapshots,
    // load them inside the assets block so a broken wealth schema cannot 503 the whole Today read.
    let mut errors: BTreeMap<String, BlockError> = BTreeMap::new();

    // 1. GitHub (shipped + month merged PRs for work)
    let gh_pair = collector.iter().find(|(s, _)| s.id == "github").cloned();
    let (shipped, gh_configured, gh_month_merged_prs) = match gh_pair {
        Some((gh_src, gh_lag)) => {
            let configured = gh_src.status != Status::NotConfigured;
            tx.batch_execute(&format!(
                "SAVEPOINT blk_shipped; SET LOCAL statement_timeout = '{block_ms}ms'"
            ))
            .await
            .map_err(map_pg_err)?;
            let scope = GithubLoadScope {
                obs_from: today.utc.sub_days(6).min(today.utc.month().first_day()),
                obs_to: today.utc,
                ev_from: today.utc.sub_days(6).min(today.utc.month().first_day()),
                ev_to: today.utc,
                include_ci_runs: true,
                include_last_commit: false,
                repo_entity: None,
            };
            let res = match load_github_facts_bounded(&tx, gh_src, gh_lag, now_ms, today.utc, scope)
                .await
            {
                Ok(facts) => match GithubIndex::try_new(&facts, today.utc) {
                    Ok(idx) => Ok((idx.build_shipped(), idx.month_merged_prs_if_covered())),
                    Err(_) => Err(InsightsError::Unavailable(
                        "invalid github event data".to_owned(),
                    )),
                },
                Err(e) => Err(e),
            };
            match res {
                Ok((sh, merged)) => {
                    tx.batch_execute("RELEASE SAVEPOINT blk_shipped")
                        .await
                        .map_err(map_pg_err)?;
                    (Some(sh), configured, merged)
                }
                Err(e) => {
                    tx.batch_execute("ROLLBACK TO SAVEPOINT blk_shipped")
                        .await
                        .map_err(map_pg_err)?;
                    errors.insert("shipped".to_owned(), block_error_kind(&e));
                    (None, configured, None)
                }
            }
        }
        None => (None, false, None),
    };

    // 2. Work
    tx.batch_execute(&format!(
        "SAVEPOINT blk_work; SET LOCAL statement_timeout = '{block_ms}ms'"
    ))
    .await
    .map_err(map_pg_err)?;
    let work_attempt = match load_work_facts(
        &tx,
        &collector,
        today,
        now_ms,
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
            compute_work(&wf, dummy, today.utc, "mtd", true)
                .map_err(|_| InsightsError::Unavailable("work computation failed".to_owned()))
        }
        Err(e) => Err(e),
    };
    let (work_res, work_err) = match work_attempt {
        Ok(wc) => {
            tx.batch_execute("RELEASE SAVEPOINT blk_work")
                .await
                .map_err(map_pg_err)?;
            (Some(wc), None)
        }
        Err(e) => {
            tx.batch_execute("ROLLBACK TO SAVEPOINT blk_work")
                .await
                .map_err(map_pg_err)?;
            let kind = block_error_kind(&e);
            errors.insert("work".to_owned(), kind);
            (None, Some(kind))
        }
    };

    // 3. Personal & Review
    tx.batch_execute(&format!(
        "SAVEPOINT blk_personal; SET LOCAL statement_timeout = '{block_ms}ms'"
    ))
    .await
    .map_err(map_pg_err)?;
    let personal_attempt = match load_personal_facts(&tx, today.local, today.local.month()).await {
        Ok((lf, src)) => {
            let dummy = Envelope {
                as_of: now_ms,
                today,
                sources: Vec::new(),
                errors: BTreeMap::new(),
            };
            compute_personal(&lf, dummy, today.local, today.local.month())
                .map(|pc| (pc, src))
                .map_err(|_| InsightsError::Unavailable("personal computation failed".to_owned()))
        }
        Err(e) => Err(e),
    };
    let (personal_res, dbs_csv, personal_err) = match personal_attempt {
        Ok((pc, src)) => {
            tx.batch_execute("RELEASE SAVEPOINT blk_personal")
                .await
                .map_err(map_pg_err)?;
            (Some(pc), Some(src), None)
        }
        Err(e) => {
            tx.batch_execute("ROLLBACK TO SAVEPOINT blk_personal")
                .await
                .map_err(map_pg_err)?;
            let kind = block_error_kind(&e);
            errors.insert("personal".to_owned(), kind);
            errors.insert("review".to_owned(), kind);
            (None, None, Some(kind))
        }
    };

    // 4. Wealth (assets + manual sources)
    let (wealth_res, manual_sources, assets_err) = if let Some(kind) = wealth_ensure_err {
        errors.insert("assets".to_owned(), kind);
        (None, Vec::new(), Some(kind))
    } else {
        tx.batch_execute(&format!(
            "SAVEPOINT blk_assets; SET LOCAL statement_timeout = '{block_ms}ms'"
        ))
        .await
        .map_err(map_pg_err)?;
        let wealth_attempt = async {
            let manual = load_manual_sources(&tx, today.local, now_ms).await?;
            let wf =
                load_wealth_facts_bounded(&tx, today.local, today.local.sub_days(30), now_ms, true)
                    .await?;
            let dummy = Envelope {
                as_of: now_ms,
                today,
                sources: Vec::new(),
                errors: BTreeMap::new(),
            };
            let wc = compute_wealth(
                &wf,
                dummy,
                today.local,
                "30d",
                WealthCcy::Sgd,
                WealthScope::All,
            )
            .map_err(|_| InsightsError::Unavailable("wealth computation failed".to_owned()))?;
            Ok::<_, InsightsError>((wc, manual))
        }
        .await;
        match wealth_attempt {
            Ok((wc, manual)) => {
                tx.batch_execute("RELEASE SAVEPOINT blk_assets")
                    .await
                    .map_err(map_pg_err)?;
                (Some(wc), manual, None)
            }
            Err(e) => {
                tx.batch_execute("ROLLBACK TO SAVEPOINT blk_assets")
                    .await
                    .map_err(map_pg_err)?;
                let kind = block_error_kind(&e);
                errors.insert("assets".to_owned(), kind);
                (None, Vec::new(), Some(kind))
            }
        }
    };

    let all_sources = assemble_all_sources(&collector, manual_sources, dbs_csv);

    // Dependent block `pace`: null and named in `errors` when either input (`work` or `personal`) failed (Finding 8 / Fable 6).
    let pace = if let Some(err_kind) = work_err.or(personal_err) {
        errors.insert("pace".to_owned(), err_kind);
        None
    } else {
        Some(TodayPace {
            personal: personal_res.as_ref().and_then(|p| p.pace.clone()),
            work: work_res.as_ref().and_then(|w| w.pace.clone()),
        })
    };

    // Dependent block `attention`: null and named in `errors` if assets, work, or personal failed.
    // Note: when ONLY `shipped` fails, `attention` still renders so `/today` matches §8.9 (`errors: { "shipped": "unavailable" }`).
    let attention = if let Some(err_kind) = assets_err.or(work_err).or(personal_err) {
        errors.insert("attention".to_owned(), err_kind);
        None
    } else {
        let mut items: Vec<Attention> = Vec::new();
        // Key Work exclusions by `(source, ExcludeReason)` so stale-AWS picks
        // the `stale` interval (27–28 Dec), NOT the earlier `incomplete` interval (26 Dec)
        // (Finding 16 / Fable 9).
        let work_excludes: HashMap<(String, ExcludeReason), (Option<Day>, Option<Day>)> = work_res
            .as_ref()
            .map(|w| {
                let mut m = HashMap::new();
                for ex in &w.response.month.coverage.excludes {
                    m.entry((ex.source.clone(), ex.reason))
                        .or_insert((ex.from, ex.to));
                }
                m
            })
            .unwrap_or_default();

        // Compute GitHub incomplete day span from `shipped.daily` (used by both
        // `partial-search` and the orchestrator's `new-repo` attention rule).
        let gh_incomplete_span: Option<(Day, Day)> = shipped.as_ref().and_then(|sh| {
            let mut first: Option<Day> = None;
            let mut last: Option<Day> = None;
            for d in &sh.daily {
                if d.state == DayState::Incomplete {
                    first = Some(first.map_or(d.day, |f| f.min(d.day)));
                    last = Some(last.map_or(d.day, |l| l.max(d.day)));
                }
            }
            first.zip(last)
        });

        let mut emitted_github_source = false;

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
                        let (from, to) = if src.kind == SourceKind::Activity
                            && r == SourceAttentionReason::Incomplete
                        {
                            gh_incomplete_span
                                .map(|(f, t)| (Some(f), Some(t)))
                                .unwrap_or((None, None))
                        } else {
                            let ex_reason = attention_reason_to_exclude_reason(r);
                            work_excludes
                                .get(&(src.id.clone(), ex_reason))
                                .copied()
                                .unwrap_or((None, None))
                        };
                        if src.id == "github" {
                            emitted_github_source = true;
                        }
                        items.push(Attention::Source {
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
                        items.push(Attention::Source {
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

        // Orchestrator decision 1 (`new-repo`): keep §2.2 source status rules unchanged,
        // but when GitHub is `current` yet every Activity figure is unknown because a newly
        // connected repository has no collected data yet (all covered days incomplete),
        // emit a `source:github` attention item so Today never leaves the user without a pointer.
        if !emitted_github_source
            && let Some(ref sh) = shipped
            && sh.yesterday.is_none()
            && sh.last7.is_none()
            && let Some((inc_from, inc_to)) = gh_incomplete_span
            && let Some((gh_src, _)) = collector.iter().find(|(s, _)| s.id == "github")
        {
            items.push(Attention::Source {
                key: "source:github".to_owned(),
                level: AttentionLevel::Warn,
                source: gh_src.id.clone(),
                name: gh_src.name.clone(),
                reason: SourceAttentionReason::Incomplete,
                from: Some(inc_from),
                to: Some(inc_to),
                view: AttentionView::Activity,
            });
        }

        if let Some(ref w) = wealth_res {
            items.extend(w.attentions.clone());
        }
        if let Some(ref w) = work_res {
            items.extend(w.budget_attentions.clone());
        }
        if let Some(ref p) = personal_res {
            items.extend(p.attentions.clone());
        }
        if !gh_configured {
            items.push(Attention::ActivityUnavailable {
                key: "activity".to_owned(),
                level: AttentionLevel::Info,
            });
        }

        let level_rank = |l: AttentionLevel| match l {
            AttentionLevel::Crit => 0u8,
            AttentionLevel::Warn => 1u8,
            AttentionLevel::Info => 2u8,
        };
        items.sort_by_key(|a| level_rank(a.level()));
        Some(items)
    };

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
        attention,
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
    let mut client = db.pool.get().await.map_err(map_pool_err)?;
    let tx = begin_read_snapshot(&mut client).await?;
    let today = load_today_clock(&tx, now_ms).await?;
    let range_info = penatia_insights::activity::resolve_activity_range(range, today.utc)
        .ok_or_else(|| InsightsError::BadRequest {
            field: Some("range".to_owned()),
            message: "invalid range".to_owned(),
        })?;
    let collector = load_collector_sources(&tx, today, now_ms).await?;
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
    let scope = GithubLoadScope {
        obs_from: today.utc.sub_days(364).min(range_info.previous_from),
        obs_to: today.utc,
        ev_from: range_info.previous_from,
        ev_to: today.utc,
        include_ci_runs: true,
        include_last_commit: true,
        repo_entity: repo.filter(|&r| r != "other").map(str::to_owned),
    };
    let facts = load_github_facts_bounded(&tx, gh_src, gh_lag, now_ms, today.utc, scope).await?;
    let idx = GithubIndex::try_new(&facts, today.utc)
        .map_err(|_| InsightsError::Unavailable("invalid github event data".to_owned()))?;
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
    let mut client = db.pool.get().await.map_err(map_pool_err)?;
    let tx = begin_read_snapshot(&mut client).await?;
    let today = load_today_clock(&tx, now_ms).await?;
    let heat_from = today.utc.sub_days(364);
    if day < heat_from || day > today.utc {
        return Err(InsightsError::BadRequest {
            field: Some("day".to_owned()),
            message: "day outside heatmap span".to_owned(),
        });
    }
    let collector = load_collector_sources(&tx, today, now_ms).await?;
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
    let scope = GithubLoadScope {
        obs_from: day,
        obs_to: day,
        ev_from: day,
        ev_to: day,
        include_ci_runs: true,
        include_last_commit: false,
        repo_entity: repo.filter(|&r| r != "other").map(str::to_owned),
    };
    let facts = load_github_facts_bounded(&tx, gh_src, gh_lag, now_ms, today.utc, scope).await?;
    let idx = GithubIndex::try_new(&facts, today.utc)
        .map_err(|_| InsightsError::Unavailable("invalid github event data".to_owned()))?;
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
    let mut client = db.pool.get().await.map_err(map_pool_err)?;
    let tx = begin_read_snapshot(&mut client).await?;
    let today = load_today_clock(&tx, now_ms).await?;
    let range_info = penatia_insights::activity::resolve_activity_range(range, today.utc)
        .ok_or_else(|| InsightsError::BadRequest {
            field: Some("range".to_owned()),
            message: "invalid range".to_owned(),
        })?;
    let collector = load_collector_sources(&tx, today, now_ms).await?;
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
    let scope = GithubLoadScope {
        obs_from: range_info.from,
        obs_to: range_info.to,
        ev_from: range_info.from,
        ev_to: range_info.to,
        include_ci_runs: true,
        include_last_commit: false,
        repo_entity: (repo != "other").then(|| repo.to_owned()),
    };
    let facts = load_github_facts_bounded(&tx, gh_src, gh_lag, now_ms, today.utc, scope).await?;
    let idx = GithubIndex::try_new(&facts, today.utc)
        .map_err(|_| InsightsError::Unavailable("invalid github event data".to_owned()))?;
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
    let mut client = db.pool.get().await.map_err(map_pool_err)?;
    let tx = begin_read_snapshot(&mut client).await?;
    let today = load_today_clock(&tx, now_ms).await?;
    let daily_range =
        penatia_insights::work::resolve_work_range(range, today.utc).ok_or_else(|| {
            InsightsError::BadRequest {
                field: Some("range".to_owned()),
                message: "invalid range".to_owned(),
            }
        })?;
    let collector = load_collector_sources(&tx, today, now_ms).await?;
    let (gh_src, gh_lag) = collector
        .iter()
        .find(|(s, _)| s.id == "github")
        .cloned()
        .ok_or_else(|| InsightsError::Unavailable("missing github source".to_owned()))?;
    let gh_configured = gh_src.status != Status::NotConfigured;
    let gh_scope = GithubLoadScope {
        obs_from: today.utc.month().first_day(),
        obs_to: today.utc,
        ev_from: today.utc.month().first_day(),
        ev_to: today.utc,
        include_ci_runs: false,
        include_last_commit: false,
        repo_entity: None,
    };
    let gh_facts =
        load_github_facts_bounded(&tx, gh_src, gh_lag, now_ms, today.utc, gh_scope).await?;
    let gh_idx = GithubIndex::try_new(&gh_facts, today.utc)
        .map_err(|_| InsightsError::Unavailable("invalid github event data".to_owned()))?;
    let gh_merged = gh_idx.month_merged_prs_if_covered();

    let work_facts = load_work_facts(
        &tx,
        &collector,
        today,
        now_ms,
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
        .map_err(|_| InsightsError::Unavailable("work computation failed".to_owned()))
}

pub(crate) async fn get_spending_personal(
    db: &InsightsDb,
    now_ms: i64,
    month: Option<Month>,
) -> Result<PersonalResponse, InsightsError> {
    let mut client = db.pool.get().await.map_err(map_pool_err)?;
    let tx = begin_read_snapshot(&mut client).await?;
    let today = load_today_clock(&tx, now_ms).await?;
    let req_month = month.unwrap_or_else(|| today.local.month());
    let (lf, dbs_csv) = load_personal_facts(&tx, today.local, req_month).await?;
    let envelope = Envelope {
        as_of: now_ms,
        today,
        sources: vec![dbs_csv],
        errors: BTreeMap::new(),
    };
    compute_personal(&lf, envelope, today.local, req_month)
        .map(|c| c.response)
        .map_err(|_| InsightsError::Unavailable("personal computation failed".to_owned()))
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

    // Push substring predicate into SQL (backed by partial index ledger_transaction_review_partial)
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
               AND position($2 IN upper(t.merchant)) > 0
             ORDER BY t.booked_on DESC, t.id DESC",
            &[&transaction_id, &pattern_key],
        )
        .await
        .map_err(map_pg_err)?;

    let mut matches = Vec::with_capacity(rows.len());
    let mut digest_pairs = Vec::with_capacity(rows.len());
    let mut match_ids = Vec::with_capacity(rows.len());

    for r in &rows {
        let tx_row = decode_tx_row(r)?;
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
    let mut client = db.pool.get().await.map_err(map_pool_err)?;
    let tx = begin_read_snapshot(&mut client).await?;
    let (resp, _, _) = preview_rule_in_client(&tx, transaction_id, category).await?;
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
    // Validate statement period bounds (Fable minor 21)
    if let Some((pf, pt)) = params.period {
        if pt > today_local {
            return Err(InsightsError::Invalid {
                field: Some("period_to".to_owned()),
                message: "period_to cannot be in the future".to_owned(),
            });
        }
        if pt.days_since(pf) > 366 {
            return Err(InsightsError::Invalid {
                field: Some("period_to".to_owned()),
                message: "statement period cannot exceed 366 days".to_owned(),
            });
        }
    }

    let parsed = parse_dbs_csv(&params.account, csv_bytes).map_err(|e| match e {
        CsvParseError::InvalidUtf8 => InsightsError::Invalid {
            field: None,
            message: "CSV file must be valid UTF-8".to_owned(),
        },
        CsvParseError::UnknownLayout {
            columns_found,
            columns_required,
        } => InsightsError::UnknownLayout {
            columns_found,
            columns_required,
        },
    })?;

    let file_sha256_bytes = penatia_insights::digest::sha256_bytes(csv_bytes);
    let file_sha256 = sha256_hex(csv_bytes);

    let rules = load_rules(client).await?;

    // Collect candidate fingerprints from the parsed file and query ONLY those (Finding 6 / Fable 2).
    let file_fps: Vec<String> = parsed
        .iter()
        .filter_map(|r| match r {
            ParsedRow::Valid { fingerprint, .. } => Some(fingerprint.clone()),
            ParsedRow::Rejected { .. } => None,
        })
        .collect();
    let existing_fps: HashSet<String> = if file_fps.is_empty() {
        HashSet::new()
    } else {
        let fp_rows = client
            .query(
                "SELECT fingerprint FROM ledger.transaction WHERE fingerprint = ANY($1)",
                &[&file_fps],
            )
            .await
            .map_err(map_pg_err)?;
        fp_rows.into_iter().map(|r| r.get(0)).collect()
    };

    // Pass 1: classify rejected, duplicate, and new rows (with rules), before duplicate matching.
    let mut planned = Vec::with_capacity(parsed.len());
    let mut valid_days = Vec::new();
    let mut new_row_indices = Vec::new();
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
                // Evaluate rule match even for duplicates (§2.3)
                let matched_rule = find_matching_rule(&rules, &merchant);
                let (stored_flow, wire_flow, category, rule_id, rule_pattern) = match matched_rule {
                    Some(r) => {
                        if let Some(ref fl) = r.flow {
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

                n_new += 1;
                let idx = planned.len();
                new_row_indices.push(idx);
                planned.push(PlannedImportRow {
                    line,
                    result: ImportItemResult::New,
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
            }
        }
    }

    // Pass 2: run the EXACT same deterministic closest-match duplicate planner
    // (`plan_duplicates`) used by `commit_import` over the affected neighborhood
    // (Findings 2 & 6; Fable 2, 3, 4).
    if !new_row_indices.is_empty() {
        let min_day = new_row_indices
            .iter()
            .filter_map(|&i| planned[i].day)
            .min()
            .expect("non-empty new rows");
        let max_day = new_row_indices
            .iter()
            .filter_map(|&i| planned[i].day)
            .max()
            .expect("non-empty new rows");
        let lo = min_day.sub_days(6).to_string();
        let hi = max_day.add_days(6).to_string();

        let nbr_rows = client
            .query(
                "SELECT t.id, t.version, t.account, t.booked_on::text, t.amount::text, t.ccy,
                        t.description, t.merchant, t.category, t.category_by, r.pattern,
                        t.flow, t.origin, t.status, t.duplicate_of, t.note
                 FROM ledger.transaction t
                 LEFT JOIN ledger.rule r ON r.id = t.rule_id
                 WHERE t.account = $1
                   AND t.status <> 'superseded'
                   AND t.booked_on BETWEEN ($2::text)::date AND ($3::text)::date
                 ORDER BY t.id",
                &[&params.account, &lo, &hi],
            )
            .await
            .map_err(map_pg_err)?;

        let mut dup_manuals = Vec::new();
        let mut dup_banks = Vec::new();
        let mut manual_versions: HashMap<i64, i32> = HashMap::new();
        let mut manual_ids: Vec<i64> = Vec::new();

        for r in &nbr_rows {
            let t = decode_tx_row(r)?;
            if t.origin == "manual" && t.status == "provisional" {
                manual_versions.insert(t.id, t.version);
                manual_ids.push(t.id);
                dup_manuals.push(DupManual {
                    id: t.id,
                    account: t.account,
                    booked_on: t.booked_on,
                    amount: t.amount,
                    merchant_key: merchant_key(&t.merchant),
                    current_duplicate_of: t.duplicate_of,
                });
            } else if t.origin == "csv" && t.status == "posted" {
                dup_banks.push(DupBank {
                    key: DupBankKey::Existing(t.id),
                    account: t.account,
                    booked_on: t.booked_on,
                    amount: t.amount,
                    merchant_key: merchant_key(&t.merchant),
                });
            }
        }

        for &idx in &new_row_indices {
            let row = &planned[idx];
            if let (Some(day), Some(amount), Some(merch)) = (row.day, row.amount, &row.merchant) {
                dup_banks.push(DupBank {
                    key: DupBankKey::PendingLine(row.line),
                    account: params.account.clone(),
                    booked_on: day,
                    amount,
                    merchant_key: merchant_key(merch),
                });
            }
        }

        let excluded_pairs: HashSet<(i64, i64)> = if manual_ids.is_empty() {
            HashSet::new()
        } else {
            let pair_rows = client
                .query(
                    "SELECT manual_id, bank_id FROM ledger.duplicate_pair WHERE manual_id = ANY($1)",
                    &[&manual_ids],
                )
                .await
                .map_err(map_pg_err)?;
            pair_rows
                .into_iter()
                .map(|r| (r.get(0), r.get(1)))
                .collect()
        };

        let assignment = plan_duplicates(&dup_manuals, &dup_banks, &excluded_pairs);
        let mut match_by_line: HashMap<usize, (i64, i32)> = HashMap::new();
        for (mid, assigned_bank) in assignment {
            if let Some(DupBankKey::PendingLine(line)) = assigned_bank
                && let Some(&ver) = manual_versions.get(&mid)
            {
                match_by_line.insert(line, (mid, ver));
            }
        }
        for &idx in &new_row_indices {
            let line = planned[idx].line;
            if let Some(&(mid, mver)) = match_by_line.get(&line) {
                planned[idx].result = ImportItemResult::NewManualMatch;
                planned[idx].manual_match_id = Some(mid);
                planned[idx].manual_match_version = Some(mver);
            }
        }
    }

    let period_certified = params.period.is_some() && n_rej == 0;
    let warning = (n_rej > 0).then_some(ImportWarning::RejectedRows);

    // Bounded coverage_after calculation: load only batches + bank-row presence in touched months.
    let batches = load_import_batches(client).await?;
    let mut touched_months = BTreeSet::new();
    if let Some((pf, pt)) = params.period {
        let mut m = pf.month();
        let end = pt.month();
        while m <= end {
            touched_months.insert(m);
            m = m.next();
        }
    }
    for &d in &valid_days {
        touched_months.insert(d.month());
    }
    let existing_csv_in_touched: Vec<TxRow> = if let (Some(&first_m), Some(&last_m)) = (
        touched_months.iter().next(),
        touched_months.iter().next_back(),
    ) {
        let lo = first_m.first_day().to_string();
        let hi = last_m.last_day().to_string();
        let rows = client
            .query(
                "SELECT account, max(booked_on)::text
                 FROM ledger.transaction
                 WHERE status <> 'superseded'
                   AND origin = 'csv'
                   AND booked_on BETWEEN ($1::text)::date AND ($2::text)::date
                 GROUP BY account, date_trunc('month', booked_on)",
                &[&lo, &hi],
            )
            .await
            .map_err(map_pg_err)?;
        let mut out = Vec::with_capacity(rows.len());
        for r in rows {
            let acct: String = r.get(0);
            let day = Day::parse(&r.get::<_, String>(1))
                .map_err(|_| InsightsError::Unavailable("invalid booked_on".to_owned()))?;
            out.push(TxRow {
                id: 0,
                version: 1,
                account: acct,
                booked_on: day,
                amount: Money::ZERO,
                ccy: "SGD".to_owned(),
                description: String::new(),
                merchant: String::new(),
                category: None,
                category_by: None,
                rule_pattern: None,
                flow: "spend".to_owned(),
                origin: "csv".to_owned(),
                status: "posted".to_owned(),
                duplicate_of: None,
                note: String::new(),
            });
        }
        out
    } else {
        Vec::new()
    };

    let coverage_after = compute_coverage_after(
        &batches,
        &existing_csv_in_touched,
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
    let mut client = db.pool.get().await.map_err(map_pool_err)?;
    let tx = begin_read_snapshot(&mut client).await?;
    let today = load_today_clock(&tx, now_ms).await?;
    let plan = build_import_plan(&tx, &params, &csv_bytes, today.local).await?;
    Ok(plan.preview)
}

pub(crate) async fn get_wealth(
    db: &InsightsDb,
    now_ms: i64,
    range: &str,
    ccy: WealthCcy,
    scope: WealthScope,
) -> Result<WealthResponse, InsightsError> {
    let mut client = db.pool.get().await.map_err(map_pool_err)?;
    let today_pre = load_today_clock(&client, now_ms).await?;
    let range_info = penatia_insights::wealth::resolve_wealth_range(range, today_pre.local)
        .ok_or_else(|| InsightsError::BadRequest {
            field: Some("range".to_owned()),
            message: "invalid range".to_owned(),
        })?;
    ensure_wealth_snapshots(&mut client, today_pre.local, None).await?;

    let tx = begin_read_snapshot(&mut client).await?;
    let today = load_today_clock(&tx, now_ms).await?;
    let collector = load_collector_sources(&tx, today, now_ms).await?;
    let manual = load_manual_sources(&tx, today.local, now_ms).await?;
    let wf = load_wealth_facts_bounded(&tx, today.local, range_info.from, now_ms, true).await?;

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
        .map_err(|_| InsightsError::Unavailable("wealth computation failed".to_owned()))
}
