//! Pure Spending · Personal view calculations: contributing accounts, verified
//! coverage, comparisons, categories, review queue, subscriptions, and Today
//! personal/pace blocks (Contract §2.3 & §8.5).

use std::collections::{BTreeSet, HashMap};

use crate::dates::{Day, Month};
use crate::money::{Money, ratio_percent};
use crate::subscriptions::{SubscriptionFacts, compute_subscriptions};
use crate::types::{
    AccountCoverage, Attention, AttentionLevel, CategoryBreakdown, CategorySource, Coverage,
    DayBasis, DaySpan, Envelope, MoneyTrend, MonthThrough, Pace, PaceMonth, PersonalCompared,
    PersonalCoverage, PersonalResponse, PersonalReview, PersonalState, PersonalSummary, ReviewItem,
    ReviewSummary, SubscriptionDecisionKind, TodayPersonal, TodayPersonalCompared, Tx, TxFlow,
    TxOrigin,
};

/// Raw import batch row from `ledger.import_batch`.
#[derive(Clone, Debug)]
pub struct BatchRow {
    pub id: i64,
    pub account: String,
    pub period_from: Option<Day>,
    pub period_to: Option<Day>,
    pub imported_at: i64,
}

/// Raw transaction row from `ledger.transaction` (already joined with rule pattern if any).
#[derive(Clone, Debug)]
pub struct TxRow {
    pub id: i64,
    pub version: i32,
    pub account: String,
    pub booked_on: Day,
    pub amount: Money,
    pub ccy: String,
    pub description: String,
    pub merchant: String,
    pub category: Option<String>,
    pub category_by: Option<String>,
    pub rule_pattern: Option<String>,
    pub flow: String,   // stored SQL flow: 'spend' | 'income' | 'transfer' | 'work'
    pub origin: String, // 'csv' | 'manual'
    pub status: String, // 'provisional' | 'posted' | 'superseded'
    pub duplicate_of: Option<i64>,
    pub note: String,
}

impl TxRow {
    pub fn wire_flow(&self) -> TxFlow {
        match self.flow.as_str() {
            "spend" => {
                if self.amount.is_positive() {
                    TxFlow::Refund
                } else {
                    TxFlow::Spend
                }
            }
            "income" => TxFlow::Income,
            "transfer" => TxFlow::Transfer,
            "work" => TxFlow::Work,
            _ => TxFlow::Spend,
        }
    }

    pub fn is_superseded(&self) -> bool {
        self.status == "superseded"
    }

    pub fn is_counted(&self) -> bool {
        !self.is_superseded()
            && self.duplicate_of.is_none()
            && matches!(self.flow.as_str(), "spend" | "income")
    }

    pub fn is_counted_spend(&self) -> bool {
        !self.is_superseded() && self.duplicate_of.is_none() && self.flow == "spend"
    }

    pub fn to_wire(&self) -> Tx {
        let category_source = match self.category_by.as_deref() {
            Some("manual") => Some(CategorySource::Manual),
            Some("bank") => Some(CategorySource::Bank),
            Some("rule") => Some(CategorySource::Rule {
                pattern: self.rule_pattern.clone().unwrap_or_default(),
            }),
            _ => None,
        };
        let origin = if self.origin == "manual" {
            TxOrigin::Manual
        } else {
            TxOrigin::Csv
        };
        let counted = self.is_counted();
        Tx {
            id: self.id.to_string(),
            version: self.version,
            account: self.account.clone(),
            day: self.booked_on,
            merchant: self.merchant.clone(),
            description: self.description.clone(),
            amount: self.amount,
            ccy: self.ccy.clone(),
            flow: self.wire_flow(),
            category: self.category.clone(),
            category_source,
            origin,
            provisional: self.status == "provisional",
            duplicate_of: self.duplicate_of.map(|id| id.to_string()),
            counted,
            note: self.note.clone(),
        }
    }
}

