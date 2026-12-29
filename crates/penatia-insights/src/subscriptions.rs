//! Subscription detection (Contract §2.3 Personal).
//!
//! Works on compact per-merchant evidence, so a caller can judge the whole
//! history up to the viewed month without loading every transaction.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use crate::dates::{Day, Month};
use crate::money::Money;
use crate::personal::SubscriptionDecisionRow;
use crate::types::{
    SubscriptionCandidate, SubscriptionDecided, SubscriptionDecisionKind, SubscriptionItem,
    SubscriptionsBlock, SubscriptionsState,
};

const SUBSCRIPTIONS_CATEGORY: &str = "Subscriptions";
/// Most days between two charges that can both be within 3 days of a third.
const PAIR_DAY_SPREAD: u8 = 6;

/// One counted spend debit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Charge {
    pub id: i64,
    pub merchant: String,
    pub booked_on: Day,
    /// Negative, as stored.
    pub amount: Money,
    pub category: Option<String>,
}

/// What is known about one merchant key's charges up to the viewed month.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SubscriptionHistory {
    pub key: String,
    pub latest: Charge,
    pub previous: Option<Charge>,
    /// Every month with at least one charge.
    pub months: BTreeSet<Month>,
}

impl SubscriptionHistory {
    /// Add evidence about another spelling of the same merchant key.
    pub fn merge(&mut self, other: Self) {
        self.months.extend(other.months);
        let mut newest: Vec<Charge> = [
            Some(self.latest.clone()),
            self.previous.take(),
            Some(other.latest),
            other.previous,
        ]
        .into_iter()
        .flatten()
        .collect();
        newest.sort_by_key(|c| std::cmp::Reverse((c.booked_on, c.id)));
        let mut newest = newest.into_iter();
        if let Some(latest) = newest.next() {
            self.latest = latest;
        }
        self.previous = newest.next();
    }

    fn is_subscription_category(&self) -> bool {
        self.latest.category.as_deref() == Some(SUBSCRIPTIONS_CATEGORY)
    }

    /// Whether the merchant could be offered as a candidate, given that
    /// nothing has been decided about it.
    pub fn may_be_candidate(&self) -> bool {
        !self.is_subscription_category() && has_consecutive_months(&self.months, 3)
    }
}

/// Evidence for the `subscriptions` block, histories ascending by key.
#[derive(Clone, Debug, Default)]
pub struct SubscriptionFacts {
    pub histories: Vec<SubscriptionHistory>,
    pub candidate: Option<SubscriptionCandidate>,
}

fn overflow() -> String {
    "subscription amount out of range".to_owned()
}

fn cost(charge: &Charge) -> Result<Money, String> {
    charge.amount.checked_neg().ok_or_else(overflow)
}

/// Compute the `subscriptions` block.
///
/// `enough_history` is whether the ledger holds rows in at least two months.
pub fn compute_subscriptions(
    facts: &SubscriptionFacts,
    decisions: &[SubscriptionDecisionRow],
    enough_history: bool,
    explicit_decided: Option<SubscriptionDecided>,
) -> Result<SubscriptionsBlock, String> {
    let decision_by_key: HashMap<&str, SubscriptionDecisionKind> = decisions
        .iter()
        .map(|d| (d.merchant_key.as_str(), d.decision))
        .collect();

    let mut items = Vec::new();
    for history in &facts.histories {
        let listed = match decision_by_key.get(history.key.as_str()) {
            Some(SubscriptionDecisionKind::Confirmed) => true,
            Some(SubscriptionDecisionKind::Dismissed) => false,
            None => {
                history.is_subscription_category() && has_consecutive_months(&history.months, 2)
            }
        };
        if !listed {
            continue;
        }
        let latest = &history.latest;
        let amount = cost(latest)?;
        let delta = match &history.previous {
            Some(previous) => Some(amount.checked_sub(cost(previous)?).ok_or_else(overflow)?),
            None => None,
        };
        items.push(SubscriptionItem {
            merchant: latest.merchant.clone(),
            merchant_key: history.key.clone(),
            amount,
            delta,
            last_charged: latest.booked_on,
            next_expected: latest
                .booked_on
                .month()
                .next()
                .clamped_day(latest.booked_on.day()),
        });
    }

    let state = if !enough_history && items.is_empty() {
        SubscriptionsState::NeedHistory
    } else {
        SubscriptionsState::Ok
    };
    let monthly_total = if state == SubscriptionsState::Ok {
        Some(Money::checked_sum(items.iter().map(|i| i.amount))?)
    } else {
        None
    };

    let decided = explicit_decided.or_else(|| {
        decisions
            .iter()
            .max_by_key(|d| (d.decided_at, &d.merchant_key))
            .map(|d| SubscriptionDecided {
                merchant: facts
                    .histories
                    .iter()
                    .find(|h| h.key == d.merchant_key)
                    .map_or_else(|| d.merchant_key.clone(), |h| h.latest.merchant.clone()),
                merchant_key: d.merchant_key.clone(),
                decision: d.decision,
            })
    });

    Ok(SubscriptionsBlock {
        state,
        monthly_total,
        items,
        candidate: facts.candidate.clone(),
        decided,
    })
}

