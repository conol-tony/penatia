//! Prepared evidence about merchants and verified months.
//!
//! Whether a merchant is a subscription, and which day was verified last, are
//! questions about the whole ledger. The answers per merchant and month are kept
//! in `ledger.merchant_run` and `ledger.month_coverage`. `ledger.regular_merchant`
//! sums them up: in which months a merchant is listed or can be offered. So a report
//! looks up what it shows. Triggers queue what a change of the ledger touches.
//! [`settle`] judges the queue at the end of every write, or a part of it if a large
//! load has made it long; a read judges what is queued, or not yet known at its
//! instant, by the same functions.
//!
//! The evidence covers the rows booked up to the day of the last write,
//! `ledger.state.prepared_to`. Rows booked ahead of it are not looked at. When their
//! day has come, reads judge them until the next write moves the day.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::time::{Duration, Instant};

use deadpool_postgres::GenericClient;
use penatia_insights::dates::{Day, MIN_YEAR, Month};
use penatia_insights::money::Money;
use penatia_insights::personal::{SubscriptionDecisionRow, TxRow, latest_verified_day};
use penatia_insights::ports::InsightsError;
use penatia_insights::rules::{merchant_grams, merchant_key, pattern_grams};
use penatia_insights::subscriptions::{
    Charge, SUBSCRIPTIONS_CATEGORY, SubscriptionFacts, SubscriptionHistory, SubscriptionRun,
    find_subscription_run,
};
use penatia_insights::types::{SubscriptionCandidate, SubscriptionDecisionKind};

use super::ledger::{
    AsOf, Hidden, corrupt, load_coverage_inputs, load_prepared_to, month_ranges, parse_day,
};
use super::map_pg_err;

const RECENT_MERCHANTS: usize = 14;

/// How much of the queue is judged at once, and how long after its start a write leaves
/// the rest to the next one. A request has 4 s (Contract §2.1); the largest import needs
/// most of them for its rows, so it judges one part.
const SETTLE_SPELLINGS: i64 = 250;
const SETTLE_MONTHS: i64 = 24;
const SETTLE_TIME: Duration = Duration::from_secs(1);

/// One merchant key whose evidence must be judged anew in some months.
#[derive(Clone, Default)]
pub(crate) struct Unjudged {
    spellings: BTreeSet<String>,
    /// Months in which a row changed.
    months: BTreeSet<Month>,
}

impl Unjudged {
    /// The months whose run a changed row can belong to.
    fn affected(&self) -> BTreeSet<Month> {
        self.months
            .iter()
            .flat_map(|m| [*m, m.next(), m.next().next()])
            .collect()
    }

    /// The months that decide the runs of the affected ones.
    fn needed(&self) -> BTreeSet<Month> {
        self.affected()
            .iter()
            .flat_map(|m| [m.prev().prev(), m.prev(), *m])
            .collect()
    }
}

pub(crate) type UnjudgedKeys = BTreeMap<String, Unjudged>;

/// A month charged like the month before; `Some` when a run ends in it.
type RunMonth = Option<SubscriptionRun>;

fn is_charge(t: &TxRow) -> bool {
    t.is_counted_spend() && t.amount.is_negative()
}

