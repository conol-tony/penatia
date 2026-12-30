//! Ledger reads for [`super::InsightsDb`].
//!
//! A read touches what it shows, not the whole history. Months and accounts are
//! listed by stepping through an index from one distinct value to the next,
//! "latest" rows are read with an ordered `LIMIT`, and questions about the whole
//! ledger are answered from the prepared evidence (see [`super::evidence`]).
//!
//! A report is made for an instant, [`AsOf`]. A row recorded later is not known
//! yet: neither the row nor its account, merchant, period or pairing.

use std::collections::{BTreeMap, BTreeSet};

use deadpool_postgres::GenericClient;
use penatia_insights::dates::{Day, Month, format_utc_rfc3339};
use penatia_insights::money::Money;
use penatia_insights::personal::{
    BatchRow, LedgerFacts, LedgerMeta, SubscriptionDecisionRow, TxRow, compute_month_coverage,
    is_verified_prefix,
};
use penatia_insights::ports::InsightsError;
use penatia_insights::rules::DUPLICATE_MAX_DAYS;
use penatia_insights::status::derive_dbs_csv_source;
use penatia_insights::subscriptions::SubscriptionFacts;
use penatia_insights::types::{ReviewSummary, Source};

use super::evidence::{
    load_last_verified_day, load_recent_merchants, load_subscription_evidence, load_unjudged,
};
use super::map_pg_err;

/// A date or timestamp bound that excludes nothing.
const UNBOUNDED: &str = "infinity";

/// The instant a report is made for, as SQL text.
pub(crate) struct AsOf {
    /// Rows recorded after this are not known yet.
    pub at: String,
    /// Rows booked after this day do not count yet.
    pub today: String,
}

impl AsOf {
    /// A report at `now_ms`, when the local date is `today`.
    pub(crate) fn report(now_ms: i64, today: Day) -> Self {
        Self {
            at: format_utc_rfc3339(now_ms),
            today: today.to_string(),
        }
    }

    /// What a write answers: everything recorded, whatever its time.
    pub(crate) fn recorded(today: Day) -> Self {
        Self {
            at: UNBOUNDED.to_owned(),
            today: today.to_string(),
        }
    }

    /// Everything in the ledger, also what is booked ahead. Imports decide on this.
    pub(crate) fn latest() -> Self {
        Self {
            at: UNBOUNDED.to_owned(),
            today: UNBOUNDED.to_owned(),
        }
    }
}

pub(crate) fn corrupt(what: &str) -> InsightsError {
    InsightsError::Unavailable(format!("invalid {what}"))
}

pub(crate) fn parse_day(text: &str, what: &str) -> Result<Day, InsightsError> {
    Day::parse(text).map_err(|_| corrupt(what))
}

/// These months as ranges of consecutive months.
pub(crate) fn month_ranges(months: &BTreeSet<Month>) -> Vec<(Month, Month)> {
    let mut ranges: Vec<(Month, Month)> = Vec::new();
    for &m in months {
        match ranges.last_mut() {
            Some((_, last)) if m.months_since(*last) == 1 => *last = m,
            _ => ranges.push((m, m)),
        }
    }
    ranges
}

fn parse_opt_day(text: Option<String>, what: &str) -> Result<Option<Day>, InsightsError> {
    text.map(|s| parse_day(&s, what)).transpose()
}

