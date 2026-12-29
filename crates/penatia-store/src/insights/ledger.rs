//! Ledger reads for [`super::InsightsDb`].
//!
//! Every query here is bounded by what it returns. Months, accounts and
//! merchants are listed by stepping through an index from one distinct value to
//! the next, and "latest" rows are read with an ordered `LIMIT`, so the cost
//! follows the number of distinct values and not the number of transactions.
//!
//! `as_of` arguments are SQL timestamps: rows recorded later are not yet known
//! at the evaluation instant. Writes pass [`UNBOUNDED`].

use std::collections::{BTreeMap, HashSet};

use deadpool_postgres::GenericClient;
use penatia_insights::dates::{Day, Month};
use penatia_insights::money::Money;
use penatia_insights::personal::{
    BatchRow, LedgerFacts, LedgerMeta, SubscriptionDecisionRow, TxRow, compute_month_coverage,
    is_verified_prefix, latest_verified_day,
};
use penatia_insights::ports::InsightsError;
use penatia_insights::rules::merchant_key;
use penatia_insights::status::derive_dbs_csv_source;
use penatia_insights::subscriptions::{
    Charge, SubscriptionFacts, SubscriptionHistory, find_subscription_candidate,
};
use penatia_insights::types::{ReviewSummary, Source, SubscriptionDecisionKind};

use super::map_pg_err;

/// A date or timestamp bound that excludes nothing.
pub(crate) const UNBOUNDED: &str = "infinity";

/// Months read at once while looking for the latest verified day.
const COVERAGE_CHUNK_MONTHS: i32 = 12;
/// Merchants whose charges are read at once while looking for a candidate.
const CANDIDATE_CHUNK: usize = 16;
const RECENT_MERCHANTS: i64 = 14;

fn corrupt(what: &str) -> InsightsError {
    InsightsError::Unavailable(format!("invalid {what}"))
}

