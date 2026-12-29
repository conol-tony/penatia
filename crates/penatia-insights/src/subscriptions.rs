//! Subscription detection (Contract §2.3 Personal).
//!
//! Works on compact per-merchant evidence, so a caller can judge the whole
//! history up to the viewed month without loading every transaction.

use std::collections::{BTreeMap, HashMap};

use crate::dates::{Day, Month};
use crate::money::Money;
use crate::personal::SubscriptionDecisionRow;
use crate::types::{
    SubscriptionCandidate, SubscriptionDecided, SubscriptionDecisionKind, SubscriptionItem,
    SubscriptionsBlock, SubscriptionsState,
};

pub const SUBSCRIPTIONS_CATEGORY: &str = "Subscriptions";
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
    /// Whether it charged in two consecutive months.
    pub consecutive: bool,
}

impl SubscriptionHistory {
    /// Whether the newest charge is in the category "Subscriptions". Such a
    /// merchant is never offered as a candidate.
    pub fn is_subscription_category(&self) -> bool {
        self.latest.category.as_deref() == Some(SUBSCRIPTIONS_CATEGORY)
    }
}

/// Evidence for the `subscriptions` block, histories ascending by key. Only the
/// merchants that may be listed, and the last one decided, need a history.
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
            None => history.is_subscription_category() && history.consecutive,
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

/// The charges of one day of month in one month, ascending by amount. Of equal
/// charges only the newest is kept: they qualify alike.
type DayCharges<'a> = Vec<(i64, &'a Charge)>;

/// One calendar month's charges by day of month.
type MonthCharges<'a> = BTreeMap<u8, DayCharges<'a>>;

fn index_month<'a>(charges: &[&'a Charge]) -> Result<MonthCharges<'a>, String> {
    let mut by_day = MonthCharges::new();
    for &charge in charges {
        by_day
            .entry(charge.booked_on.day())
            .or_default()
            .push((cost(charge)?.cents(), charge));
    }
    for list in by_day.values_mut() {
        list.sort_by_key(|(cents, c)| (*cents, std::cmp::Reverse(c.id)));
        list.dedup_by_key(|(cents, _)| *cents);
    }
    Ok(by_day)
}

fn newest_first<'a>(list: &[(i64, &'a Charge)]) -> DayCharges<'a> {
    let mut all = list.to_vec();
    all.sort_by_key(|(_, c)| std::cmp::Reverse(c.id));
    all
}

/// Whether `other` is within 10 % of the median `median`.
fn within(median: i64, other: i64) -> bool {
    (i128::from(median) - i128::from(other)).abs() * 10 <= i128::from(median)
}

/// The amounts that are neither `below` nor `above`, in an ascending list.
fn slice<'l, 'a>(
    list: &'l [(i64, &'a Charge)],
    below: impl Fn(i64) -> bool,
    above: impl Fn(i64) -> bool,
) -> &'l [(i64, &'a Charge)] {
    let from = list.partition_point(|(a, _)| below(*a));
    let to = list.partition_point(|(a, _)| !above(*a));
    list.get(from..to).unwrap_or_default()
}

/// The amounts within 10 % of `median`: from it up, or from it down.
fn beside<'l, 'a>(list: &'l [(i64, &'a Charge)], median: i64, up: bool) -> &'l [(i64, &'a Charge)] {
    if up {
        slice(list, |a| a < median, |a| a > median && !within(median, a))
    } else {
        slice(list, |a| a < median && !within(median, a), |a| a > median)
    }
}

/// The amounts that qualify together with both `x` and `y`: a contiguous range,
/// whether the third amount is the smallest, the median or the largest.
fn completing<'l, 'a>(list: &'l [(i64, &'a Charge)], x: i64, y: i64) -> &'l [(i64, &'a Charge)] {
    let (low, high) = (x.min(y), x.max(y));
    let below = |a: i64| {
        if a <= low {
            !(within(low, high) && within(low, a))
        } else {
            a < high && !within(a, high)
        }
    };
    let above = |a: i64| {
        if a >= high {
            !(within(high, low) && within(high, a))
        } else {
            a > low && !within(a, low)
        }
    };
    slice(list, below, above)
}

/// For every charge of one list taken as the median, whether another list has a
/// charge beside it, as running counts: `[below, above]`.
struct Beside([Vec<usize>; 2]);

impl Beside {
    fn new(medians: &[(i64, &Charge)], others: &[(i64, &Charge)]) -> Self {
        Self([false, true].map(|up| {
            let mut counts = vec![0];
            let mut count = 0;
            for (median, _) in medians {
                count += usize::from(!beside(others, *median, up).is_empty());
                counts.push(count);
            }
            counts
        }))
    }