pub(crate) fn decode_tx_row(r: &tokio_postgres::Row) -> Result<TxRow, InsightsError> {
    Ok(TxRow {
        id: r.get(0),
        version: r.get(1),
        account: r.get(2),
        booked_on: parse_day(&r.get::<_, String>(3), "transaction date")?,
        amount: Money::parse_sql(&r.get::<_, String>(4))
            .map_err(|_| corrupt("transaction amount"))?,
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

/// Import batches with a period that overlaps one of these ranges of days.
async fn load_batches_overlapping<C: GenericClient>(
    client: &C,
    ranges: &[(Day, Day)],
    as_of: &AsOf,
) -> Result<Vec<BatchRow>, InsightsError> {
    let (from, to): (Vec<String>, Vec<String>) = ranges
        .iter()
        .map(|(from, to)| (from.to_string(), to.to_string()))
        .unzip();
    // A statement period is at most 366 days long, which bounds the range read
    // from the index on `period_to`.
    let rows = client
        .query(
            "SELECT DISTINCT b.id, b.account, b.period_from::text, b.period_to::text,
                    round(extract(epoch FROM b.imported_at) * 1000)::bigint
             FROM unnest($1::text[], $2::text[]) AS q(lo, hi)
             CROSS JOIN LATERAL (
                 SELECT b.*
                 FROM ledger.import_batch b
                 WHERE b.period_to BETWEEN q.lo::date AND q.hi::date + 366
                   AND b.period_from <= q.hi::date
                   AND b.imported_at <= ($3::text)::timestamptz
             ) b
             ORDER BY b.id",
            &[&from, &to, &as_of.at],
        )
        .await
        .map_err(map_pg_err)?;
    rows.into_iter()
        .map(|r| {
            Ok(BatchRow {
                id: r.get(0),
                account: r.get(1),
                period_from: parse_opt_day(r.get(2), "batch period_from")?,
                period_to: parse_opt_day(r.get(3), "batch period_to")?,
                imported_at: r.get(4),
            })
        })
        .collect()
}

/// The latest bank row of every account in each of these months. This is all
/// that coverage needs to know about bank rows.
async fn load_bank_months<C: GenericClient>(
    client: &C,
    months: &BTreeSet<Month>,
    as_of: &AsOf,
) -> Result<Vec<TxRow>, InsightsError> {
    let (from, to): (Vec<String>, Vec<String>) = months
        .iter()
        .map(|m| (m.first_day().to_string(), m.last_day().to_string()))
        .unzip();
    let rows = client
        .query(
            "WITH RECURSIVE accounts(account) AS (
                 (SELECT account FROM ledger.transaction
                  WHERE origin = 'csv' AND status <> 'superseded'
                  ORDER BY account LIMIT 1)
                 UNION ALL
                 SELECT (SELECT t.account FROM ledger.transaction t
                         WHERE t.origin = 'csv' AND t.status <> 'superseded'
                           AND t.account > a.account
                         ORDER BY t.account LIMIT 1)
                 FROM accounts a
                 WHERE a.account IS NOT NULL
             )
             SELECT a.account, latest.booked_on::text
             FROM accounts a
             CROSS JOIN unnest($1::text[], $2::text[]) AS m(lo, hi)
             CROSS JOIN LATERAL (
                 SELECT t.booked_on
                 FROM ledger.transaction t
                 WHERE t.origin = 'csv' AND t.status <> 'superseded'
                   AND t.account = a.account
                   AND t.booked_on BETWEEN m.lo::date AND m.hi::date
                   AND t.booked_on <= ($3::text)::date
                   AND t.created_at <= ($4::text)::timestamptz
                 ORDER BY t.booked_on DESC
                 LIMIT 1
             ) latest
             WHERE a.account IS NOT NULL",
            &[&from, &to, &as_of.today, &as_of.at],
        )
        .await
        .map_err(map_pg_err)?;
    rows.into_iter()
        .map(|r| {
            Ok(TxRow {
                id: 0,
                version: 1,
                account: r.get(0),
                booked_on: parse_day(&r.get::<_, String>(1), "booked_on")?,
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
            })
        })
        .collect()
}

/// The batches and bank months that decide coverage of these months. An account
/// also contributes when its period ends in the month before.
pub(crate) async fn load_coverage_inputs<C: GenericClient>(
    client: &C,
    months: &BTreeSet<Month>,
    as_of: &AsOf,
) -> Result<(Vec<BatchRow>, Vec<TxRow>), InsightsError> {
    let ranges: Vec<(Day, Day)> = month_ranges(months)
        .into_iter()
        .map(|(from, to)| (from.prev().first_day(), to.last_day()))
        .collect();
    let batches = load_batches_overlapping(client, &ranges, as_of).await?;
    let bank_months = load_bank_months(client, months, as_of).await?;
    Ok((batches, bank_months))
}

/// The synthetic `dbs_csv` source (§2.2). It does not read any review state.
pub(crate) async fn load_dbs_csv_source<C: GenericClient>(
    client: &C,
    today_local: Day,
    as_of: &AsOf,
) -> Result<Source, InsightsError> {
    let row = client
        .query_one(
            "SELECT round(extract(epoch FROM max(imported_at)) * 1000)::bigint
             FROM ledger.import_batch WHERE imported_at <= ($1::text)::timestamptz",
            &[&as_of.at],
        )
        .await
        .map_err(map_pg_err)?;
    let last_import_at: Option<i64> = row.get(0);

    let (mut current_is_prefix, mut covered_through) = (false, None);
    if last_import_at.is_some() {
        let month = today_local.month();
        let (batches, bank_months) =
            load_coverage_inputs(client, &BTreeSet::from([month]), as_of).await?;
        current_is_prefix =
            is_verified_prefix(&compute_month_coverage(&batches, &bank_months, month));
        covered_through = load_last_verified_day(client, as_of).await?;
    }
    Ok(derive_dbs_csv_source(
        last_import_at.is_some(),
        current_is_prefix,
        covered_through,
        last_import_at,
    ))
}

/// How the ledger at an instant differs from the rows as they are now and from the
/// prepared evidence, because of rows that are recorded later or booked after today.
pub(crate) struct Hidden {
    /// The day up to which the evidence covers the booked rows.
    pub prepared_to: String,
    /// Entries that such a bank row replaced or was paired with. At that instant
    /// they stood alone, and are given here as they stood.
    pub restored: Vec<TxRow>,
    /// What to add to the review counts of a month: uncategorised, duplicates.
    review: BTreeMap<Month, (i64, i64)>,
}

/// The day up to which the prepared evidence covers the booked rows.
pub(crate) async fn load_prepared_to<C: GenericClient>(
    client: &C,
) -> Result<String, InsightsError> {
    let row = client
        .query_one("SELECT prepared_to::text FROM ledger.state", &[])
        .await
        .map_err(map_pg_err)?;
    Ok(row.get(0))
}

/// Normally there is nothing to find. The lookups use an index and never touch a row
/// that is booked ahead: a pair is at most [`DUPLICATE_MAX_DAYS`] apart, so only the
/// entries of the last days can have a partner there.
pub(crate) async fn load_hidden<C: GenericClient>(
    client: &C,
    as_of: &AsOf,
) -> Result<Hidden, InsightsError> {
    let prepared_to = load_prepared_to(client).await?;
    let restored = client
        .query(
            "WITH later AS (
                 SELECT id FROM ledger.transaction WHERE created_at > ($1::text)::timestamptz
             ), entry AS (
                 SELECT t.id FROM later h JOIN ledger.transaction t ON t.duplicate_of = h.id
                 UNION
                 SELECT t.id FROM later h JOIN ledger.transaction t ON t.superseded_by = h.id
                 UNION
                 SELECT t.id
                 FROM ledger.transaction t
                 JOIN ledger.transaction bank ON bank.id = coalesce(t.duplicate_of, t.superseded_by)
                 WHERE (t.duplicate_of IS NOT NULL OR t.superseded_by IS NOT NULL)
                   AND t.booked_on > ($2::text)::date - $3::int
                   AND t.booked_on <= ($2::text)::date
                   AND bank.booked_on > ($2::text)::date
             )
             SELECT t.id, t.version, t.account, t.booked_on::text, t.amount::text, t.ccy,
                    t.description, t.merchant, t.category, t.category_by, r.pattern,
                    t.flow, t.origin, 'provisional', NULL::bigint, t.note, t.status
             FROM entry
             JOIN ledger.transaction t ON t.id = entry.id
             LEFT JOIN ledger.rule r ON r.id = t.rule_id
             WHERE t.created_at <= ($1::text)::timestamptz
               AND t.booked_on <= ($2::text)::date",
            &[&as_of.at, &as_of.today, &(DUPLICATE_MAX_DAYS as i32)],
        )
        .await
        .map_err(map_pg_err)?;
    // The stored counts cover the rows up to `prepared_to`, whenever recorded.
    let counted = client
        .query(
            "WITH day AS (
                 SELECT least(($2::text)::date, ($3::text)::date) AS low,
                        greatest(($2::text)::date, ($3::text)::date) AS high,
                        ($2::text)::date > ($3::text)::date AS come
             ), change AS (
                 SELECT t.id, CASE WHEN day.come THEN 1 ELSE -1 END AS n
                 FROM day
                 JOIN ledger.transaction t ON t.booked_on > day.low AND t.booked_on <= day.high
                 WHERE NOT day.come OR t.created_at <= ($1::text)::timestamptz
                 UNION ALL
                 SELECT t.id, -1
                 FROM day
                 JOIN ledger.transaction t ON t.booked_on <= day.low
                 WHERE t.created_at > ($1::text)::timestamptz
             )
             SELECT date_trunc('month', t.booked_on::timestamp)::date::text,
                    coalesce(sum(change.n) FILTER (WHERE t.duplicate_of IS NULL), 0),
                    coalesce(sum(change.n) FILTER (WHERE t.duplicate_of IS NOT NULL), 0)
             FROM change
             JOIN ledger.transaction t ON t.id = change.id
             WHERE t.status <> 'superseded'
               AND (t.duplicate_of IS NOT NULL OR (t.flow = 'spend' AND t.category IS NULL))
             GROUP BY 1",
            &[&as_of.at, &as_of.today, &prepared_to],
        )
        .await
        .map_err(map_pg_err)?;

    let mut review: BTreeMap<Month, (i64, i64)> = BTreeMap::new();
    for r in &counted {
        let month = parse_day(&r.get::<_, String>(0), "review month")?.month();
        let change = review.entry(month).or_default();
        change.0 += r.get::<_, i64>(1);
        change.1 += r.get::<_, i64>(2);
    }
    let mut rows = Vec::with_capacity(restored.len());
    for r in &restored {
        let row = decode_tx_row(r)?;
        let change = review.entry(row.booked_on.month()).or_default();
        if r.get::<_, &str>(16) != "superseded" {
            change.1 -= 1;
        }
        if row.flow == "spend" && row.category.is_none() {
            change.0 += 1;
        }
        rows.push(row);
    }
    Ok(Hidden {
        prepared_to,
        restored: rows,
        review,
    })
}

