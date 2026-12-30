//! Loading and applying pending-duplicate pairs (Contract §2.3).
//!
//! CSV preview, CSV commit, manual creation, and manual edit all go through
//! [`plan_for_seeds`], and a commit stores the pairs of the plan it compared with the
//! preview, so the two cannot choose different pairs.

use std::collections::{BTreeSet, HashMap, HashSet};

use deadpool_postgres::GenericClient;
use penatia_insights::dates::{Day, format_utc_rfc3339};
use penatia_insights::money::Money;
use penatia_insights::ports::InsightsError;
use penatia_insights::rules::{
    DUPLICATE_MAX_DAYS, DupBank, DupBankKey, DupManual, DupTransition, merchant_key,
    plan_duplicates,
};

use super::map_pg_err;

fn parse_day(text: &str) -> Result<Day, InsightsError> {
    Day::parse(text).map_err(|_| InsightsError::Unavailable("invalid transaction date".to_owned()))
}

fn parse_amount(text: &str) -> Result<Money, InsightsError> {
    Money::parse_sql(text)
        .map_err(|_| InsightsError::Unavailable("invalid transaction amount".to_owned()))
}

/// One row whose possible pairs must be reconsidered: an added or edited row,
/// or the place an edited row used to be.
#[derive(Clone, Debug)]
pub(crate) struct DupSeed {
    pub booked_on: Day,
    pub amount: Money,
    pub merchant_key: String,
}

/// Ledger rows near the seeds, and the partners of these rows.
#[derive(Default)]
struct Neighbourhood {
    manuals: Vec<DupManual>,
    banks: Vec<DupBank>,
    manual_versions: HashMap<i64, i32>,
    seen: HashSet<i64>,
}

impl Neighbourhood {
    /// Take the rows that share an amount and merchant key with a seed.
    fn add(
        &mut self,
        account: &str,
        keys: &HashSet<(Money, String)>,
        rows: &[tokio_postgres::Row],
    ) -> Result<(), InsightsError> {
        for r in rows {
            let id: i64 = r.get(0);
            let booked_on = parse_day(r.get(2))?;
            let amount = parse_amount(r.get(3))?;
            let key = merchant_key(r.get(4));
            if !keys.contains(&(amount, key.clone())) || !self.seen.insert(id) {
                continue;
            }
            if r.get::<_, &str>(6) == "csv" {
                self.banks.push(DupBank {
                    key: DupBankKey::Existing(id),
                    account: account.to_owned(),
                    booked_on,
                    amount,
                    merchant_key: key,
                });
            } else {
                self.manual_versions.insert(id, r.get(1));
                self.manuals.push(DupManual {
                    id,
                    account: account.to_owned(),
                    booked_on,
                    amount,
                    merchant_key: key,
                    current_duplicate_of: r.get(5),
                });
            }
        }
        Ok(())
    }
}