fn charge_of(t: &TxRow) -> Charge {
    Charge {
        id: t.id,
        merchant: t.merchant.clone(),
        booked_on: t.booked_on,
        amount: t.amount,
        category: t.category.clone(),
    }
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

/// Add every known spelling of these keys.
async fn add_spellings<C: GenericClient>(
    client: &C,
    keys: &mut BTreeMap<String, BTreeSet<String>>,
) -> Result<(), InsightsError> {
    let wanted: Vec<&String> = keys.keys().collect();
    let rows = client
        .query(
            "SELECT merchant_key, merchant FROM ledger.merchant WHERE merchant_key = ANY($1)",
            &[&wanted],
        )
        .await
        .map_err(map_pg_err)?;
    for r in rows {
        if let Some(spellings) = keys.get_mut(r.get::<_, &str>(0)) {
            spellings.insert(r.get(1));
        }
    }
    Ok(())
}

fn collect_unjudged(rows: Vec<(String, Month)>) -> UnjudgedKeys {
    let mut keys = UnjudgedKeys::new();
    for (merchant, month) in rows {
        let entry = keys.entry(merchant_key(&merchant)).or_default();
        entry.spellings.insert(merchant);
        entry.months.insert(month);
    }
    keys
}

async fn complete_spellings<C: GenericClient>(
    client: &C,
    keys: &mut UnjudgedKeys,
) -> Result<(), InsightsError> {
    let mut spellings: BTreeMap<String, BTreeSet<String>> = keys
        .iter_mut()
        .map(|(key, u)| (key.clone(), std::mem::take(&mut u.spellings)))
        .collect();
    add_spellings(client, &mut spellings).await?;
    for (key, all) in spellings {
        keys.entry(key).or_default().spellings = all;
    }
    Ok(())
}

/// A month as SQL counts it below.
fn decode_month(number: i32) -> Result<Month, InsightsError> {
    let month = u8::try_from(number.rem_euclid(12) + 1).map_err(|_| corrupt("ledger month"))?;
    Month::from_ym(number.div_euclid(12), month).map_err(|_| corrupt("ledger month"))
}

/// What the stored evidence does not say yet, or says too early for `as_of`:
/// queued rows, rows recorded later, and rows booked between the day the evidence
/// covers and the day of the report. Only the spellings of these rows are given.
pub(crate) async fn load_unjudged<C: GenericClient>(
    client: &C,
    as_of: &AsOf,
    hidden: &Hidden,
) -> Result<UnjudgedKeys, InsightsError> {
    let rows = client
        .query(
            "SELECT merchant, (extract(year FROM month) * 12 + extract(month FROM month))::int - 1
             FROM (
                 SELECT merchant, month FROM ledger.merchant_queue
                 UNION
                 SELECT merchant, date_trunc('month', booked_on::timestamp)::date
                 FROM ledger.transaction
                 WHERE created_at > ($1::text)::timestamptz
                   AND booked_on <= greatest(($2::text)::date, ($3::text)::date)
                 UNION
                 SELECT merchant, date_trunc('month', booked_on::timestamp)::date
                 FROM ledger.transaction
                 WHERE booked_on > least(($2::text)::date, ($3::text)::date)
                   AND booked_on <= greatest(($2::text)::date, ($3::text)::date)
             ) changed",
            &[&as_of.at, &as_of.today, &hidden.prepared_to],
        )
        .await
        .map_err(map_pg_err)?;
    let mut touched = rows
        .iter()
        .map(|r| Ok((r.get(0), decode_month(r.get(1))?)))
        .collect::<Result<Vec<_>, InsightsError>>()?;
    touched.extend(
        hidden
            .restored
            .iter()
            .map(|t| (t.merchant.clone(), t.booked_on.month())),
    );
    Ok(collect_unjudged(touched))
}

/// Keep the keys that a `subscriptions` block can show, or that have stored evidence:
/// those that are decided, have a stored run or a restored row, or were charged in two
/// consecutive months. After a large load that is a small part of the queue.
async fn keep_notable<C: GenericClient>(
    client: &C,
    keys: &mut UnjudgedKeys,
    decisions: &[SubscriptionDecisionRow],
    as_of: &AsOf,
    restored: &[TxRow],
) -> Result<(), InsightsError> {
    if keys.is_empty() {
        return Ok(());
    }
    let names: Vec<&String> = keys.keys().collect();
    let rows = client
        .query(
            "SELECT k FROM unnest($1::text[]) AS k
             WHERE EXISTS (SELECT 1 FROM ledger.merchant_run r WHERE r.merchant_key = k)",
            &[&names],
        )
        .await
        .map_err(map_pg_err)?;
    let mut notable: HashSet<String> = rows.iter().map(|r| r.get(0)).collect();
    notable.extend(decisions.iter().map(|d| d.merchant_key.clone()));
    notable.extend(restored.iter().map(|t| merchant_key(&t.merchant)));

    let (merchants, from, to) = ranges_to_judge(keys);
    let rows = client
        .query(
            "SELECT DISTINCT t.merchant,
                    (extract(year FROM t.booked_on) * 12 + extract(month FROM t.booked_on))::int - 1
             FROM unnest($1::text[], $2::text[], $3::text[]) AS q(merchant, lo, hi)
             CROSS JOIN LATERAL (
                 SELECT t.merchant, t.booked_on
                 FROM ledger.transaction t
                 WHERE t.status <> 'superseded' AND t.flow = 'spend'
                   AND t.duplicate_of IS NULL AND t.amount < 0
                   AND t.merchant = q.merchant
                   AND t.booked_on BETWEEN q.lo::date AND q.hi::date
                   AND t.created_at <= ($4::text)::timestamptz
                   AND t.booked_on <= ($5::text)::date
             ) t",
            &[&merchants, &from, &to, &as_of.at, &as_of.today],
        )
        .await
        .map_err(map_pg_err)?;
    let key_of: HashMap<&str, &str> = keys
        .iter()
        .flat_map(|(key, u)| u.spellings.iter().map(move |s| (s.as_str(), key.as_str())))
        .collect();
    let mut charged: HashSet<(&str, i32)> = HashSet::new();
    for r in &rows {
        if let Some(key) = key_of.get(r.get::<_, &str>(0)) {
            charged.insert((*key, r.get(1)));
        }
    }
    let consecutive = charged
        .iter()
        .filter(|(key, month)| charged.contains(&(*key, *month + 1)))
        .map(|(key, _)| (*key).to_owned());
    notable.extend(consecutive);
    keys.retain(|key, _| notable.contains(key));
    Ok(())
}

/// Every spelling with the days its key must be judged by.
fn ranges_to_judge(keys: &UnjudgedKeys) -> (Vec<&String>, Vec<String>, Vec<String>) {
    let (mut merchants, mut from, mut to) = (Vec::new(), Vec::new(), Vec::new());
    for unjudged in keys.values() {
        for (first, last) in month_ranges(&unjudged.needed()) {
            for spelling in &unjudged.spellings {
                merchants.push(spelling);
                from.push(first.first_day().to_string());
                to.push(last.last_day().to_string());
            }
        }
    }
    (merchants, from, to)
}

/// Judge the affected months of these merchant keys. Months that are missing in
/// the result were not charged, or not in the month before.
async fn judge_runs<C: GenericClient>(
    client: &C,
    keys: &UnjudgedKeys,
    as_of: &AsOf,
    restored: &[TxRow],
) -> Result<BTreeMap<String, BTreeMap<Month, RunMonth>>, InsightsError> {
    let (merchants, from, to) = ranges_to_judge(keys);
    let needed: HashSet<(&str, Month)> = keys
        .iter()
        .flat_map(|(key, u)| u.needed().into_iter().map(move |m| (key.as_str(), m)))
        .collect();
    if merchants.is_empty() {
        return Ok(BTreeMap::new());
    }
    let rows = client
        .query(
            "SELECT t.merchant, t.id, t.booked_on::text, t.amount::text, t.category
             FROM unnest($1::text[], $2::text[], $3::text[]) AS q(merchant, lo, hi)
             CROSS JOIN LATERAL (
                 SELECT t.*
                 FROM ledger.transaction t
                 WHERE t.status <> 'superseded' AND t.flow = 'spend'
                   AND t.duplicate_of IS NULL AND t.amount < 0
                   AND t.merchant = q.merchant
                   AND t.booked_on BETWEEN q.lo::date AND q.hi::date
                   AND t.created_at <= ($4::text)::timestamptz
                   AND t.booked_on <= ($5::text)::date
             ) t",
            &[&merchants, &from, &to, &as_of.at, &as_of.today],
        )
        .await
        .map_err(map_pg_err)?;
    let mut charges = rows
        .iter()
        .map(decode_charge)
        .collect::<Result<Vec<_>, _>>()?;
    charges.extend(restored.iter().filter(|t| is_charge(t)).map(charge_of));

    let mut by_month: HashMap<(String, Month), Vec<&Charge>> = HashMap::new();
    for charge in &charges {
        let at = (merchant_key(&charge.merchant), charge.booked_on.month());
        if needed.contains(&(at.0.as_str(), at.1)) {
            by_month.entry(at).or_default().push(charge);
        }
    }
    let mut judged: BTreeMap<String, BTreeMap<Month, RunMonth>> = BTreeMap::new();
    for (key, unjudged) in keys {
        let of = |m: Month| by_month.get(&(key.clone(), m)).map(Vec::as_slice);
        for m in unjudged.affected() {
            // After the last supported month there is no next one.
            let (Some(last), Some(middle)) = (of(m), of(m.prev())) else {
                continue;
            };
            let run = match of(m.prev().prev()) {
                Some(first) => find_subscription_run(first, middle, last)
                    .map_err(InsightsError::Unavailable)?,
                None => None,
            };
            judged.entry(key.clone()).or_default().insert(m, run);
        }
    }
    Ok(judged)
}

/// Judge what is queued, and the rows whose day has come by `today`, and store the
/// result. Every ledger write calls this before it commits, holding the ledger lock.
/// `started` is when the write began.
///
/// After a large load the queue can be longer than one write has time for. Every write
/// then judges at least one part, and what is left stays queued: a read judges it.
pub(crate) async fn settle<C: GenericClient>(
    client: &C,
    today: Day,
    started: Instant,
) -> Result<(), InsightsError> {
    let recorded = AsOf::recorded(today);
    // A trigger queues the rows between the two days.
    client
        .execute(
            "UPDATE ledger.state SET prepared_to = ($1::text)::date
             WHERE prepared_to <> ($1::text)::date",
            &[&recorded.today],
        )
        .await
        .map_err(map_pg_err)?;
    let (mut merchants_left, mut months_left) = (true, true);
    let mut judged_to: Option<String> = None;
    while merchants_left || months_left {
        if merchants_left {
            judged_to = settle_merchants(client, judged_to.as_deref(), &recorded).await?;
            merchants_left = judged_to.is_some();
        }
        if months_left {
            months_left = settle_months(client, &recorded).await?;
        }
        if started.elapsed() >= SETTLE_TIME {
            break;
        }
    }
    Ok(())
}

/// Judge the next queued spellings `after` the given one, in all their months. Returns
/// the last of them if there may be more.
///
/// Other spellings of the same key can stay queued. Until they are judged too, reads
/// judge the key themselves in the months these spellings were charged.
async fn settle_merchants<C: GenericClient>(
    client: &C,
    after: Option<&str>,
    recorded: &AsOf,
) -> Result<Option<String>, InsightsError> {
    // Two plain steps: the planner takes a queue that was empty a moment ago for empty
    // still, and would join it to itself row by row.
    let next = client
        .query(
            "SELECT DISTINCT merchant FROM ledger.merchant_queue
             WHERE $1::text IS NULL OR merchant > $1
             ORDER BY merchant LIMIT $2",
            &[&after, &SETTLE_SPELLINGS],
        )
        .await
        .map_err(map_pg_err)?;
    let Some(last) = next.last().map(|r| r.get::<_, String>(0)) else {
        return Ok(None);
    };
    let queued = client
        .query(
            "DELETE FROM ledger.merchant_queue
             WHERE ($1::text IS NULL OR merchant > $1) AND merchant <= $2
             RETURNING merchant,
                       (extract(year FROM month) * 12 + extract(month FROM month))::int - 1",
            &[&after, &last],
        )
        .await
        .map_err(map_pg_err)?;
    let rows = queued
        .iter()
        .map(|r| Ok((r.get(0), decode_month(r.get(1))?)))
        .collect::<Result<Vec<_>, InsightsError>>()?;
    let mut keys = collect_unjudged(rows);
    store_merchants(client, &keys, recorded).await?;
    complete_spellings(client, &mut keys).await?;
    let judged = judge_runs(client, &keys, recorded, &[]).await?;
    store_runs(client, &keys, &judged).await?;
    store_regular_merchants(client, &keys, recorded).await?;
    Ok((next.len() as i64 == SETTLE_SPELLINGS).then_some(last))
}

/// Judge the coverage of the next queued months. Returns whether there may be more.
async fn settle_months<C: GenericClient>(
    client: &C,
    recorded: &AsOf,
) -> Result<bool, InsightsError> {
    let queued = client
        .query(
            "DELETE FROM ledger.month_queue
             WHERE month IN (SELECT month FROM ledger.month_queue ORDER BY month DESC LIMIT $1)
             RETURNING month::text",
            &[&SETTLE_MONTHS],
        )
        .await
        .map_err(map_pg_err)?;
    if queued.is_empty() {
        return Ok(false);
    }
    let months = queued
        .iter()
        .map(|r| Ok(parse_day(&r.get::<_, String>(0), "queued month")?.month()))
        .collect::<Result<BTreeSet<_>, InsightsError>>()?;
    let verified = judge_coverage(client, &months, recorded).await?;
    let all: Vec<String> = months.iter().map(|m| m.first_day().to_string()).collect();
    client
        .execute(
            "DELETE FROM ledger.month_coverage WHERE month = ANY($1::text[]::date[])",
            &[&all],
        )
        .await
        .map_err(map_pg_err)?;
    let (months, days): (Vec<String>, Vec<String>) = verified
        .iter()
        .map(|(m, d)| (m.first_day().to_string(), d.to_string()))
        .unzip();
    client
        .execute(
            "INSERT INTO ledger.month_coverage (month, verified_to)
             SELECT m::date, d::date FROM unnest($1::text[], $2::text[]) AS q(m, d)",
            &[&months, &days],
        )
        .await
        .map_err(map_pg_err)?;
    Ok(all.len() as i64 == SETTLE_MONTHS)
}

/// Store what is known about each of the queued spellings.
async fn store_merchants<C: GenericClient>(
    client: &C,
    keys: &UnjudgedKeys,
    as_of: &AsOf,
) -> Result<(), InsightsError> {
    let (spellings, keys): (Vec<&String>, Vec<&String>) = keys
        .iter()
        .flat_map(|(key, u)| u.spellings.iter().map(move |s| (s, key)))
        .unzip();
    // PostgreSQL has no arrays of different lengths, so these travel as text.
    let grams: Vec<String> = spellings
        .iter()
        .map(|s| array_text(&merchant_grams(s)))
        .collect();
    client
        .execute(
            "INSERT INTO ledger.merchant
                 (merchant, merchant_key, last_spend_on, last_spend_id, first_charge_on,
                  confirmed, waiting, grams)
             SELECT q.merchant, q.merchant_key, latest.booked_on, latest.id,
                    (SELECT t.booked_on
                     FROM ledger.transaction t
                     WHERE t.status <> 'superseded' AND t.flow = 'spend'
                       AND t.duplicate_of IS NULL AND t.amount < 0
                       AND t.merchant = q.merchant AND t.booked_on <= ($4::text)::date
                     ORDER BY t.booked_on, t.id
                     LIMIT 1),
                    EXISTS (
                        SELECT 1 FROM ledger.subscription_decision d
                        WHERE d.merchant_key = q.merchant_key AND d.decision = 'confirmed'),
                    EXISTS (
                        SELECT 1 FROM ledger.transaction t
                        WHERE t.status <> 'superseded' AND t.duplicate_of IS NULL
                          AND t.flow = 'spend' AND t.category IS NULL
                          AND t.merchant = q.merchant AND t.booked_on <= ($4::text)::date),
                    q.grams::bigint[]
             FROM unnest($1::text[], $2::text[], $3::text[]) AS q(merchant, merchant_key, grams)
             LEFT JOIN LATERAL (
                 SELECT t.booked_on, t.id
                 FROM ledger.transaction t
                 WHERE t.status <> 'superseded' AND t.flow = 'spend' AND t.merchant = q.merchant
                   AND t.booked_on <= ($4::text)::date
                 ORDER BY t.booked_on DESC, t.id DESC
                 LIMIT 1
             ) latest ON true
             ON CONFLICT (merchant) DO UPDATE
                 SET merchant_key = EXCLUDED.merchant_key,
                     last_spend_on = EXCLUDED.last_spend_on,
                     last_spend_id = EXCLUDED.last_spend_id,
                     first_charge_on = EXCLUDED.first_charge_on,
                     confirmed = EXCLUDED.confirmed,
                     waiting = EXCLUDED.waiting,
                     grams = EXCLUDED.grams",
            &[&spellings, &keys, &grams, &as_of.today],
        )
        .await
        .map_err(map_pg_err)?;
    Ok(())
}

/// These numbers as a PostgreSQL array.
fn array_text(numbers: &[i64]) -> String {
    let numbers: Vec<String> = numbers.iter().map(i64::to_string).collect();
    format!("{{{}}}", numbers.join(","))
}

async fn store_runs<C: GenericClient>(
    client: &C,
    keys: &UnjudgedKeys,
    judged: &BTreeMap<String, BTreeMap<Month, RunMonth>>,
) -> Result<(), InsightsError> {
    let (of_key, months): (Vec<&String>, Vec<String>) = keys
        .iter()
        .flat_map(|(key, u)| {
            u.affected()
                .into_iter()
                .map(move |m| (key, m.first_day().to_string()))
        })
        .unzip();
    client
        .execute(
            "DELETE FROM ledger.merchant_run r
             USING unnest($1::text[], $2::text[]) AS q(merchant_key, month)
             WHERE r.merchant_key = q.merchant_key AND r.month = q.month::date",
            &[&of_key, &months],
        )
        .await
        .map_err(map_pg_err)?;

    let mut key_col = Vec::new();
    let mut month_col = Vec::new();
    let mut merchant_col = Vec::new();
    let mut amount_col = Vec::new();
    let mut day_cols: [Vec<Option<String>>; 3] = Default::default();
    for (key, months) in judged {
        for (month, run) in months {
            key_col.push(key);
            month_col.push(month.first_day().to_string());
            merchant_col.push(run.as_ref().map(|r| r.merchant.clone()));
            amount_col.push(run.as_ref().map(|r| r.amount.to_wire()));
            for (n, days) in day_cols.iter_mut().enumerate() {
                days.push(run.as_ref().map(|r| r.charges[n].to_string()));
            }
        }
    }
    if key_col.is_empty() {
        return Ok(());
    }
    let [first, second, third] = &day_cols;
    client
        .execute(
            "INSERT INTO ledger.merchant_run
                 (merchant_key, month, merchant, amount, first_on, second_on, third_on)
             SELECT k, m::date, s, a::numeric, d1::date, d2::date, d3::date
             FROM unnest($1::text[], $2::text[], $3::text[], $4::text[], $5::text[], $6::text[], $7::text[])
                 AS q(k, m, s, a, d1, d2, d3)",
            &[
                &key_col,
                &month_col,
                &merchant_col,
                &amount_col,
                first,
                second,
                third,
            ],
        )
        .await
        .map_err(map_pg_err)?;
    Ok(())
}

/// The months are the leaves of a binary tree whose root has the number 1 and whose
/// node `n` has the children `2n` and `2n + 1`. A leaf for every supported month fits.
const LEAVES: i32 = 1 << 17;

fn leaf(month: Month) -> i32 {
    let first = Month {
        year: MIN_YEAR,
        month: 1,
    };
    (LEAVES + month.months_since(first)).clamp(LEAVES, 2 * LEAVES - 1)
}

/// The nodes whose block of months contains this one.
fn nodes_over(month: Month) -> Vec<i32> {
    std::iter::successors(Some(leaf(month)), |n| (*n > 1).then_some(n / 2)).collect()
}

/// The fewest nodes that together stand for the months from `from` until before
/// `until`, or for all months from `from` on.
fn nodes_of(from: Month, until: Option<Month>) -> Vec<i32> {
    let (mut low, mut high) = (leaf(from), until.map_or(2 * LEAVES, leaf));
    let mut nodes = Vec::new();
    while low < high {
        if low % 2 == 1 {
            nodes.push(low);
            low += 1;
        }
        if high % 2 == 1 {
            high -= 1;
            nodes.push(high);
        }
        low /= 2;
        high /= 2;
    }
    nodes
}

/// Sum up the stored runs and the categories of these keys, after [`store_runs`].
async fn store_regular_merchants<C: GenericClient>(
    client: &C,
    keys: &UnjudgedKeys,
    as_of: &AsOf,
) -> Result<(), InsightsError> {
    let keys: Vec<&String> = keys.keys().collect();
    client
        .execute(
            "DELETE FROM ledger.regular_merchant WHERE merchant_key = ANY($1)",
            &[&keys],
        )
        .await
        .map_err(map_pg_err)?;
    // The first month charged like the month before, and the first complete run.
    let rows = client
        .query(
            "SELECT q.merchant_key, first.month::text,
                    (SELECT r.month FROM ledger.merchant_run r
                     WHERE r.merchant_key = q.merchant_key AND r.amount IS NOT NULL
                     ORDER BY r.month LIMIT 1)::text
             FROM unnest($1::text[]) AS q(merchant_key)
             CROSS JOIN LATERAL (
                 SELECT r.month FROM ledger.merchant_run r
                 WHERE r.merchant_key = q.merchant_key
                 ORDER BY r.month LIMIT 1
             ) first",
            &[&keys],
        )
        .await
        .map_err(map_pg_err)?;
    let mut regular: BTreeMap<String, (Month, Option<Month>)> = BTreeMap::new();
    for r in &rows {
        let since = parse_day(&r.get::<_, String>(1), "run month")?.month();
        let run_since = r
            .get::<_, Option<String>>(2)
            .map(|d| parse_day(&d, "run month"))
            .transpose()?
            .map(Day::month);
        regular.insert(r.get(0), (since, run_since));
    }

    // The newest charge of every month from then on, by stepping from month to month.
    let (names, since): (Vec<&String>, Vec<String>) = regular
        .iter()
        .map(|(key, (since, _))| (key, since.first_day().to_string()))
        .unzip();
    let rows = client
        .query(
            "WITH RECURSIVE spelling AS MATERIALIZED (
                 SELECT q.merchant_key, q.since::date AS since, m.merchant
                 FROM unnest($1::text[], $2::text[]) AS q(merchant_key, since)
                 JOIN ledger.merchant m ON m.merchant_key = q.merchant_key
             ), newest AS (
                 SELECT s.merchant_key, s.since, s.merchant, c.booked_on, c.id, c.category
                 FROM spelling s
                 CROSS JOIN LATERAL (
                     SELECT t.booked_on, t.id, t.category
                     FROM ledger.transaction t
                     WHERE t.status <> 'superseded' AND t.flow = 'spend'
                       AND t.duplicate_of IS NULL AND t.amount < 0
                       AND t.merchant = s.merchant AND t.booked_on >= s.since
                       AND t.booked_on <= ($3::text)::date
                     ORDER BY t.booked_on DESC, t.id DESC
                     LIMIT 1
                 ) c
                 UNION ALL
                 SELECT n.merchant_key, n.since, n.merchant, c.booked_on, c.id, c.category
                 FROM newest n
                 CROSS JOIN LATERAL (
                     SELECT t.booked_on, t.id, t.category
                     FROM ledger.transaction t
                     WHERE t.status <> 'superseded' AND t.flow = 'spend'
                       AND t.duplicate_of IS NULL AND t.amount < 0
                       AND t.merchant = n.merchant AND t.booked_on >= n.since
                       AND t.booked_on < date_trunc('month', n.booked_on::timestamp)::date
                     ORDER BY t.booked_on DESC, t.id DESC
                     LIMIT 1
                 ) c
             )
             SELECT merchant_key, booked_on::text, id, category FROM newest",
            &[&names, &since, &as_of.today],
        )
        .await
        .map_err(map_pg_err)?;
    type Newest = ((Day, i64), bool);
    let mut categories: BTreeMap<(String, Month), Newest> = BTreeMap::new();
    for r in &rows {
        let booked_on = parse_day(&r.get::<_, String>(1), "charge day")?;
        let subscription = r.get::<_, Option<&str>>(3) == Some(SUBSCRIPTIONS_CATEGORY);
        let charge = ((booked_on, r.get(2)), subscription);
        categories
            .entry((r.get(0), booked_on.month()))
            .and_modify(|known| *known = charge.max(*known))
            .or_insert(charge);
    }

    let rows = client
        .query(
            "SELECT merchant_key FROM ledger.subscription_decision WHERE merchant_key = ANY($1)",
            &[&names],
        )
        .await
        .map_err(map_pg_err)?;
    let decided: HashSet<String> = rows.iter().map(|r| r.get(0)).collect();

    let (mut names, mut nodes, mut listed) = (Vec::new(), Vec::new(), Vec::new());
    let mut settled = Vec::new();
    let mut changes: BTreeMap<&String, Vec<(Month, bool)>> = BTreeMap::new();
    for ((key, month), (_, subscription)) in &categories {
        let known = changes.entry(key).or_default();
        if known.last().is_none_or(|(_, last)| last != subscription) {
            known.push((*month, *subscription));
        }
    }
    for (key, changes) in changes {
        let Some((_, run_since)) = regular.get(key) else {
            continue;
        };
        for (n, (from, subscription)) in changes.iter().enumerate() {
            let from = match (subscription, run_since) {
                (true, _) => *from,
                (false, Some(run_since)) => *from.max(run_since),
                (false, None) => continue,
            };
            for node in nodes_of(from, changes.get(n + 1).map(|c| c.0)) {
                names.push(key);
                nodes.push(node);
                listed.push(*subscription);
                settled.push(decided.contains(key));
            }
        }
    }
    client
        .execute(
            "INSERT INTO ledger.regular_merchant (merchant_key, node, subscription, decided)
             SELECT * FROM unnest($1::text[], $2::int[], $3::bool[], $4::bool[])",
            &[&names, &nodes, &listed, &settled],
        )
        .await
        .map_err(map_pg_err)?;
    Ok(())
}