fn has_consecutive_months(months: &BTreeSet<Month>, needed: usize) -> bool {
    let mut run = 0;
    let mut previous: Option<Month> = None;
    for &m in months {
        run = match previous {
            Some(p) if m.months_since(p) == 1 => run + 1,
            _ => 1,
        };
        if run >= needed {
            return true;
        }
        previous = Some(m);
    }
    false
}

/// One calendar month's charges, by day of month and then by amount. Of equal
/// charges on one day only the newest is kept: they qualify alike.
#[derive(Default)]
struct MonthIndex<'a> {
    by_day: BTreeMap<u8, Vec<(i64, &'a Charge)>>,
}

impl<'a> MonthIndex<'a> {
    fn add(&mut self, cents: i64, charge: &'a Charge) {
        self.by_day
            .entry(charge.booked_on.day())
            .or_default()
            .push((cents, charge));
    }

    fn finish(&mut self) {
        for list in self.by_day.values_mut() {
            list.sort_by_key(|(cents, c)| (*cents, std::cmp::Reverse(c.id)));
            list.dedup_by_key(|(cents, _)| *cents);
        }
    }

    /// Charges near `day` whose amount could share a median with `cents`,
    /// newest first.
    fn near(&self, day: u8, cents: i64) -> impl Iterator<Item = (i64, &'a Charge)> {
        let days = day.saturating_sub(PAIR_DAY_SPREAD)..=day.saturating_add(PAIR_DAY_SPREAD);
        self.by_day.range(days).rev().flat_map(move |(_, list)| {
            // Both within 10 % of one median: 9 * larger <= 11 * smaller.
            let lo = list.partition_point(|(a, _)| i128::from(*a) * 11 < i128::from(cents) * 9);
            let hi = list.partition_point(|(a, _)| i128::from(*a) * 9 <= i128::from(cents) * 11);
            let mut hits = list.get(lo..hi).unwrap_or_default().to_vec();
            hits.sort_by_key(|(_, c)| std::cmp::Reverse(c.id));
            hits
        })
    }

    fn newest_first(&self) -> impl Iterator<Item = (i64, &'a Charge)> {
        self.by_day.values().rev().flat_map(|list| {
            let mut all = list.clone();
            all.sort_by_key(|(_, c)| std::cmp::Reverse(c.id));
            all
        })
    }
}

/// Whether the three charges have the same amount (within 10 % of their median)
/// on the same day of month (± 3 days).
fn qualifies(charges: [(i64, &Charge); 3]) -> bool {
    let mut amounts = charges.map(|(cents, _)| i128::from(cents));
    amounts.sort_unstable();
    let mut days = charges.map(|(_, c)| i32::from(c.booked_on.day()));
    days.sort_unstable();
    amounts
        .iter()
        .all(|a| (a - amounts[1]).abs() * 10 <= amounts[1])
        && days.iter().all(|d| (d - days[1]).abs() <= 3)
}

/// Find three qualifying charges in three consecutive months among one merchant
/// key's `charges`. The newest months win, then the newest charges in them.
pub fn find_subscription_candidate(
    key: &str,
    charges: &[Charge],
) -> Result<Option<SubscriptionCandidate>, String> {
    let mut months: BTreeMap<Month, MonthIndex<'_>> = BTreeMap::new();
    for charge in charges {
        months
            .entry(charge.booked_on.month())
            .or_default()
            .add(cost(charge)?.cents(), charge);
    }
    for index in months.values_mut() {
        index.finish();
    }
    for (&m2, last) in months.iter().rev() {
        let (Some(middle), Some(first)) = (months.get(&m2.prev()), months.get(&m2.prev().prev()))
        else {
            continue;
        };
        for c2 in last.newest_first() {
            for c1 in middle.near(c2.1.booked_on.day(), c2.0) {
                for c0 in first.near(c2.1.booked_on.day(), c2.0) {
                    if qualifies([c0, c1, c2]) {
                        return Ok(Some(SubscriptionCandidate {
                            merchant: c2.1.merchant.clone(),
                            merchant_key: key.to_owned(),
                            amount: Money(c2.0),
                            charges: vec![c0.1.booked_on, c1.1.booked_on, c2.1.booked_on],
                        }));
                    }
                }
            }
        }
    }
    Ok(None)
}
