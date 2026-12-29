//! Loading and applying pending-duplicate pairs (Contract §2.3).
//!
//! CSV preview, CSV commit, manual creation, and manual edit all go through
//! [`load_duplicate_neighbourhood`] and the same domain planner, so a preview
//! and its confirmation cannot choose different pairs.

use std::collections::{HashMap, HashSet};

use deadpool_postgres::GenericClient;
use penatia_insights::dates::{Day, format_utc_rfc3339};
use penatia_insights::money::Money;
use penatia_insights::ports::InsightsError;
use penatia_insights::rules::{
    DUPLICATE_MAX_DAYS, DupBank, DupBankKey, DupManual, merchant_key, plan_duplicate_changes,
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
    /// A bank row pairs with manual rows, and a manual row with bank rows.
    pub is_bank: bool,
}

/// Every ledger row that a change to the seeds could affect.
#[derive(Default)]
pub(crate) struct DupNeighbourhood {
    pub manuals: Vec<DupManual>,
    pub banks: Vec<DupBank>,
    pub manual_versions: HashMap<i64, i32>,
    pub excluded_pairs: HashSet<(i64, i64)>,
}

/// Load the rows of `account` reachable from `seeds` through possible pairs
/// (Contract §2.3 duplicate matching), so that [`plan_duplicate_changes`]
/// always sees both sides of every pair it may change.
///
/// Each round looks up only the opposite side of the rows found in the round
/// before, by `(account, amount, day)`, and stops when a round finds nothing.
/// Bank rows that already absorbed a manual row are settled and left out.
pub(crate) async fn load_duplicate_neighbourhood<C: GenericClient>(
    client: &C,
    account: &str,
    seeds: &[DupSeed],
) -> Result<DupNeighbourhood, InsightsError> {
    let mut found = DupNeighbourhood::default();
    let keys: HashSet<(Money, String)> = seeds
        .iter()
        .map(|s| (s.amount, s.merchant_key.clone()))
        .collect();
    let mut seen_rows: HashSet<i64> = HashSet::new();
    // (amount, day, look for bank rows)
    let mut asked: HashSet<(Money, Day, bool)> = HashSet::new();
    let mut frontier: Vec<(Money, Day, bool)> = seeds
        .iter()
        .flat_map(|s| {
            // A manual row is itself reconsidered, so its own side is loaded too.
            let own_side = (!s.is_bank).then_some((s.amount, s.booked_on, false));
            std::iter::once((s.amount, s.booked_on, !s.is_bank)).chain(own_side)
        })
        .filter(|q| asked.insert(*q))
        .collect();

    while !frontier.is_empty() {
        let mut next = Vec::new();
        for want_banks in [true, false] {
            let (amounts, days): (Vec<String>, Vec<String>) = frontier
                .iter()
                .filter(|(_, _, banks)| *banks == want_banks)
                .map(|(amount, day, _)| (amount.to_wire(), day.to_string()))
                .unzip();
            if amounts.is_empty() {
                continue;
            }
            let (origin, status) = if want_banks {
                ("csv", "posted")
            } else {
                ("manual", "provisional")
            };
            let rows = client
                .query(
                    "SELECT DISTINCT t.id, t.version, t.booked_on::text, t.amount::text,
                            t.merchant, t.duplicate_of
                     FROM unnest($2::text[], $3::text[]) AS q(amount, day)
                     JOIN ledger.transaction t
                       ON t.account = $1
                      AND t.amount = q.amount::numeric
                      AND t.booked_on BETWEEN q.day::date - $6::int AND q.day::date + $6::int
                     WHERE t.origin = $4
                       AND t.status = $5
                       AND NOT EXISTS (
                           SELECT 1 FROM ledger.transaction s WHERE s.superseded_by = t.id
                       )
                     ORDER BY t.id",
                    &[
                        &account,
                        &amounts,
                        &days,
                        &origin,
                        &status,
                        &(DUPLICATE_MAX_DAYS as i32),
                    ],
                )
                .await
                .map_err(map_pg_err)?;
            for r in &rows {
                let id: i64 = r.get(0);
                let booked_on = parse_day(r.get(2))?;
                let amount = parse_amount(r.get(3))?;
                let key = merchant_key(r.get(4));
                if !keys.contains(&(amount, key.clone())) || !seen_rows.insert(id) {
                    continue;
                }
                if asked.insert((amount, booked_on, !want_banks)) {
                    next.push((amount, booked_on, !want_banks));
                }
                if want_banks {
                    found.banks.push(DupBank {
                        key: DupBankKey::Existing(id),
                        account: account.to_owned(),
                        booked_on,
                        amount,
                        merchant_key: key,
                    });
                } else {
                    found.manual_versions.insert(id, r.get(1));
                    found.manuals.push(DupManual {
                        id,
                        account: account.to_owned(),
                        booked_on,
                        amount,
                        merchant_key: key,
                        current_duplicate_of: r.get(5),
                    });
                }
            }
        }
        frontier = next;
    }

    if !found.manuals.is_empty() {
        let manual_ids: Vec<i64> = found.manuals.iter().map(|m| m.id).collect();
        let rows = client
            .query(
                "SELECT manual_id, bank_id FROM ledger.duplicate_pair WHERE manual_id = ANY($1)",
                &[&manual_ids],
            )
            .await
            .map_err(map_pg_err)?;
        found.excluded_pairs = rows.into_iter().map(|r| (r.get(0), r.get(1))).collect();
    }
    Ok(found)
}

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
    let near = load_duplicate_neighbourhood(client, account, seeds).await?;
    let touched_banks: HashSet<DupBankKey> = touched_banks
        .iter()
        .map(|&id| DupBankKey::Existing(id))
        .collect();
    let changes = plan_duplicate_changes(
        &near.manuals,
        &near.banks,
        &near.excluded_pairs,
        touched_manuals,
        &touched_banks,
    );
    if changes.is_empty() {
        return Ok(());
    }
    let ids: Vec<i64> = changes.iter().map(|c| c.manual_id).collect();
    let banks: Vec<Option<i64>> = changes
        .iter()
        .map(|c| match c.bank {
            Some(DupBankKey::Existing(id)) => Some(id),
            _ => None,
        })
        .collect();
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