/// The last verified day of each of these months that has one.
async fn judge_coverage<C: GenericClient>(
    client: &C,
    months: &BTreeSet<Month>,
    as_of: &AsOf,
) -> Result<BTreeMap<Month, Day>, InsightsError> {
    let (batches, bank_months) = load_coverage_inputs(client, months, as_of).await?;
    Ok(months
        .iter()
        .filter_map(|&m| Some((m, latest_verified_day(&batches, &bank_months, m, m)?)))
        .collect())
}

/// The last verified day of the ledger as it was known at `as_of`.
pub(crate) async fn load_last_verified_day<C: GenericClient>(
    client: &C,
    as_of: &AsOf,
) -> Result<Option<Day>, InsightsError> {
    let prepared_to = load_prepared_to(client).await?;
    let rows = client
        .query(
            "SELECT month::text FROM ledger.month_queue
             UNION
             SELECT m::date::text
             FROM ledger.import_batch b
             CROSS JOIN LATERAL generate_series(
                 date_trunc('month', b.period_from::timestamp),
                 date_trunc('month', b.period_to::timestamp) + INTERVAL '1 month',
                 INTERVAL '1 month'
             ) m
             WHERE b.imported_at > ($1::text)::timestamptz
             UNION
             SELECT date_trunc('month', booked_on::timestamp)::date::text
             FROM ledger.transaction
             WHERE origin = 'csv' AND created_at > ($1::text)::timestamptz
               AND booked_on <= greatest(($2::text)::date, ($3::text)::date)
             UNION
             SELECT date_trunc('month', booked_on::timestamp)::date::text
             FROM ledger.transaction
             WHERE origin = 'csv'
               AND booked_on > least(($2::text)::date, ($3::text)::date)
               AND booked_on <= greatest(($2::text)::date, ($3::text)::date)",
            &[&as_of.at, &as_of.today, &prepared_to],
        )
        .await
        .map_err(map_pg_err)?;
    let unjudged = rows
        .iter()
        .map(|r| Ok(parse_day(&r.get::<_, String>(0), "ledger month")?.month()))
        .collect::<Result<BTreeSet<_>, InsightsError>>()?;
    let skipped: Vec<String> = unjudged.iter().map(|m| m.first_day().to_string()).collect();
    let stored = client
        .query_opt(
            "SELECT verified_to::text FROM ledger.month_coverage
             WHERE month <> ALL($1::text[]::date[])
             ORDER BY month DESC
             LIMIT 1",
            &[&skipped],
        )
        .await
        .map_err(map_pg_err)?
        .map(|r| parse_day(&r.get::<_, String>(0), "verified day"))
        .transpose()?;
    if unjudged.is_empty() {
        return Ok(stored);
    }
    let judged = judge_coverage(client, &unjudged, as_of).await?;
    Ok(stored.max(judged.into_values().max()))
}