    /// Whether `x` lies on one side of some median, and the other list on its
    /// other side.
    fn completes(&self, medians: &[(i64, &Charge)], x: i64) -> bool {
        let any =
            |from: usize, to: usize, up: usize| from < to && self.0[up][to] > self.0[up][from];
        let from = medians.partition_point(|(m, _)| *m < x && !within(*m, x));
        let at = medians.partition_point(|(m, _)| *m < x);
        let past = medians.partition_point(|(m, _)| *m <= x);
        let to = medians.partition_point(|(m, _)| *m <= x || within(*m, x));
        any(from, past, 0) || any(at, to, 1)
    }
}

/// Whether three days of month are within 3 days of their median.
fn days_qualify(mut days: [u8; 3]) -> bool {
    days.sort_unstable();
    days[1] - days[0] <= 3 && days[2] - days[1] <= 3
}

/// The three charges of a qualifying run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SubscriptionRun {
    /// As the newest charge spells it.
    pub merchant: String,
    /// Positive amount of the newest charge.
    pub amount: Money,
    /// Oldest first.
    pub charges: [Day; 3],
}

impl SubscriptionRun {
    pub fn into_candidate(self, key: &str) -> SubscriptionCandidate {
        SubscriptionCandidate {
            merchant: self.merchant,
            merchant_key: key.to_owned(),
            amount: self.amount,
            charges: self.charges.to_vec(),
        }
    }
}

/// Find three charges, one in each of three consecutive months, of the same
/// amount (within 10 % of their median) on the same day of month (± 3 days).
/// The newest charge of the last month wins, then of the middle, then of the
/// first. The work is `n log n` in the number of charges.
pub fn find_subscription_run(
    first: &[&Charge],
    middle: &[&Charge],
    last: &[&Charge],
) -> Result<Option<SubscriptionRun>, String> {
    let (first, middle, last) = (
        index_month(first)?,
        index_month(middle)?,
        index_month(last)?,
    );
    let mut links: HashMap<(u8, u8), [Beside; 2]> = HashMap::new();
    for (&d2, newest) in last.iter().rev() {
        let near = d2.saturating_sub(PAIR_DAY_SPREAD)..=d2.saturating_add(PAIR_DAY_SPREAD);
        let mut pairs = Vec::new();
        for (&d1, mid) in middle.range(near.clone()).rev() {
            for (&d0, old) in first.range(near.clone()).rev() {
                if days_qualify([d0, d1, d2]) {
                    links
                        .entry((d1, d0))
                        .or_insert_with(|| [Beside::new(mid, old), Beside::new(old, mid)]);
                    pairs.push((d1, mid, d0, old));
                }
            }
        }
        // First decide whether a charge takes part at all. Only the newest that
        // does is then tried with each charge of the middle month.
        let takes_part = |x: i64| {
            pairs.iter().any(|(d1, mid, d0, old)| {
                let has = |list: &[(i64, &Charge)], up| !beside(list, x, up).is_empty();
                (has(mid, false) && has(old, true))
                    || (has(mid, true) && has(old, false))
                    || links.get(&(*d1, *d0)).is_some_and(|[by_mid, by_old]| {
                        by_mid.completes(mid, x) || by_old.completes(old, x)
                    })
            })
        };
        let Some((x, c2)) = newest_first(newest)
            .into_iter()
            .find(|(x, _)| takes_part(*x))
        else {
            continue;
        };
        for (&d1, mid) in middle.range(near).rev() {
            for (y, c1) in newest_first(mid) {
                for (_, _, _, old) in pairs.iter().filter(|p| p.0 == d1) {
                    let fits = completing(old, x, y).iter().max_by_key(|(_, c)| c.id);
                    if let Some((_, c0)) = fits {
                        return Ok(Some(SubscriptionRun {
                            merchant: c2.merchant.clone(),
                            amount: Money(x),
                            charges: [c0.booked_on, c1.booked_on, c2.booked_on],
                        }));
                    }
                }
            }
        }
    }
    Ok(None)
}

/// The newest qualifying run among one merchant key's `charges`.
pub fn find_subscription_candidate(
    key: &str,
    charges: &[Charge],
) -> Result<Option<SubscriptionCandidate>, String> {
    let mut months: BTreeMap<Month, Vec<&Charge>> = BTreeMap::new();
    for charge in charges {
        let month = months.entry(charge.booked_on.month()).or_default();
        month.push(charge);
    }
    for (m, last) in months.iter().rev() {
        let (Some(middle), Some(first)) = (months.get(&m.prev()), months.get(&m.prev().prev()))
        else {
            continue;
        };
        if let Some(run) = find_subscription_run(first, middle, last)? {
            return Ok(Some(run.into_candidate(key)));
        }
    }
    Ok(None)
}