/// Raw subscription decision row from `ledger.subscription_decision`.
#[derive(Clone, Debug)]
pub struct SubscriptionDecisionRow {
    pub merchant_key: String,
    pub decision: SubscriptionDecisionKind,
    pub decided_at: i64,
}

/// Facts about the whole ledger that the transactions of a few months cannot
/// give.
#[derive(Clone, Debug, Default)]
pub struct LedgerMeta {
    pub months: Vec<Month>,
    pub accounts: Vec<String>,
    pub merchants_recent: Vec<String>,
    pub review_summary: ReviewSummary,
    pub next_review_month: Option<Month>,
    pub has_two_history_months: bool,
    pub subscriptions: SubscriptionFacts,
}

/// All ledger facts needed to build Personal, TodayPersonal, Personal Pace,
/// ReviewSummary, and synthetic `dbs_csv` status.
#[derive(Clone, Debug)]
pub struct LedgerFacts {
    pub batches: Vec<BatchRow>,
    pub transactions: Vec<TxRow>,
    pub decisions: Vec<SubscriptionDecisionRow>,
    pub categories: Vec<String>,
    /// Personal budget effective for the requested month (or current month), if any.
    pub budget: Option<Money>,
    pub meta: LedgerMeta,
}

/// Determine contributing account aliases for month `m` (§2.3 Personal):
/// an alias contributes when it has a bank row in `m`, or a verified period
/// touching `m`, or a verified period ending in `m.prev()`.
pub fn contributing_accounts(batches: &[BatchRow], txs: &[TxRow], m: Month) -> BTreeSet<String> {
    let first = m.first_day();
    let last = m.last_day();
    let prev = m.prev();
    let prev_first = prev.first_day();
    let prev_last = prev.last_day();

    let mut set = BTreeSet::new();
    for tx in txs {
        if !tx.is_superseded()
            && tx.origin == "csv"
            && tx.booked_on >= first
            && tx.booked_on <= last
        {
            set.insert(tx.account.clone());
        }
    }
    for b in batches {
        if let (Some(pf), Some(pt)) = (b.period_from, b.period_to) {
            let touches_m = pf <= last && pt >= first;
            let ends_in_prev = pt >= prev_first && pt <= prev_last;
            if touches_m || ends_in_prev {
                set.insert(b.account.clone());
            }
        }
    }
    set
}

/// Verified day bitset (1-indexed day of month `1..=31`) for one account in month `m`.
fn verified_days_for_account(batches: &[BatchRow], account: &str, m: Month) -> u32 {
    let first = m.first_day();
    let last = m.last_day();
    let mut mask = 0_u32;
    for b in batches {
        if b.account != account {
            continue;
        }
        if let (Some(pf), Some(pt)) = (b.period_from, b.period_to)
            && pf <= last
            && pt >= first
        {
            let lo = pf.max(first).day();
            let hi = pt.min(last).day();
            for d in lo..=hi {
                mask |= 1_u32 << (d - 1);
            }
        }
    }
    mask
}

/// Convert a 1-indexed day mask for month `m` into merged `DaySpan`s and
/// contiguous prefix `through` starting from day 1.
fn mask_to_ranges_and_through(mask: u32, m: Month) -> (Vec<DaySpan>, Option<Day>) {
    let dim = m.days_in_month();
    let mut ranges = Vec::new();
    let mut start: Option<u8> = None;
    for d in 1..=dim {
        let on = (mask & (1_u32 << (d - 1))) != 0;
        match (on, start) {
            (true, None) => start = Some(d),
            (false, Some(s)) => {
                ranges.push(DaySpan {
                    from: Day::from_ymd(m.year, m.month, s).expect("valid"),
                    to: Day::from_ymd(m.year, m.month, d - 1).expect("valid"),
                });
                start = None;
            }
            _ => {}
        }
    }
    if let Some(s) = start {
        ranges.push(DaySpan {
            from: Day::from_ymd(m.year, m.month, s).expect("valid"),
            to: Day::from_ymd(m.year, m.month, dim).expect("valid"),
        });
    }
    let through = ranges
        .first()
        .filter(|r| r.from == m.first_day())
        .map(|r| r.to);
    (ranges, through)
}