/// Review counts over all months, and the newest month other than `except` that
/// has something to review.
pub(crate) async fn load_review_summary<C: GenericClient>(
    client: &C,
    hidden: &Hidden,
    except: Option<Month>,
) -> Result<(ReviewSummary, Option<Month>), InsightsError> {
    let rows = client
        .query(
            "SELECT month::text, uncategorised::bigint, duplicates::bigint FROM ledger.month_review",
            &[],
        )
        .await
        .map_err(map_pg_err)?;
    let mut months = hidden.review.clone();
    for r in &rows {
        let month = parse_day(&r.get::<_, String>(0), "review month")?.month();
        let count = months.entry(month).or_default();
        count.0 += r.get::<_, i64>(1);
        count.1 += r.get::<_, i64>(2);
    }
    months.retain(|_, (uncategorised, duplicates)| *uncategorised + *duplicates > 0);
    let uncategorised: i64 = months.values().map(|c| c.0).sum();
    let duplicates: i64 = months.values().map(|c| c.1).sum();
    let newest_first = || months.keys().rev().copied();
    Ok((
        ReviewSummary {
            total: uncategorised + duplicates,
            uncategorised,
            duplicates,
            first_month: newest_first().next(),
        },
        newest_first().find(|m| Some(*m) != except),
    ))
}