/// The two newest charges of each key up to the end of `month`.
async fn load_newest_charges<C: GenericClient>(
    client: &C,
    keys: &BTreeMap<String, BTreeSet<String>>,
    month: Month,
    as_of: &AsOf,
    restored: &[TxRow],
) -> Result<BTreeMap<String, Vec<Charge>>, InsightsError> {
    let spellings: Vec<&String> = keys.values().flatten().collect();
    let rows = client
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
                   AND t.created_at <= ($3::text)::timestamptz
                   AND t.booked_on <= ($4::text)::date
                 ORDER BY t.booked_on DESC, t.id DESC
                 LIMIT 2
             ) c",
            &[
                &spellings,
                &month.last_day().to_string(),
                &as_of.at,
                &as_of.today,
            ],
        )
        .await
        .map_err(map_pg_err)?;
    let mut charges = rows
        .iter()
        .map(decode_charge)
        .collect::<Result<Vec<_>, _>>()?;
    let known = |t: &&TxRow| is_charge(t) && t.booked_on <= month.last_day();
    charges.extend(restored.iter().filter(known).map(charge_of));
    let mut newest: BTreeMap<String, Vec<Charge>> = BTreeMap::new();
    for charge in charges {
        let key = merchant_key(&charge.merchant);
        if keys.contains_key(&key) {
            newest.entry(key).or_default().push(charge);
        }
    }
    for list in newest.values_mut() {
        list.sort_by_key(|c| std::cmp::Reverse((c.booked_on, c.id)));
        list.truncate(2);
    }
    Ok(newest)
}