fn parse_day(text: &str, what: &str) -> Result<Day, InsightsError> {
    Day::parse(text).map_err(|_| corrupt(what))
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

/// Import batches with a period that overlaps `from..=to`.
async fn load_batches_overlapping<C: GenericClient>(
    client: &C,
    from: Day,
    to: Day,
    as_of: &str,
) -> Result<Vec<BatchRow>, InsightsError> {
    // A statement period is at most 366 days long, which bounds the range read
    // from the index on `period_to`.
    let rows = client
        .query(
            "SELECT id, account, period_from::text, period_to::text,
                    round(extract(epoch FROM imported_at) * 1000)::bigint
             FROM ledger.import_batch
             WHERE period_to >= ($1::text)::date
               AND period_to <= ($2::text)::date + 366
               AND period_from <= ($2::text)::date
               AND imported_at <= ($3::text)::timestamptz
             ORDER BY id",
            &[&from.to_string(), &to.to_string(), &as_of],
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

/// The latest bank row of every account in each month of `from..=to`, not after
/// `last_day`. This is all that coverage needs to know about bank rows.
async fn load_bank_months<C: GenericClient>(
    client: &C,
    from: Month,
    to: Month,
    last_day: &str,
) -> Result<Vec<TxRow>, InsightsError> {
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
             CROSS JOIN generate_series(
                 ($1::text)::date::timestamp, ($2::text)::date::timestamp, INTERVAL '1 month'
             ) AS m(first)
             CROSS JOIN LATERAL (
                 SELECT t.booked_on
                 FROM ledger.transaction t
                 WHERE t.origin = 'csv' AND t.status <> 'superseded'
                   AND t.account = a.account
                   AND t.booked_on >= m.first::date
                   AND t.booked_on < (m.first + INTERVAL '1 month')::date
                   AND t.booked_on <= ($3::text)::date
                 ORDER BY t.booked_on DESC
                 LIMIT 1
             ) latest
             WHERE a.account IS NOT NULL",
            &[
                &from.first_day().to_string(),
                &to.first_day().to_string(),
                &last_day,
            ],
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

/// The batches and bank months that decide coverage of the months `from..=to`.
/// An account also contributes when its period ends in the month before.
pub(crate) async fn load_coverage_inputs<C: GenericClient>(
    client: &C,
    from: Month,
    to: Month,
    last_day: &str,
    as_of: &str,
) -> Result<(Vec<BatchRow>, Vec<TxRow>), InsightsError> {
    let batches =
        load_batches_overlapping(client, from.prev().first_day(), to.last_day(), as_of).await?;
    let bank_months = load_bank_months(client, from, to, last_day).await?;
    Ok((batches, bank_months))
}

/// The synthetic `dbs_csv` source (§2.2). It does not read any review state.
pub(crate) async fn load_dbs_csv_source<C: GenericClient>(
    client: &C,
    today_local: Day,
    as_of: &str,
) -> Result<Source, InsightsError> {
    let row = client
        .query_one(
            "SELECT
                 (SELECT round(extract(epoch FROM max(imported_at)) * 1000)::bigint
                  FROM ledger.import_batch WHERE imported_at <= ($1::text)::timestamptz),
                 (SELECT min(period_from)::text
                  FROM ledger.import_batch WHERE imported_at <= ($1::text)::timestamptz),
                 (SELECT max(period_to)::text
                  FROM ledger.import_batch WHERE imported_at <= ($1::text)::timestamptz)",
            &[&as_of],
        )
        .await
        .map_err(map_pg_err)?;
    let last_import_at: Option<i64> = row.get(0);
    let first_period = parse_opt_day(row.get(1), "batch period_from")?;
    let last_period = parse_opt_day(row.get(2), "batch period_to")?;
    let today = today_local.to_string();

    let mut current_is_prefix = false;
    if last_import_at.is_some() {
        let month = today_local.month();
        let (batches, bank_months) =
            load_coverage_inputs(client, month, month, &today, as_of).await?;
        current_is_prefix =
            is_verified_prefix(&compute_month_coverage(&batches, &bank_months, month));
    }

    let mut covered_through = None;
    if let (Some(first), Some(last)) = (first_period, last_period) {
        let mut to = last.month();
        while covered_through.is_none() && to >= first.month() {
            let mut from = to;
            for _ in 1..COVERAGE_CHUNK_MONTHS {
                from = from.prev();
            }
            let (batches, bank_months) =
                load_coverage_inputs(client, from, to, &today, as_of).await?;
            covered_through = latest_verified_day(&batches, &bank_months, from, to);
            to = from.prev();
        }
    }
    Ok(derive_dbs_csv_source(
        last_import_at.is_some(),
        current_is_prefix,
        covered_through,
        last_import_at,
    ))
}

/// Review counts over all months, and the newest month other than `except` that
/// has something to review. The predicate is that of the partial index
/// `ledger_transaction_review_partial`.
pub(crate) async fn load_review_summary<C: GenericClient>(
    client: &C,
    today_local: Day,
    except: Option<Month>,
) -> Result<(ReviewSummary, Option<Month>), InsightsError> {
    let (except_from, except_to) = match except {
        Some(m) => (m.first_day().to_string(), m.last_day().to_string()),
        None => (UNBOUNDED.to_owned(), UNBOUNDED.to_owned()),
    };
    let row = client
        .query_one(
            "SELECT count(*) FILTER (WHERE duplicate_of IS NULL),
                    count(*) FILTER (WHERE duplicate_of IS NOT NULL),
                    max(booked_on)::text,
                    (max(booked_on) FILTER (
                        WHERE booked_on NOT BETWEEN ($2::text)::date AND ($3::text)::date
                    ))::text
             FROM ledger.transaction
             WHERE status <> 'superseded'
               AND (duplicate_of IS NOT NULL OR (flow = 'spend' AND category IS NULL))
               AND NOT (origin = 'csv' AND booked_on > ($1::text)::date)",
            &[&today_local.to_string(), &except_from, &except_to],
        )
        .await
        .map_err(map_pg_err)?;
    let uncategorised: i64 = row.get(0);
    let duplicates: i64 = row.get(1);
    Ok((
        ReviewSummary {
            total: uncategorised + duplicates,
            uncategorised,
            duplicates,
            first_month: parse_opt_day(row.get(2), "review month")?.map(Day::month),
        },
        parse_opt_day(row.get(3), "next review month")?.map(Day::month),
    ))
}

/// Months with a live transaction or touched by a verified period, newest first.
async fn load_months<C: GenericClient>(
    client: &C,
    today: &str,
    as_of: &str,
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
                            AND NOT (t.origin = 'csv' AND t.booked_on > ($1::text)::date)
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
            &[&today, &as_of],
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
) -> Result<Vec<String>, InsightsError> {
    let mut accounts = Vec::new();
    for table in ["ledger.transaction", "ledger.import_batch"] {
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
                     SELECT account FROM accounts WHERE account IS NOT NULL"
                ),
                &[],
            )
            .await
            .map_err(map_pg_err)?;
        accounts.extend(rows.into_iter().map(|r| r.get::<_, String>(0)));
    }
    Ok(accounts)
}

/// Every distinct merchant spelling among live rows.
async fn load_merchants<C: GenericClient>(client: &C) -> Result<Vec<String>, InsightsError> {
    let rows = client
        .query(
            "WITH RECURSIVE merchants(merchant) AS (
                 (SELECT merchant FROM ledger.transaction
                  WHERE status <> 'superseded' ORDER BY merchant LIMIT 1)
                 UNION ALL
                 SELECT (SELECT t.merchant FROM ledger.transaction t
                         WHERE t.status <> 'superseded' AND t.merchant > m.merchant
                         ORDER BY t.merchant LIMIT 1)
                 FROM merchants m
                 WHERE m.merchant IS NOT NULL
             )
             SELECT merchant FROM merchants WHERE merchant IS NOT NULL",
            &[],
        )
        .await
        .map_err(map_pg_err)?;
    Ok(rows.into_iter().map(|r| r.get(0)).collect())
}

/// The newest spelling of the merchant with key `key`, if a live row has it.
pub(crate) async fn find_merchant_by_key<C: GenericClient>(
    client: &C,
    key: &str,
) -> Result<Option<String>, InsightsError> {
    let mut spellings = load_merchants(client).await?;
    spellings.retain(|m| merchant_key(m) == key);
    let row = client
        .query_opt(
            "SELECT latest.merchant
             FROM unnest($1::text[]) AS s(merchant)
             CROSS JOIN LATERAL (
                 SELECT t.merchant, t.booked_on, t.id
                 FROM ledger.transaction t
                 WHERE t.status <> 'superseded' AND t.merchant = s.merchant
                 ORDER BY t.booked_on DESC, t.id DESC
                 LIMIT 1
             ) latest
             ORDER BY latest.booked_on DESC, latest.id DESC
             LIMIT 1",
            &[&spellings],
        )
        .await
        .map_err(map_pg_err)?;
    Ok(row.map(|r| r.get(0)))
}

async fn load_recent_merchants<C: GenericClient>(
    client: &C,
    merchants: &[String],
    today: &str,
) -> Result<Vec<String>, InsightsError> {
    let rows = client
        .query(
            "SELECT latest.merchant
             FROM unnest($1::text[]) AS s(merchant)
             CROSS JOIN LATERAL (
                 SELECT t.merchant, t.booked_on, t.id
                 FROM ledger.transaction t
                 WHERE t.status <> 'superseded' AND t.flow = 'spend'
                   AND t.merchant = s.merchant
                   AND NOT (t.origin = 'csv' AND t.booked_on > ($2::text)::date)
                 ORDER BY t.booked_on DESC, t.id DESC
                 LIMIT 1
             ) latest
             ORDER BY latest.booked_on DESC, latest.id DESC
             LIMIT $3",
            &[&merchants, &today, &RECENT_MERCHANTS],
        )
        .await
        .map_err(map_pg_err)?;
    Ok(rows.into_iter().map(|r| r.get(0)).collect())
}

fn decode_charge(r: &tokio_postgres::Row) -> Result<Charge, InsightsError> {
    Ok(Charge {
        merchant: r.get(0),
        id: r.get(1),
        booked_on: parse_day(&r.get::<_, String>(2), "charge date")?,
        amount: Money::parse_sql(&r.get::<_, String>(3)).map_err(|_| corrupt("charge amount"))?,
        category: r.get(4),
    })
}

/// Subscription evidence over the whole history up to the end of `month`: for
/// every merchant its two latest charges and the months it charged in, and the
/// first candidate in key order.
async fn load_subscription_evidence<C: GenericClient>(
    client: &C,
    merchants: &[String],
    decisions: &[SubscriptionDecisionRow],
    today: &str,
    month: Month,
) -> Result<SubscriptionFacts, InsightsError> {
    let cutoff = month.last_day().to_string();
    // A charge is a counted spend debit, as in `TxRow::is_counted_spend`.
    let month_rows = client
        .query(
            "WITH RECURSIVE charged(merchant, day) AS (
                 SELECT s.merchant,
                        (SELECT t.booked_on FROM ledger.transaction t
                         WHERE t.status <> 'superseded' AND t.flow = 'spend'
                           AND t.duplicate_of IS NULL AND t.amount < 0
                           AND t.merchant = s.merchant
                           AND t.booked_on <= ($2::text)::date
                           AND NOT (t.origin = 'csv' AND t.booked_on > ($3::text)::date)
                         ORDER BY t.booked_on DESC LIMIT 1)
                 FROM unnest($1::text[]) AS s(merchant)
                 UNION ALL
                 SELECT c.merchant,
                        (SELECT t.booked_on FROM ledger.transaction t
                         WHERE t.status <> 'superseded' AND t.flow = 'spend'
                           AND t.duplicate_of IS NULL AND t.amount < 0
                           AND t.merchant = c.merchant
                           AND t.booked_on < date_trunc('month', c.day::timestamp)::date
                           AND NOT (t.origin = 'csv' AND t.booked_on > ($3::text)::date)
                         ORDER BY t.booked_on DESC LIMIT 1)
                 FROM charged c
                 WHERE c.day IS NOT NULL
             )
             SELECT merchant, array_agg(day::text) FROM charged
             WHERE day IS NOT NULL
             GROUP BY merchant",
            &[&merchants, &cutoff, &today],
        )
        .await
        .map_err(map_pg_err)?;
    let mut months_by_merchant = BTreeMap::new();
    for r in month_rows {
        let months = r
            .get::<_, Vec<String>>(1)
            .iter()
            .map(|d| Ok(parse_day(d, "charge date")?.month()))
            .collect::<Result<_, InsightsError>>()?;
        months_by_merchant.insert(r.get::<_, String>(0), months);
    }

    let charged: Vec<&String> = months_by_merchant.keys().collect();
    let latest_rows = client
        .query(
            "SELECT s.merchant, c.id, c.booked_on::text, c.amount::text, c.category
             FROM unnest($1::text[]) AS s(merchant)
             CROSS JOIN LATERAL (
                 SELECT t.id, t.booked_on, t.amount, t.category
                 FROM ledger.transaction t
                 WHERE t.status <> 'superseded' AND t.flow = 'spend'
                   AND t.duplicate_of IS NULL AND t.amount < 0
                   AND t.merchant = s.merchant
                   AND t.booked_on <= ($2::text)::date
                   AND NOT (t.origin = 'csv' AND t.booked_on > ($3::text)::date)
                 ORDER BY t.booked_on DESC, t.id DESC
                 LIMIT 2
             ) c
             ORDER BY s.merchant, c.booked_on DESC, c.id DESC",
            &[&charged, &cutoff, &today],
        )
        .await
        .map_err(map_pg_err)?;

    // Spellings of one merchant key are one merchant.
    let mut by_key: BTreeMap<String, (SubscriptionHistory, Vec<String>)> = BTreeMap::new();
    let mut rows = latest_rows.iter().peekable();
    while let Some(r) = rows.next() {
        let latest = decode_charge(r)?;
        let previous = rows
            .next_if(|r| r.get::<_, &str>(0) == latest.merchant)
            .map(decode_charge)
            .transpose()?;
        let merchant = latest.merchant.clone();
        let key = merchant_key(&merchant);
        let history = SubscriptionHistory {
            key: key.clone(),
            latest,
            previous,
            months: months_by_merchant.remove(&merchant).unwrap_or_default(),
        };
        match by_key.get_mut(&key) {
            Some((known, spellings)) => {
                known.merge(history);
                spellings.push(merchant);
            }
            None => {
                by_key.insert(key, (history, vec![merchant]));
            }
        }
    }

    let decided: HashSet<&str> = decisions.iter().map(|d| d.merchant_key.as_str()).collect();
    let undecided: Vec<(&String, &Vec<String>)> = by_key
        .iter()
        .filter(|(key, (h, _))| !decided.contains(key.as_str()) && h.may_be_candidate())
        .map(|(key, (_, spellings))| (key, spellings))
        .collect();
    let mut candidate = None;
    for chunk in undecided.chunks(CANDIDATE_CHUNK) {
        let spellings: Vec<&String> = chunk.iter().flat_map(|(_, s)| s.iter()).collect();
        let charge_rows = client
            .query(
                "SELECT merchant, id, booked_on::text, amount::text, category
                 FROM ledger.transaction t
                 WHERE status <> 'superseded' AND flow = 'spend'
                   AND duplicate_of IS NULL AND amount < 0
                   AND merchant = ANY($1)
                   AND booked_on <= ($2::text)::date
                   AND NOT (origin = 'csv' AND booked_on > ($3::text)::date)",
                &[&spellings, &cutoff, &today],
            )
            .await
            .map_err(map_pg_err)?;
        let mut charges: BTreeMap<String, Vec<Charge>> = BTreeMap::new();
        for r in &charge_rows {
            let charge = decode_charge(r)?;
            charges
                .entry(merchant_key(&charge.merchant))
                .or_default()
                .push(charge);
        }
        for (key, _) in chunk {
            let charges = charges.get(*key).map_or(&[][..], Vec::as_slice);
            candidate =
                find_subscription_candidate(key, charges).map_err(InsightsError::Unavailable)?;
            if candidate.is_some() {
                break;
            }
        }
        if candidate.is_some() {
            break;
        }
    }

    Ok(SubscriptionFacts {
        histories: by_key.into_values().map(|(h, _)| h).collect(),
        candidate,
    })
}