/// Months with a live transaction or touched by a verified period, newest first.
async fn load_months<C: GenericClient>(
    client: &C,
    as_of: &AsOf,
) -> Result<Vec<Month>, InsightsError> {
    let rows = client
        .query(
            "WITH RECURSIVE months(first) AS (
                 SELECT DATE '9999-12-01'
                 UNION ALL
                 SELECT date_trunc('month', prev.day::timestamp)::date
                 FROM months m
                 CROSS JOIN LATERAL (
                     SELECT greatest(
                         (SELECT t.booked_on FROM ledger.transaction t
                          WHERE t.status <> 'superseded'
                            AND t.booked_on < m.first
                            AND t.created_at <= ($2::text)::timestamptz
                            AND t.booked_on <= ($1::text)::date
                          ORDER BY t.booked_on DESC LIMIT 1),
                         (SELECT m.first - 1
                          WHERE EXISTS (
                              SELECT 1 FROM ledger.import_batch b
                              WHERE b.period_to >= m.first
                                AND b.period_to <= m.first + 366
                                AND b.period_from < m.first
                                AND b.imported_at <= ($2::text)::timestamptz)),
                         (SELECT b.period_to FROM ledger.import_batch b
                          WHERE b.period_to < m.first
                            AND b.imported_at <= ($2::text)::timestamptz
                          ORDER BY b.period_to DESC LIMIT 1)
                     ) AS day
                 ) prev
                 WHERE prev.day IS NOT NULL
             )
             SELECT first::text FROM months WHERE first < DATE '9999-12-01'",
            &[&as_of.today, &as_of.at],
        )
        .await
        .map_err(map_pg_err)?;
    rows.into_iter()
        .map(|r| Ok(parse_day(&r.get::<_, String>(0), "ledger month")?.month()))
        .collect()
}