/// Compute `PersonalCoverage` for month `m`.
pub fn compute_month_coverage(batches: &[BatchRow], txs: &[TxRow], m: Month) -> PersonalCoverage {
    let first = m.first_day();
    let last = m.last_day();
    let contribs = contributing_accounts(batches, txs, m);

    let last_row = txs
        .iter()
        .filter(|t| {
            !t.is_superseded() && t.origin == "csv" && t.booked_on >= first && t.booked_on <= last
        })
        .map(|t| t.booked_on)
        .max();

    let mut accounts = Vec::with_capacity(contribs.len());
    let mut inter_mask: Option<u32> = None;

    for acct in &contribs {
        let acct_mask = verified_days_for_account(batches, acct, m);
        let (_, acct_through) = mask_to_ranges_and_through(acct_mask, m);
        let has_bank_rows = txs.iter().any(|t| {
            !t.is_superseded()
                && t.origin == "csv"
                && t.account == *acct
                && t.booked_on >= first
                && t.booked_on <= last
        });
        let rows_only = has_bank_rows && acct_mask == 0;
        accounts.push(AccountCoverage {
            account: acct.clone(),
            through: acct_through,
            rows_only,
        });
        inter_mask = Some(match inter_mask {
            None => acct_mask,
            Some(prev) => prev & acct_mask,
        });
    }

    let (ranges, through) = match inter_mask {
        Some(mask) => mask_to_ranges_and_through(mask, m),
        None => (Vec::new(), None),
    };

    PersonalCoverage {
        ranges,
        through,
        last_row,
        accounts,
    }
}