async fn load_decisions<C: GenericClient>(
    client: &C,
    as_of: &str,
) -> Result<Vec<SubscriptionDecisionRow>, InsightsError> {
    let rows = client
        .query(
            "SELECT merchant_key, decision,
                    round(extract(epoch FROM decided_at) * 1000)::bigint
             FROM ledger.subscription_decision
             WHERE decided_at <= ($1::text)::timestamptz
             ORDER BY merchant_key",
            &[&as_of],
        )
        .await
        .map_err(map_pg_err)?;
    rows.into_iter()
        .map(|r| {
            let decision = match r.get::<_, &str>(1) {
                "confirmed" => SubscriptionDecisionKind::Confirmed,
                "dismissed" => SubscriptionDecisionKind::Dismissed,
                _ => return Err(corrupt("subscription decision")),
            };
            Ok(SubscriptionDecisionRow {
                merchant_key: r.get(0),
                decision,
                decided_at: r.get(2),
            })
        })
        .collect()
}

/// Whether live rows up to `cutoff` fall in at least two months.
async fn has_two_history_months<C: GenericClient>(
    client: &C,
    cutoff: &str,
    today: &str,
) -> Result<bool, InsightsError> {
    let row = client
        .query_one(
            "SELECT coalesce(
                 date_trunc('month', (
                     SELECT booked_on FROM ledger.transaction
                     WHERE status <> 'superseded' AND booked_on <= ($1::text)::date
                       AND NOT (origin = 'csv' AND booked_on > ($2::text)::date)
                     ORDER BY booked_on DESC LIMIT 1)::timestamp)
                 <> date_trunc('month', (
                     SELECT booked_on FROM ledger.transaction
                     WHERE status <> 'superseded' AND booked_on <= ($1::text)::date
                       AND NOT (origin = 'csv' AND booked_on > ($2::text)::date)
                     ORDER BY booked_on LIMIT 1)::timestamp),
                 false)",
            &[&cutoff, &today],
        )
        .await
        .map_err(map_pg_err)?;
    Ok(row.get(0))
}