fn decode_run(r: &tokio_postgres::Row, at: usize) -> Result<RunMonth, InsightsError> {
    let Some(merchant) = r.get::<_, Option<String>>(at) else {
        return Ok(None);
    };
    let day = |n: usize| parse_day(&r.get::<_, String>(at + n), "run date");
    Ok(Some(SubscriptionRun {
        merchant,
        amount: Money::parse_sql(&r.get::<_, String>(at + 1)).map_err(|_| corrupt("run amount"))?,
        charges: [day(2)?, day(3)?, day(4)?],
    }))
}

/// The decisions a report on `month` at `as_of` needs: the merchants confirmed and
/// charged by the end of the month, the last decision, and those about `keys`.
async fn load_decisions<C: GenericClient>(
    client: &C,
    keys: &UnjudgedKeys,
    month: Month,
    as_of: &AsOf,
) -> Result<Vec<SubscriptionDecisionRow>, InsightsError> {
    let keys: Vec<&String> = keys.keys().collect();
    let rows = client
        .query(
            "SELECT d.merchant_key, d.decision,
                    round(extract(epoch FROM d.decided_at) * 1000)::bigint
             FROM (
                 SELECT merchant_key FROM ledger.merchant
                 WHERE confirmed AND first_charge_on <= ($3::text)::date
                 UNION
                 (SELECT merchant_key FROM ledger.subscription_decision
                  WHERE decided_at <= ($1::text)::timestamptz
                  ORDER BY decided_at DESC, merchant_key DESC LIMIT 1)
                 UNION
                 SELECT merchant_key FROM ledger.subscription_decision
                 WHERE merchant_key = ANY($2)
             ) wanted
             JOIN ledger.subscription_decision d USING (merchant_key)
             WHERE d.decided_at <= ($1::text)::timestamptz
             ORDER BY d.merchant_key",
            &[&as_of.at, &keys, &month.last_day().to_string()],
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

/// What the `subscriptions` block of `month` shows: the merchants that are listed,
/// the first candidate in key order, and the decisions about them.
pub(crate) async fn load_subscription_evidence<C: GenericClient>(
    client: &C,
    month: Month,
    as_of: &AsOf,
    hidden: &Hidden,
    mut unjudged: UnjudgedKeys,
) -> Result<(SubscriptionFacts, Vec<SubscriptionDecisionRow>), InsightsError> {
    let decisions = load_decisions(client, &unjudged, month, as_of).await?;
    if !unjudged.is_empty() {
        complete_spellings(client, &mut unjudged).await?;
        keep_notable(client, &mut unjudged, &decisions, as_of, &hidden.restored).await?;
    }
    let month_first = month.first_day().to_string();
    // Merchants that were not decided yet at that instant.
    let rows = client
        .query(
            "SELECT merchant_key FROM ledger.subscription_decision
             WHERE decided_at > ($1::text)::timestamptz",
            &[&as_of.at],
        )
        .await
        .map_err(map_pg_err)?;
    let decided_later: Vec<String> = rows.iter().map(|r| r.get(0)).collect();

    // Listed are the confirmed merchants and the regular ones in the category
    // "Subscriptions". The last decision is shown by name.
    let nodes = nodes_over(month);
    let rows = client
        .query(
            "SELECT merchant_key FROM ledger.regular_merchant
             WHERE node = ANY($1) AND subscription AND NOT decided
             UNION ALL
             SELECT merchant_key FROM ledger.regular_merchant
             WHERE merchant_key = ANY($2) AND node = ANY($1) AND subscription AND decided",
            &[&nodes, &decided_later],
        )
        .await
        .map_err(map_pg_err)?;
    let mut wanted: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for r in &rows {
        wanted.entry(r.get(0)).or_default();
    }
    for d in &decisions {
        wanted.entry(d.merchant_key.clone()).or_default();
    }
    for (key, u) in &unjudged {
        let spellings = wanted.entry(key.clone()).or_default();
        spellings.extend(u.spellings.iter().cloned());
    }
    add_spellings(client, &mut wanted).await?;
    let mut newest = load_newest_charges(client, &wanted, month, as_of, &hidden.restored).await?;

    // Runs of the listed merchants up to this month; those of the merchants that
    // are not judged yet, all of them.
    let listed: Vec<&String> = newest
        .keys()
        .filter(|k| !unjudged.contains_key(*k))
        .collect();
    let rows = client
        .query(
            "SELECT k FROM unnest($1::text[]) AS k
             WHERE EXISTS (
                 SELECT 1 FROM ledger.merchant_run r
                 WHERE r.merchant_key = k AND r.month <= ($2::text)::date)",
            &[&listed, &month_first],
        )
        .await
        .map_err(map_pg_err)?;
    let mut consecutive: HashSet<String> = rows.iter().map(|r| r.get(0)).collect();

    let decided: HashSet<&str> = decisions.iter().map(|d| d.merchant_key.as_str()).collect();
    let mut candidate: Option<SubscriptionCandidate> = None;
    if !unjudged.is_empty() {
        let keys: Vec<&String> = unjudged.keys().collect();
        let rows = client
            .query(
                "SELECT merchant_key, month::text, merchant, amount::text,
                        first_on::text, second_on::text, third_on::text
                 FROM ledger.merchant_run
                 WHERE merchant_key = ANY($1) AND month <= ($2::text)::date",
                &[&keys, &month_first],
            )
            .await
            .map_err(map_pg_err)?;
        let mut runs: BTreeMap<String, BTreeMap<Month, RunMonth>> = BTreeMap::new();
        for r in &rows {
            let (key, m) = (
                r.get::<_, String>(0),
                parse_day(&r.get::<_, String>(1), "run month")?.month(),
            );
            if unjudged
                .get(&key)
                .is_some_and(|u| !u.affected().contains(&m))
            {
                runs.entry(key).or_default().insert(m, decode_run(r, 2)?);
            }
        }
        for (key, judged) in judge_runs(client, &unjudged, as_of, &hidden.restored).await? {
            let known = judged.into_iter().filter(|(m, _)| *m <= month);
            runs.entry(key).or_default().extend(known);
        }
        for (key, months) in runs {
            let shown = newest.get(&key).and_then(|c| c.first());
            let in_category =
                shown.is_some_and(|c| c.category.as_deref() == Some(SUBSCRIPTIONS_CATEGORY));
            if months.is_empty() {
                continue;
            }
            consecutive.insert(key.clone());
            let newest_run = months.into_values().rev().flatten().next();
            if candidate.is_none()
                && !in_category
                && !decided.contains(key.as_str())
                && let Some(run) = newest_run
            {
                candidate = Some(run.into_candidate(&key));
            }
        }
    }
    let stored = find_offered(client, &nodes, &decided_later, &unjudged).await?;
    if let Some(key) = stored
        && candidate.as_ref().is_none_or(|c| key < c.merchant_key)
        && let Some(run) = load_newest_run(client, &key, &month_first).await?
    {
        candidate = Some(run.into_candidate(&key));
    }

    let histories = wanted
        .into_keys()
        .filter_map(|key| {
            let mut charges = newest.remove(&key)?.into_iter();
            Some(SubscriptionHistory {
                latest: charges.next()?,
                previous: charges.next(),
                consecutive: consecutive.contains(&key),
                key,
            })
        })
        .collect();
    let facts = SubscriptionFacts {
        histories,
        candidate,
    };
    Ok((facts, decisions))
}

/// The spellings that rows waiting for a category may have and that contain the
/// upper-cased `pattern_key`.
pub(crate) async fn find_waiting_merchants<C: GenericClient>(
    client: &C,
    pattern_key: &str,
    as_of: &AsOf,
    hidden: &Hidden,
) -> Result<Vec<String>, InsightsError> {
    let rows = client
        .query(
            "SELECT merchant FROM ledger.merchant WHERE waiting AND grams @> $1",
            &[&pattern_grams(pattern_key)],
        )
        .await
        .map_err(map_pg_err)?;
    let mut spellings: BTreeSet<String> = rows.iter().map(|r| r.get(0)).collect();
    for unjudged in load_unjudged(client, as_of, hidden).await?.into_values() {
        spellings.extend(unjudged.spellings);
    }
    spellings.retain(|s| s.to_uppercase().contains(pattern_key));
    Ok(spellings.into_iter().collect())
}

/// The first undecided merchant key that can be offered in the month of these nodes.
async fn find_offered<C: GenericClient>(
    client: &C,
    nodes: &[i32],
    decided_later: &[String],
    unjudged: &UnjudgedKeys,
) -> Result<Option<String>, InsightsError> {
    let skipped: Vec<&String> = unjudged.keys().collect();
    let rows = client
        .query(
            "SELECT first.merchant_key
             FROM unnest($1::int[]) AS n(node)
             CROSS JOIN LATERAL (
                 SELECT g.merchant_key FROM ledger.regular_merchant g
                 WHERE g.node = n.node AND NOT g.subscription AND NOT g.decided
                   AND g.merchant_key <> ALL($3)
                 ORDER BY g.merchant_key LIMIT 1
             ) first
             UNION ALL
             (SELECT merchant_key FROM ledger.regular_merchant
              WHERE merchant_key = ANY($2) AND node = ANY($1)
                AND NOT subscription AND decided AND merchant_key <> ALL($3)
              ORDER BY merchant_key LIMIT 1)",
            &[&nodes, &decided_later, &skipped],
        )
        .await
        .map_err(map_pg_err)?;
    Ok(rows.iter().map(|r| r.get(0)).min())
}

/// The newest stored run of this key up to the month.
async fn load_newest_run<C: GenericClient>(
    client: &C,
    key: &str,
    month_first: &str,
) -> Result<RunMonth, InsightsError> {
    let row = client
        .query_opt(
            "SELECT merchant, amount::text, first_on::text, second_on::text, third_on::text
             FROM ledger.merchant_run
             WHERE merchant_key = $1 AND amount IS NOT NULL AND month <= ($2::text)::date
             ORDER BY month DESC
             LIMIT 1",
            &[&key, &month_first],
        )
        .await
        .map_err(map_pg_err)?;
    Ok(row.map(|r| decode_run(&r, 0)).transpose()?.flatten())
}

/// How many of the newest rows to look at before every queued spelling is looked up.
const NEWEST_ROWS: i64 = 500;

/// The merchants with the newest spend rows, newest first.
pub(crate) async fn load_recent_merchants<C: GenericClient>(
    client: &C,
    as_of: &AsOf,
    hidden: &Hidden,
    unjudged: &UnjudgedKeys,
) -> Result<Vec<String>, InsightsError> {
    let spellings: Vec<&String> = unjudged.values().flat_map(|u| &u.spellings).collect();
    if spellings.len() as i64 > NEWEST_ROWS {
        let rows = client
            .query(
                "SELECT booked_on::text, id, merchant
                 FROM ledger.transaction
                 WHERE status <> 'superseded' AND flow = 'spend'
                   AND created_at <= ($1::text)::timestamptz
                   AND booked_on <= ($2::text)::date
                 ORDER BY booked_on DESC, id DESC
                 LIMIT $3",
                &[&as_of.at, &as_of.today, &NEWEST_ROWS],
            )
            .await
            .map_err(map_pg_err)?;
        let newest = rows
            .iter()
            .map(|r| {
                let day = parse_day(&r.get::<_, String>(0), "booked_on")?;
                Ok((day, r.get(1), r.get(2)))
            })
            .collect::<Result<Vec<_>, InsightsError>>()?;
        let recent = newest_merchants(newest, hidden);
        if recent.len() == RECENT_MERCHANTS {
            return Ok(recent);
        }
    }
    let rows = client
        .query(
            "(SELECT m.merchant, m.last_spend_on::text, m.last_spend_id
              FROM ledger.merchant m
              WHERE m.last_spend_on IS NOT NULL AND m.merchant <> ALL($1)
              ORDER BY m.last_spend_on DESC, m.last_spend_id DESC
              LIMIT $4)
             UNION ALL
             SELECT s.merchant, latest.booked_on::text, latest.id
             FROM unnest($1::text[]) AS s(merchant)
             CROSS JOIN LATERAL (
                 SELECT t.booked_on, t.id
                 FROM ledger.transaction t
                 WHERE t.status <> 'superseded' AND t.flow = 'spend'
                   AND t.merchant = s.merchant
                   AND t.created_at <= ($2::text)::timestamptz
                   AND t.booked_on <= ($3::text)::date
                 ORDER BY t.booked_on DESC, t.id DESC
                 LIMIT 1
             ) latest",
            &[
                &spellings,
                &as_of.at,
                &as_of.today,
                &(RECENT_MERCHANTS as i64),
            ],
        )
        .await
        .map_err(map_pg_err)?;
    let newest = rows
        .iter()
        .map(|r| {
            let day = parse_day(&r.get::<_, String>(1), "booked_on")?;
            Ok((day, r.get::<_, i64>(2), r.get::<_, String>(0)))
        })
        .collect::<Result<Vec<_>, InsightsError>>()?;
    Ok(newest_merchants(newest, hidden))
}

/// The merchants of these rows and of the restored ones, newest first.
fn newest_merchants(mut newest: Vec<(Day, i64, String)>, hidden: &Hidden) -> Vec<String> {
    newest.extend(
        hidden
            .restored
            .iter()
            .filter(|t| t.flow == "spend")
            .map(|t| (t.booked_on, t.id, t.merchant.clone())),
    );
    newest.sort_unstable_by(|a, b| b.cmp(a));
    let mut seen = HashSet::new();
    newest
        .into_iter()
        .map(|(_, _, merchant)| merchant)
        .filter(|m| seen.insert(m.clone()))
        .take(RECENT_MERCHANTS)
        .collect()
}

/// The newest spelling of the merchant with key `key`, if a live row booked up to
/// `today` has it.
pub(crate) async fn find_merchant_by_key<C: GenericClient>(
    client: &C,
    key: &str,
    today: Day,
) -> Result<Option<String>, InsightsError> {
    let rows = client
        .query(
            "SELECT merchant FROM ledger.merchant_queue
             UNION
             SELECT t.merchant FROM ledger.state s
             JOIN ledger.transaction t
               ON t.booked_on > s.prepared_to AND t.booked_on <= ($1::text)::date",
            &[&today.to_string()],
        )
        .await
        .map_err(map_pg_err)?;
    let queued = rows.iter().map(|r| r.get::<_, String>(0));
    let mut keys = BTreeMap::from([(
        key.to_owned(),
        queued.filter(|m| merchant_key(m) == key).collect(),
    )]);
    add_spellings(client, &mut keys).await?;
    let spellings: Vec<&String> = keys.values().flatten().collect();
    let row = client
        .query_opt(
            "SELECT latest.merchant
             FROM unnest($1::text[]) AS s(merchant)
             CROSS JOIN LATERAL (
                 SELECT t.merchant, t.booked_on, t.id
                 FROM ledger.transaction t
                 WHERE t.status <> 'superseded' AND t.merchant = s.merchant
                   AND t.booked_on <= ($2::text)::date
                 ORDER BY t.booked_on DESC, t.id DESC
                 LIMIT 1
             ) latest
             ORDER BY latest.booked_on DESC, latest.id DESC
             LIMIT 1",
            &[&spellings, &today.to_string()],
        )
        .await
        .map_err(map_pg_err)?;
    Ok(row.map(|r| r.get(0)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nodes_stand_for_exactly_the_months_of_a_span() {
        let month = |s: &str| Month::parse(s).unwrap();
        let spans = [
            ("1900-01", None),
            ("1900-01", Some("1900-02")),
            ("2024-05", Some("2024-06")),
            ("2024-05", Some("2026-12")),
            ("2025-01", Some("2025-01")),
            ("2026-12", None),
            ("9999-12", None),
        ];
        let probes = [
            "1900-01", "1900-02", "2024-04", "2024-05", "2024-06", "2025-01", "2026-11", "2026-12",
            "2027-01", "9999-11", "9999-12",
        ];
        for (from, until) in spans {
            let (from, until) = (month(from), until.map(month));
            let nodes = nodes_of(from, until);
            assert!(nodes.len() <= 34, "{from} {until:?}: {nodes:?}");
            for probe in probes.map(month) {
                let over = nodes_over(probe);
                assert_eq!(over.len(), 18);
                let shared = nodes.iter().filter(|n| over.contains(n)).count();
                let inside = from <= probe && until.is_none_or(|u| probe < u);
                assert_eq!(shared, usize::from(inside), "{probe} in {from} {until:?}");
            }
        }
    }
}