/// Load the pairable rows of `account` with these amounts and days, and the
/// partners those rows have now. Bank rows that already absorbed a manual row are
/// settled and left out.
async fn load_near<C: GenericClient>(
    client: &C,
    account: &str,
    keys: &HashSet<(Money, String)>,
    ranges: &[(Money, Day, Day)],
    found: &mut Neighbourhood,
) -> Result<(), InsightsError> {
    let amounts: Vec<String> = ranges.iter().map(|r| r.0.to_wire()).collect();
    let from: Vec<String> = ranges.iter().map(|r| r.1.to_string()).collect();
    let to: Vec<String> = ranges.iter().map(|r| r.2.to_string()).collect();
    let rows = client
        .query(
            "SELECT t.id, t.version, t.booked_on::text, t.amount::text, t.merchant,
                    t.duplicate_of, t.origin
             FROM unnest($2::text[], $3::text[], $4::text[]) AS q(amount, lo, hi)
             CROSS JOIN LATERAL (
                 SELECT t.*
                 FROM ledger.transaction t
                 WHERE t.account = $1
                   AND t.amount = q.amount::numeric
                   AND t.booked_on BETWEEN q.lo::date AND q.hi::date
                   AND ((t.origin = 'csv' AND t.status = 'posted')
                        OR (t.origin = 'manual' AND t.status = 'provisional'))
             ) t
             WHERE NOT EXISTS (SELECT 1 FROM ledger.transaction s WHERE s.superseded_by = t.id)",
            &[&account, &amounts, &from, &to],
        )
        .await
        .map_err(map_pg_err)?;
    found.add(account, keys, &rows)?;

    let partners: Vec<i64> = found
        .manuals
        .iter()
        .filter_map(|m| m.current_duplicate_of)
        .filter(|id| !found.seen.contains(id))
        .collect();
    let banks: Vec<i64> = found
        .banks
        .iter()
        .filter_map(|b| match b.key {
            DupBankKey::Existing(id) => Some(id),
            DupBankKey::PendingLine(_) => None,
        })
        .collect();
    let rows = client
        .query(
            "SELECT t.id, t.version, t.booked_on::text, t.amount::text, t.merchant,
                    t.duplicate_of, t.origin
             FROM ledger.transaction t WHERE t.id = ANY($1)
             UNION ALL
             SELECT t.id, t.version, t.booked_on::text, t.amount::text, t.merchant,
                    t.duplicate_of, t.origin
             FROM ledger.transaction t WHERE t.duplicate_of = ANY($2)",
            &[&partners, &banks],
        )
        .await
        .map_err(map_pg_err)?;
    found.add(account, keys, &rows)
}

/// Plan the pairs that a change to `seeds` can affect (Contract §2.3 duplicate
/// matching). `pending` are bank rows that are not stored yet. Returns the
/// changes and the versions of the manual rows that were considered.
///
/// A row's pair depends only on the rows within [`DUPLICATE_MAX_DAYS`] and their
/// partners. If the plan reconsiders a row further away, because one row's gain
/// is another's loss, the rows around that one are loaded too and the plan is
/// made again. The distance doubles each time, so a long run of changes needs few
/// rounds, and a long run of settled pairs is never read.
pub(crate) async fn plan_for_seeds<C: GenericClient>(
    client: &C,
    account: &str,
    seeds: &[DupSeed],
    pending: Vec<DupBank>,
    touched_manuals: &HashSet<i64>,
    touched_banks: &HashSet<DupBankKey>,
) -> Result<(Vec<DupTransition>, HashMap<i64, i32>), InsightsError> {
    let keys: HashSet<(Money, String)> = seeds
        .iter()
        .map(|s| (s.amount, s.merchant_key.clone()))
        .collect();
    let mut found = Neighbourhood {
        banks: pending,
        ..Neighbourhood::default()
    };
    // Rows whose surroundings are needed, and the ranges of days already loaded.
    let mut wanted: BTreeSet<(Money, Day)> =
        seeds.iter().map(|s| (s.amount, s.booked_on)).collect();
    let mut loaded: HashMap<Money, Vec<(Day, Day)>> = HashMap::new();
    let mut radius = 2 * DUPLICATE_MAX_DAYS;
    loop {
        let mut ranges: Vec<(Money, Day, Day)> = Vec::new();
        for &(amount, day) in &wanted {
            let (from, to) = (day.sub_days(radius), day.add_days(radius));
            match ranges.last_mut() {
                Some((a, _, last)) if *a == amount && from <= last.add_days(1) => *last = to,
                _ => ranges.push((amount, from, to)),
            }
        }
        load_near(client, account, &keys, &ranges, &mut found).await?;
        for (amount, from, to) in ranges {
            loaded.entry(amount).or_default().push((from, to));
        }

        let manual_ids: Vec<i64> = found.manuals.iter().map(|m| m.id).collect();
        let rows = client
            .query(
                "SELECT manual_id, bank_id FROM ledger.duplicate_pair WHERE manual_id = ANY($1)",
                &[&manual_ids],
            )
            .await
            .map_err(map_pg_err)?;
        let excluded: HashSet<(i64, i64)> =
            rows.into_iter().map(|r| (r.get(0), r.get(1))).collect();
        // Of a large file, few rows can be paired with an entry at all.
        let entered: HashSet<(Money, &str)> = found
            .manuals
            .iter()
            .map(|m| (m.amount, m.merchant_key.as_str()))
            .collect();
        let banks: Vec<DupBank> = found
            .banks
            .iter()
            .filter(|b| entered.contains(&(b.amount, b.merchant_key.as_str())))
            .cloned()
            .collect();
        let plan = plan_duplicates(
            &found.manuals,
            &banks,
            &excluded,
            touched_manuals,
            touched_banks,
        );
        wanted = plan
            .reached
            .iter()
            .map(|&(cents, day)| (Money(cents), day))
            .filter(|&(amount, day)| {
                let (from, to) = (
                    day.sub_days(DUPLICATE_MAX_DAYS),
                    day.add_days(DUPLICATE_MAX_DAYS),
                );
                let ranges = loaded.get(&amount).map(Vec::as_slice).unwrap_or_default();
                !ranges.iter().any(|(low, high)| *low <= from && to <= *high)
            })
            .collect();
        if wanted.is_empty() {
            return Ok((plan.changes, found.manual_versions));
        }
        radius = radius.saturating_mul(2).min(MAX_RADIUS_DAYS);
    }
}