/// Subscription evidence, decisions and history flag for `put_subscription`.
pub(crate) async fn load_subscription_facts<C: GenericClient>(
    client: &C,
    today_local: Day,
    month: Month,
) -> Result<(SubscriptionFacts, Vec<SubscriptionDecisionRow>, bool), InsightsError> {
    let today = today_local.to_string();
    let decisions = load_decisions(client, UNBOUNDED).await?;
    let merchants = load_merchants(client).await?;
    let evidence =
        load_subscription_evidence(client, &merchants, &decisions, &today, month).await?;
    let enough = has_two_history_months(client, &month.last_day().to_string(), &today).await?;
    Ok((evidence, decisions, enough))
}

/// Everything Personal shows for `req_month`: the transactions of that month and
/// the one before, the bank rows they may duplicate, and ledger-wide metadata.
pub(crate) async fn load_personal_facts<C: GenericClient>(
    client: &C,
    today_local: Day,
    req_month: Month,
    as_of: &str,
) -> Result<LedgerFacts, InsightsError> {
    let today = today_local.to_string();
    let prev_month = req_month.prev();
    let win_from = prev_month.first_day().to_string();
    let req_from = req_month.first_day().to_string();
    let req_to = req_month.last_day().to_string();
    let transactions = async {
        let rows = client
            .query(
                "WITH ids AS (
                 SELECT t.id
                 FROM ledger.transaction t
                 WHERE t.status <> 'superseded'
                   AND t.booked_on BETWEEN ($1::text)::date AND ($3::text)::date
                   AND NOT (t.origin = 'csv' AND t.booked_on > ($4::text)::date)
                 UNION
                 SELECT t.duplicate_of
                 FROM ledger.transaction t
                 WHERE t.status <> 'superseded'
                   AND t.booked_on BETWEEN ($2::text)::date AND ($3::text)::date
                   AND t.duplicate_of IS NOT NULL
                   AND NOT (t.origin = 'csv' AND t.booked_on > ($4::text)::date)
             )
             SELECT t.id, t.version, t.account, t.booked_on::text, t.amount::text, t.ccy,
                    t.description, t.merchant, t.category, t.category_by, r.pattern,
                    t.flow, t.origin, t.status, t.duplicate_of, t.note
             FROM ids
             JOIN ledger.transaction t ON t.id = ids.id
             LEFT JOIN ledger.rule r ON r.id = t.rule_id
             ORDER BY t.booked_on DESC, t.id DESC",
                &[&win_from, &req_from, &req_to, &today],
            )
            .await
            .map_err(map_pg_err)?;
        rows.iter()
            .map(decode_tx_row)
            .collect::<Result<Vec<_>, _>>()
    };
    let merchants = async {
        let (merchants, decisions) =
            tokio::try_join!(load_merchants(client), load_decisions(client, as_of))?;
        let (recent, subscriptions) = tokio::try_join!(
            load_recent_merchants(client, &merchants, &today),
            load_subscription_evidence(client, &merchants, &decisions, &today, req_month),
        )?;
        Ok((decisions, recent, subscriptions))
    };
    let categories = async {
        let rows = client
            .query("SELECT name FROM ledger.category ORDER BY sort, name", &[])
            .await
            .map_err(map_pg_err)?;
        Ok(rows.into_iter().map(|r| r.get(0)).collect::<Vec<String>>())
    };
    let budget = async {
        let row = client
            .query_opt(
                "SELECT amount::text FROM activity.budget
                 WHERE scope = 'personal' AND effective_from <= ($1::text)::date
                 ORDER BY effective_from DESC
                 LIMIT 1",
                &[&req_from],
            )
            .await
            .map_err(map_pg_err)?;
        row.and_then(|r| r.get::<_, Option<String>>(0))
            .map(|s| Money::parse_sql(&s).map_err(|_| corrupt("personal budget")))
            .transpose()
    };

    // One connection answers these in order; sending them together saves the
    // round trips between them.
    let (
        batches,
        transactions,
        months,
        accounts,
        (review_summary, next_review_month),
        has_two_history_months,
        (decisions, merchants_recent, subscriptions),
        categories,
        budget,
    ) = tokio::try_join!(
        load_batches_overlapping(
            client,
            prev_month.prev().first_day(),
            req_month.last_day(),
            as_of,
        ),
        transactions,
        load_months(client, &today, as_of),
        load_accounts(client),
        load_review_summary(client, today_local, Some(req_month)),
        has_two_history_months(client, &req_to, &today),
        merchants,
        categories,
        budget,
    )?;

    Ok(LedgerFacts {
        batches,
        transactions,
        decisions,
        categories,
        budget,
        meta: LedgerMeta {
            months,
            accounts,
            merchants_recent,
            review_summary,
            next_review_month,
            has_two_history_months,
            subscriptions,
        },
    })
}