/// Every account that has a transaction or an import. May repeat an account.
pub(crate) async fn load_accounts<C: GenericClient>(
    client: &C,
    as_of: &AsOf,
) -> Result<Vec<String>, InsightsError> {
    let mut accounts = Vec::new();
    for (table, recorded) in [
        ("ledger.transaction", "created_at"),
        ("ledger.import_batch", "imported_at"),
    ] {
        let rows = client
            .query(
                &format!(
                    "WITH RECURSIVE accounts(account) AS (
                         (SELECT account FROM {table} ORDER BY account LIMIT 1)
                         UNION ALL
                         SELECT (SELECT t.account FROM {table} t
                                 WHERE t.account > a.account ORDER BY t.account LIMIT 1)
                         FROM accounts a
                         WHERE a.account IS NOT NULL
                     )
                     SELECT a.account FROM accounts a
                     WHERE EXISTS (
                         SELECT 1 FROM {table} t
                         WHERE t.account = a.account
                           AND t.{recorded} <= ($1::text)::timestamptz)"
                ),
                &[&as_of.at],
            )
            .await
            .map_err(map_pg_err)?;
        accounts.extend(rows.into_iter().map(|r| r.get::<_, String>(0)));
    }
    Ok(accounts)
}

/// Whether rows up to the end of `month` fall in at least two months.
async fn has_two_history_months<C: GenericClient>(
    client: &C,
    month: Month,
    as_of: &AsOf,
    hidden: &Hidden,
) -> Result<bool, InsightsError> {
    let row = client
        .query_one(
            "SELECT (SELECT t.booked_on::text FROM ledger.transaction t
                     WHERE status <> 'superseded' AND booked_on <= ($1::text)::date
                       AND created_at <= ($3::text)::timestamptz
                       AND booked_on <= ($2::text)::date
                     ORDER BY t.booked_on LIMIT 1),
                    (SELECT t.booked_on::text FROM ledger.transaction t
                     WHERE status <> 'superseded' AND booked_on <= ($1::text)::date
                       AND created_at <= ($3::text)::timestamptz
                       AND booked_on <= ($2::text)::date
                     ORDER BY t.booked_on DESC LIMIT 1)",
            &[&month.last_day().to_string(), &as_of.today, &as_of.at],
        )
        .await
        .map_err(map_pg_err)?;
    let mut months: BTreeSet<Month> = hidden
        .restored
        .iter()
        .map(|t| t.booked_on.month())
        .filter(|m| *m <= month)
        .collect();
    for at in 0..2 {
        months.extend(parse_opt_day(row.get(at), "transaction date")?.map(Day::month));
    }
    Ok(months.len() >= 2)
}

/// Subscription evidence, decisions and history flag for `put_subscription`.
pub(crate) async fn load_subscription_facts<C: GenericClient>(
    client: &C,
    month: Month,
    as_of: &AsOf,
) -> Result<(SubscriptionFacts, Vec<SubscriptionDecisionRow>, bool), InsightsError> {
    let hidden = load_hidden(client, as_of).await?;
    let unjudged = load_unjudged(client, as_of, &hidden).await?;
    let (evidence, decisions) =
        load_subscription_evidence(client, month, as_of, &hidden, unjudged).await?;
    let enough = has_two_history_months(client, month, as_of, &hidden).await?;
    Ok((evidence, decisions, enough))
}