/// Compute `coverage_after` for import preview across every month touched by
/// the period or valid rows (in ascending order).
pub fn compute_coverage_after(
    existing_batches: &[BatchRow],
    existing_txs: &[TxRow],
    account: &str,
    period: Option<(Day, Day)>,
    period_certified: bool,
    valid_row_days: &[Day],
) -> Vec<MonthThrough> {
    let mut touched = BTreeSet::new();
    if let Some((pf, pt)) = period {
        let mut cur = pf.month();
        let end = pt.month();
        while cur <= end {
            touched.insert(cur);
            cur = cur.next();
        }
    }
    for &d in valid_row_days {
        touched.insert(d.month());
    }
    if touched.is_empty() {
        return Vec::new();
    }

    // Build augmented batches & synthetic bank rows
    let mut aug_batches = existing_batches.to_vec();
    if period_certified && let Some((pf, pt)) = period {
        aug_batches.push(BatchRow {
            id: i64::MAX,
            account: account.to_owned(),
            period_from: Some(pf),
            period_to: Some(pt),
            imported_at: 0,
        });
    }
    let mut aug_txs = existing_txs.to_vec();
    for &d in valid_row_days {
        aug_txs.push(TxRow {
            id: i64::MAX,
            version: 1,
            account: account.to_owned(),
            booked_on: d,
            amount: Money(-1),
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

    touched
        .into_iter()
        .map(|m| {
            let cov = compute_month_coverage(&aug_batches, &aug_txs, m);
            MonthThrough {
                month: m,
                through: cov.through,
            }
        })
        .collect()
}

/// §2.2: whether the verified periods form one contiguous prefix of the month.
/// A later, separate period leaves a gap, so `dbs_csv` is not `current` then;
/// §2.3 Personal still uses the prefix alone.
pub fn is_verified_prefix(coverage: &PersonalCoverage) -> bool {
    coverage.through.is_some() && coverage.ranges.len() == 1
}

/// The latest verified day in `from..=to`, the end of the contiguous verified
/// coverage that includes it. `batches` and `txs` must cover those months and
/// the month before `from`.
pub fn latest_verified_day(
    batches: &[BatchRow],
    txs: &[TxRow],
    from: Month,
    to: Month,
) -> Option<Day> {
    let mut m = to;
    while m >= from {
        if let Some(range) = compute_month_coverage(batches, txs, m).ranges.last() {
            return Some(range.to);
        }
        m = m.prev();
    }
    None
}

/// Output of `compute_personal`, including Today blocks and attention items.
pub struct PersonalComputed {
    pub response: PersonalResponse,
    pub today_personal: TodayPersonal,
    pub pace: Option<Pace>,
    pub review_summary: ReviewSummary,
    pub attentions: Vec<Attention>,
}

fn checked_add_spend(acc: i64, amount: Money) -> Result<i64, String> {
    let neg = amount
        .checked_neg()
        .ok_or_else(|| "personal money overflow".to_owned())?;
    acc.checked_add(neg.cents())
        .ok_or_else(|| "personal money overflow".to_owned())
}

pub fn compute_personal(
    facts: &LedgerFacts,
    envelope: Envelope,
    today_local: Day,
    requested_month: Month,
) -> Result<PersonalComputed, String> {
    let cur_month = today_local.month();
    let first = requested_month.first_day();
    let last = requested_month.last_day();

    let meta = &facts.meta;

    // Months with live rows or touched by a verified period, and the current
    // month; newest first.
    let mut month_set: BTreeSet<Month> = meta.months.iter().copied().collect();
    month_set.insert(cur_month);
    let months: Vec<Month> = month_set.into_iter().rev().collect();

    // Known account aliases, ascending
    let account_set: BTreeSet<&String> = meta.accounts.iter().collect();
    let accounts: Vec<String> = account_set.into_iter().cloned().collect();

    // Coverage for requested month
    let coverage = compute_month_coverage(&facts.batches, &facts.transactions, requested_month);

    // Non-superseded rows in requested month, newest first then id descending
    let mut month_txs: Vec<&TxRow> = facts
        .transactions
        .iter()
        .filter(|t| !t.is_superseded() && t.booked_on >= first && t.booked_on <= last)
        .collect();
    month_txs.sort_by(|a, b| b.booked_on.cmp(&a.booked_on).then_with(|| b.id.cmp(&a.id)));

    let has_bank_rows = month_txs.iter().any(|t| t.origin == "csv");
    let has_manual_rows = month_txs.iter().any(|t| t.origin == "manual");
    let state = if coverage.through.is_some() {
        PersonalState::Covered
    } else if has_bank_rows || !coverage.ranges.is_empty() {
        PersonalState::Partial
    } else if has_manual_rows {
        PersonalState::ManualOnly
    } else {
        PersonalState::Empty
    };

    // Spend = -sum(amount) over counted flow == spend rows
    let spent: Option<Money> = if state == PersonalState::Empty {
        None
    } else {
        let mut sum = 0_i64;
        for t in month_txs.iter().filter(|t| t.is_counted_spend()) {
            sum = checked_add_spend(sum, t.amount)?;
        }
        Some(Money(sum))
    };

    let percent = match (spent, facts.budget) {
        (Some(s), Some(b)) => ratio_percent(i128::from(s.cents()), i128::from(b.cents()))?,
        _ => None,
    };

    // Comparison against previous month (§2.3 Personal)
    let prev_month = requested_month.prev();
    let prev_first = prev_month.first_day();
    let prev_last = prev_month.last_day();

    let both_contribs: BTreeSet<String> =
        contributing_accounts(&facts.batches, &facts.transactions, requested_month)
            .union(&contributing_accounts(
                &facts.batches,
                &facts.transactions,
                prev_month,
            ))
            .cloned()
            .collect();

    let combined_through = |m: Month| -> Option<Day> {
        if both_contribs.is_empty() {
            return None;
        }
        let mut mask = u32::MAX;
        for acct in &both_contribs {
            mask &= verified_days_for_account(&facts.batches, acct, m);
        }
        mask_to_ranges_and_through(mask, m).1
    };

    let (compared, compare_limit_cur, compare_limit_prev) = if requested_month > cur_month {
        (None, None, None)
    } else {
        let cur_t = combined_through(requested_month);
        let prev_t = combined_through(prev_month);
        match (cur_t, prev_t) {
            (Some(ct), Some(pt)) => {
                let eligible = if requested_month < cur_month {
                    ct == last && pt == prev_last
                } else {
                    let needed_prev_dom = ct.day().min(prev_month.days_in_month());
                    pt.day() >= needed_prev_dom
                };
                if eligible {
                    // Finding 12 / Fable 8: a fully verified past month compares whole month
                    // against whole previous month (never dropping day 31 of a longer previous month).
                    let (cur_dom, prev_dom) = if requested_month < cur_month {
                        (requested_month.days_in_month(), prev_month.days_in_month())
                    } else {
                        let cd = ct.day();
                        (cd, cd.min(prev_month.days_in_month()))
                    };
                    let mut cur_matched = 0_i64;
                    for t in month_txs
                        .iter()
                        .filter(|t| t.is_counted_spend() && t.booked_on.day() <= cur_dom)
                    {
                        cur_matched = checked_add_spend(cur_matched, t.amount)?;
                    }
                    let mut prev_matched = 0_i64;
                    for t in facts.transactions.iter().filter(|t| {
                        t.is_counted_spend()
                            && t.booked_on >= prev_first
                            && t.booked_on <= prev_last
                            && t.booked_on.day() <= prev_dom
                    }) {
                        prev_matched = checked_add_spend(prev_matched, t.amount)?;
                    }
                    (
                        Some(PersonalCompared {
                            days: cur_dom,
                            current: Money(cur_matched),
                            previous: Money(prev_matched),
                            previous_month: prev_month,
                        }),
                        Some(cur_dom),
                        Some(prev_dom),
                    )
                } else {
                    (None, None, None)
                }
            }
            _ => (None, None, None),
        }
    };

    let later: Option<Money> = match coverage.through {
        Some(th) => {
            let mut sum = 0_i64;
            for t in month_txs
                .iter()
                .filter(|t| t.is_counted_spend() && t.booked_on > th)
            {
                sum = checked_add_spend(sum, t.amount)?;
            }
            Some(Money(sum))
        }
        None => None,
    };

    // Income: verified through last day (past month) or through today (current month)
    let income_verified = coverage.through.is_some_and(|th| {
        if requested_month < cur_month {
            th >= last
        } else if requested_month == cur_month {
            th >= today_local
        } else {
            false
        }
    });
    let income_rows_exist = month_txs
        .iter()
        .any(|t| !t.is_superseded() && t.duplicate_of.is_none() && t.flow == "income");
    let mut income_sum_cents: i64 = 0;
    for t in month_txs
        .iter()
        .filter(|t| !t.is_superseded() && t.duplicate_of.is_none() && t.flow == "income")
    {
        income_sum_cents = income_sum_cents
            .checked_add(t.amount.cents())
            .ok_or_else(|| "income sum overflow".to_owned())?;
    }
    let income_recorded = income_rows_exist.then_some(Money(income_sum_cents));
    let income = income_verified.then_some(Money(income_sum_cents));
    let after_spending = match (income, spent) {
        (Some(inc), Some(sp)) => Some(
            inc.checked_sub(sp)
                .ok_or_else(|| "after_spending overflow".to_owned())?,
        ),
        _ => None,
    };

    // Review queue
    let review_summary = meta.review_summary.clone();
    let tx_by_id: HashMap<i64, &TxRow> = facts.transactions.iter().map(|t| (t.id, t)).collect();
    let mut review_items = Vec::new();
    for tx in &month_txs {
        if let Some(orig_id) = tx.duplicate_of {
            if let Some(orig) = tx_by_id.get(&orig_id) {
                review_items.push(ReviewItem::Duplicate {
                    tx: tx.to_wire(),
                    original: orig.to_wire(),
                });
            }
        } else if tx.flow == "spend" && tx.category.is_none() {
            review_items.push(ReviewItem::Uncategorised { tx: tx.to_wire() });
        }
    }
    let review = PersonalReview {
        total_all_months: review_summary.total,
        in_month: review_items.len() as i64,
        next_month: meta.next_review_month,
        items: review_items,
    };

    // Categories breakdown
    let mut cat_names: Vec<String> = facts.categories.clone();
    cat_names.push("Uncategorised".to_owned());

    let mut categories = Vec::new();
    for cname in &cat_names {
        let match_cat = |t: &&TxRow| {
            t.is_counted_spend()
                && t.category.as_deref().unwrap_or("Uncategorised") == cname.as_str()
        };
        let has_rows = month_txs.iter().any(&match_cat);
        let mut cat_spent: i64 = 0;
        for t in month_txs.iter().filter(|t| match_cat(t)) {
            cat_spent = checked_add_spend(cat_spent, t.amount)?;
        }
        let (prev_val, matched_val) = match (compare_limit_cur, compare_limit_prev) {
            (Some(cd), Some(pd)) => {
                let mut m_sum: i64 = 0;
                for t in month_txs
                    .iter()
                    .filter(|t| match_cat(t) && t.booked_on.day() <= cd)
                {
                    m_sum = checked_add_spend(m_sum, t.amount)?;
                }
                let mut p_sum: i64 = 0;
                for t in facts.transactions.iter().filter(|t| {
                    match_cat(t)
                        && t.booked_on >= prev_first
                        && t.booked_on <= prev_last
                        && t.booked_on.day() <= pd
                }) {
                    p_sum = checked_add_spend(p_sum, t.amount)?;
                }
                (Some(Money(p_sum)), Some(Money(m_sum)))
            }
            _ => (None, None),
        };
        if cat_spent == 0 && prev_val.map_or(0, Money::cents) == 0 && !has_rows {
            continue;
        }
        categories.push(CategoryBreakdown {
            name: cname.clone(),
            spent: Money(cat_spent),
            previous: prev_val,
            matched: matched_val,
            refund: cat_spent < 0,
        });
    }
    categories.sort_by(|a, b| b.spent.cmp(&a.spent).then_with(|| a.name.cmp(&b.name)));

    // Subscriptions
    let subscriptions = compute_subscriptions(
        &meta.subscriptions,
        &facts.decisions,
        meta.has_two_history_months,
        None,
    )?;

    // Daily spend trend for TodayPersonal (§2.3: null = day outside verified coverage with no manual row)
    let daily_end = if requested_month == cur_month {
        today_local
    } else {
        last
    };
    let mut verified_day_set = BTreeSet::new();
    for r in &coverage.ranges {
        for d in Day::range_inclusive(r.from, r.to) {
            verified_day_set.insert(d);
        }
    }
    let daily_days = Day::range_inclusive(first, daily_end);
    let mut daily_values = Vec::with_capacity(daily_days.len());
    for &d in &daily_days {
        let has_manual = month_txs
            .iter()
            .any(|t| t.origin == "manual" && t.booked_on == d);
        if verified_day_set.contains(&d) || has_manual {
            let mut s: i64 = 0;
            for t in month_txs
                .iter()
                .filter(|t| t.is_counted_spend() && t.booked_on == d)
            {
                s = checked_add_spend(s, t.amount)?;
            }
            daily_values.push(Some(Money(s)));
        } else {
            daily_values.push(None);
        }
    }

    let today_personal = TodayPersonal {
        ccy: "SGD".to_owned(),
        month: requested_month,
        state,
        spent,
        budget: facts.budget,
        percent,
        through: coverage.through,
        compared: compared.as_ref().map(|c| TodayPersonalCompared {
            days: c.days,
            current: c.current,
            previous: c.previous,
        }),
        later,
        daily: MoneyTrend {
            from: first,
            values: daily_values,
        },
    };

    // Personal pace (only when both months are covered and comparable)
    let pace = match compared.as_ref() {
        Some(cmp) => {
            let limit = cmp.days;
            let mut cur_cum = vec![None; 31];
            let mut run = 0_i64;
            for dom in 1..=limit {
                let mut s = 0_i64;
                for t in month_txs
                    .iter()
                    .filter(|t| t.is_counted_spend() && t.booked_on.day() == dom)
                {
                    s = checked_add_spend(s, t.amount)?;
                }
                run = run
                    .checked_add(s)
                    .ok_or_else(|| "personal pace overflow".to_owned())?;
                cur_cum[usize::from(dom - 1)] = Some(Money(run));
            }

            let prev_dim = prev_month.days_in_month();
            let prev_verified_limit = combined_through(prev_month)
                .map(|d| d.day())
                .unwrap_or(0)
                .min(prev_dim);
            let mut prev_cum = vec![None; 31];
            let mut prun = 0_i64;
            for dom in 1..=prev_verified_limit {
                let mut s = 0_i64;
                for t in facts.transactions.iter().filter(|t| {
                    t.is_counted_spend()
                        && t.booked_on >= prev_first
                        && t.booked_on <= prev_last
                        && t.booked_on.day() == dom
                }) {
                    s = checked_add_spend(s, t.amount)?;
                }
                prun = prun
                    .checked_add(s)
                    .ok_or_else(|| "personal pace overflow".to_owned())?;
                prev_cum[usize::from(dom - 1)] = Some(Money(prun));
            }

            let delta = Some(
                cmp.current
                    .checked_sub(cmp.previous)
                    .ok_or_else(|| "personal pace delta overflow".to_owned())?,
            );
            let later_excluded = later.is_some_and(|l| !l.is_zero());

            Some(Pace {
                ccy: "SGD".to_owned(),
                basis: DayBasis::Local,
                limit,
                current: PaceMonth {
                    month: requested_month,
                    cumulative: cur_cum,
                },
                previous: PaceMonth {
                    month: prev_month,
                    cumulative: prev_cum,
                },
                delta,
                coverage: Coverage::default(),
                later_excluded,
            })
        }
        None => None,
    };

    // Attention items from personal budget and review queue
    let mut attentions = Vec::new();
    if let (Some(sp), Some(bud), Some(pct)) = (spent, facts.budget, percent)
        && bud.is_positive()
        && i128::from(sp.cents()) * 5 >= i128::from(bud.cents()) * 4
    {
        let level = if sp >= bud {
            AttentionLevel::Crit
        } else {
            AttentionLevel::Warn
        };
        attentions.push(Attention::PersonalBudget {
            key: "personal_budget".to_owned(),
            level,
            percent: pct,
            spent: sp,
            budget: bud,
            ccy: "SGD".to_owned(),
            month: requested_month,
        });
    }
    if review_summary.total > 0 {
        attentions.push(Attention::Review {
            key: "review".to_owned(),
            level: AttentionLevel::Info,
            total: review_summary.total,
            uncategorised: review_summary.uncategorised,
            duplicates: review_summary.duplicates,
            month: review_summary.first_month.unwrap_or(requested_month),
        });
    }

    let transactions: Vec<Tx> = month_txs.into_iter().map(TxRow::to_wire).collect();

    let response = PersonalResponse {
        envelope,
        months,
        month: requested_month,
        ccy: "SGD".to_owned(),
        state,
        coverage,
        summary: PersonalSummary {
            spent,
            budget: facts.budget,
            percent,
            compared,
            later,
            income,
            after_spending,
            income_recorded,
        },
        review,
        categories,
        subscriptions,
        category_options: facts.categories.clone(),
        merchants_recent: meta.merchants_recent.clone(),
        accounts,
        transactions,
    };

    Ok(PersonalComputed {
        response,
        today_personal,
        pace,
        review_summary,
        attentions,
    })
}