/// Enough for a decade in one round; further rows are found in further rounds.
const MAX_RADIUS_DAYS: i64 = 4096;

/// Re-evaluate the pairs that the given added or edited rows can affect, and
/// store only the pairs that change. The caller holds the ledger lock.
///
/// Every manual row whose pair changes gets a new version, except
/// `already_bumped`: a row this transaction inserted or already updated.
pub(crate) async fn reconcile_duplicates<C: GenericClient>(
    client: &C,
    account: &str,
    seeds: &[DupSeed],
    touched_manuals: &HashSet<i64>,
    touched_banks: &HashSet<i64>,
    already_bumped: Option<i64>,
    now_ms: i64,
) -> Result<(), InsightsError> {
    let touched_banks: HashSet<DupBankKey> = touched_banks
        .iter()
        .map(|&id| DupBankKey::Existing(id))
        .collect();
    let (changes, _) = plan_for_seeds(
        client,
        account,
        seeds,
        Vec::new(),
        touched_manuals,
        &touched_banks,
    )
    .await?;
    let changes: Vec<(i64, Option<i64>)> = changes
        .iter()
        .map(|c| match c.bank {
            Some(DupBankKey::Existing(id)) => (c.manual_id, Some(id)),
            _ => (c.manual_id, None),
        })
        .collect();
    store_pairs(client, &changes, already_bumped, now_ms).await
}

/// Store the new bank row, or none, of each of these manual rows.
pub(crate) async fn store_pairs<C: GenericClient>(
    client: &C,
    changes: &[(i64, Option<i64>)],
    already_bumped: Option<i64>,
    now_ms: i64,
) -> Result<(), InsightsError> {
    if changes.is_empty() {
        return Ok(());
    }
    let (ids, banks): (Vec<i64>, Vec<Option<i64>>) = changes.iter().copied().unzip();
    // Release every changing row first: a bank row may move from one manual row
    // to another, and at most one row may claim it at any time.
    client
        .execute(
            "UPDATE ledger.transaction SET duplicate_of = NULL
             WHERE id = ANY($1) AND duplicate_of IS NOT NULL",
            &[&ids],
        )
        .await
        .map_err(map_pg_err)?;
    client
        .execute(
            "UPDATE ledger.transaction t
             SET duplicate_of = c.bank_id,
                 version = t.version + CASE WHEN t.id = $3 THEN 0 ELSE 1 END,
                 updated_at = ($4::text)::timestamptz
             FROM unnest($1::bigint[], $2::bigint[]) AS c(manual_id, bank_id)
             WHERE t.id = c.manual_id",
            &[
                &ids,
                &banks,
                &already_bumped.unwrap_or(0),
                &format_utc_rfc3339(now_ms),
            ],
        )
        .await
        .map_err(map_pg_err)?;
    Ok(())
}