/// The transactions of `req_month` and the month before, and the bank rows those
/// of `req_month` may duplicate.
async fn load_month_transactions<C: GenericClient>(
    client: &C,
    req_month: Month,
    as_of: &AsOf,
    hidden: &Hidden,
) -> Result<Vec<TxRow>, InsightsError> {
    let from = req_month.prev().first_day();
    let to = req_month.last_day();
    let rows = client
        .query(
            "WITH live AS MATERIALIZED (
                 SELECT t.id, t.booked_on, t.duplicate_of, t.created_at
                 FROM ledger.transaction t
                 WHERE t.status <> 'superseded'
                   AND t.booked_on BETWEEN ($1::text)::date AND ($3::text)::date
                   AND t.booked_on <= ($4::text)::date
             ),
             ids AS (
                 SELECT id FROM live
                 UNION
                 SELECT duplicate_of FROM live
                 WHERE booked_on >= ($2::text)::date
                   AND duplicate_of IS NOT NULL
                   AND created_at <= ($5::text)::timestamptz
             )
             SELECT t.id, t.version, t.account, t.booked_on::text, t.amount::text, t.ccy,
                    t.description, t.merchant, t.category, t.category_by, r.pattern,
                    t.flow, t.origin, t.status, t.duplicate_of, t.note
             FROM ids
             JOIN ledger.transaction t ON t.id = ids.id
             LEFT JOIN ledger.rule r ON r.id = t.rule_id
             WHERE t.created_at <= ($5::text)::timestamptz
               AND t.booked_on <= ($4::text)::date
             ORDER BY t.booked_on DESC, t.id DESC",
            &[
                &from.to_string(),
                &req_month.first_day().to_string(),
                &to.to_string(),
                &as_of.today,
                &as_of.at,
            ],
        )
        .await
        .map_err(map_pg_err)?;
    let mut transactions = rows
        .iter()
        .map(decode_tx_row)
        .collect::<Result<Vec<_>, _>>()?;
    if !hidden.restored.is_empty() {
        transactions.retain(|t| hidden.restored.iter().all(|r| r.id != t.id));
        let known = hidden.restored.iter();
        transactions.extend(
            known
                .filter(|t| t.booked_on >= from && t.booked_on <= to)
                .cloned(),
        );
        transactions.sort_by_key(|t| std::cmp::Reverse((t.booked_on, t.id)));
    }
    Ok(transactions)
}

async fn load_personal_budget<C: GenericClient>(
    client: &C,
    month: Month,
) -> Result<Option<Money>, InsightsError> {
    let row = client
        .query_opt(
            "SELECT amount::text FROM activity.budget
             WHERE scope = 'personal' AND effective_from <= ($1::text)::date
             ORDER BY effective_from DESC
             LIMIT 1",
            &[&month.first_day().to_string()],
        )
        .await
        .map_err(map_pg_err)?;
    row.and_then(|r| r.get::<_, Option<String>>(0))
        .map(|s| Money::parse_sql(&s).map_err(|_| corrupt("personal budget")))
        .transpose()
}

/// What Personal shows for `req_month`.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum PersonalScope {
    /// The whole page.
    Page,
    /// The totals, trend, pace and review counts that Today shows. The lists of
    /// the page stay empty.
    Summary,
}

pub(crate) async fn load_personal_facts<C: GenericClient>(
    client: &C,
    req_month: Month,
    as_of: &AsOf,
    scope: PersonalScope,
) -> Result<LedgerFacts, InsightsError> {
    let hidden = load_hidden(client, as_of).await?;
    let (from, to) = (req_month.prev().prev().first_day(), req_month.last_day());
    let batch_range = [(from, to)];
    // One connection answers these in order; sending them together saves the
    // round trips between them.
    let (batches, transactions, (review_summary, next_review_month), budget) = tokio::try_join!(
        load_batches_overlapping(client, &batch_range, as_of),
        load_month_transactions(client, req_month, as_of, &hidden),
        load_review_summary(client, &hidden, Some(req_month)),
        load_personal_budget(client, req_month),
    )?;
    let mut facts = LedgerFacts {
        batches,
        transactions,
        decisions: Vec::new(),
        categories: Vec::new(),
        budget,
        meta: LedgerMeta {
            review_summary,
            next_review_month,
            ..LedgerMeta::default()
        },
    };
    if scope == PersonalScope::Summary {
        return Ok(facts);
    }

    let unjudged = load_unjudged(client, as_of, &hidden).await?;
    let categories = async {
        let rows = client
            .query("SELECT name FROM ledger.category ORDER BY sort, name", &[])
            .await
            .map_err(map_pg_err)?;
        Ok(rows.into_iter().map(|r| r.get(0)).collect::<Vec<String>>())
    };
    let (mut months, accounts, recent, two_months, (evidence, decisions), categories) = tokio::try_join!(
        load_months(client, as_of),
        load_accounts(client, as_of),
        load_recent_merchants(client, as_of, &hidden, &unjudged),
        has_two_history_months(client, req_month, as_of, &hidden),
        load_subscription_evidence(client, req_month, as_of, &hidden, unjudged.clone()),
        categories,
    )?;
    months.extend(hidden.restored.iter().map(|t| t.booked_on.month()));
    facts.decisions = decisions;
    facts.categories = categories;
    facts.meta.months = months;
    facts.meta.accounts = accounts;
    facts.meta.merchants_recent = recent;
    facts.meta.has_two_history_months = two_months;
    facts.meta.subscriptions = evidence;
    Ok(facts)
}
