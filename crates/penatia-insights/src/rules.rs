//! Rule matching, merchant key normalization, and pattern derivation.

use std::collections::{BTreeSet, HashMap, HashSet};

use crate::dates::Day;
use crate::money::Money;
use crate::pairing::{BANK, MANUAL, PairRow, Pairing};

/// Validate an account alias (Contract §2.3 Ledger writes):
/// 1..=40 ASCII lowercase letters, digits, or `-`, starting with `[a-z0-9]`.
pub fn validate_account_alias(alias: &str) -> bool {
    if alias.is_empty() || alias.len() > 40 {
        return false;
    }
    let bytes = alias.as_bytes();
    if !(bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit()) {
        return false;
    }
    bytes
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
}

/// Candidate provisional manual transaction for duplicate pairing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DupManual {
    pub id: i64,
    pub account: String,
    pub booked_on: Day,
    pub amount: Money,
    pub merchant_key: String,
    pub current_duplicate_of: Option<i64>,
}

/// Candidate posted bank transaction key for deterministic duplicate pairing.
///
/// `Existing(id)` always sorts before `PendingLine(line)`, and within each
/// variant numeric order is preserved. Because CSV import inserts valid new
/// rows in ascending file line order, `PendingLine(line)` preserves exact
/// lowest-ID tie-breaking between preview and commit (Finding 2 / Fable 3).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum DupBankKey {
    Existing(i64),
    PendingLine(usize),
}

/// Candidate posted bank transaction for duplicate pairing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DupBank {
    pub key: DupBankKey,
    pub account: String,
    pub booked_on: Day,
    pub amount: Money,
    pub merchant_key: String,
}

/// One pairing change decided by [`plan_duplicate_changes`]: manual row
/// `manual_id` becomes a pending duplicate of `bank`, or of nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct DupTransition {
    pub manual_id: i64,
    pub bank: Option<DupBankKey>,
}

/// Maximum distance in days between the two rows of a pair (Contract §2.3).
pub const DUPLICATE_MAX_DAYS: i64 = 2;

/// Duplicate planner shared by CSV preview, CSV commit, manual creation, and
/// manual edit (Contract §2.3).
///
/// A provisional manual row and a posted bank row can pair when they share
/// `(account, merchant_key, signed amount)`, are at most
/// [`DUPLICATE_MAX_DAYS`] apart, and are not in `excluded_pairs`
/// (`ledger.duplicate_pair`, resolved as `both`). The rows' flows are ignored.
///
/// A pair recorded in `current_duplicate_of` stands until its manual row is in
/// `touched_manuals`: no added row and no other pair can part it, however much
/// closer. An earlier report counts the two rows as one, and must go on doing so.
/// Among the other rows, those in `touched_manuals` and `touched_banks` (added,
/// edited, or released by an edit) are reconsidered, and a row that loses its
/// partner to a better pair in turn, until nothing changes. A bank row is never
/// given to two manual rows.
///
/// The best pair is the closest in days, then the lowest bank row, then the
/// lowest manual row.
///
/// The caller must supply the rows within [`DUPLICATE_MAX_DAYS`] of every row in
/// [`DupPlan::reached`], and the partner of every supplied row. Returns only the
/// manual rows whose pairing changes, by ascending id.
pub fn plan_duplicate_changes(
    manuals: &[DupManual],
    banks: &[DupBank],
    excluded_pairs: &HashSet<(i64, i64)>,
    touched_manuals: &HashSet<i64>,
    touched_banks: &HashSet<DupBankKey>,
) -> Vec<DupTransition> {
    plan_duplicates(
        manuals,
        banks,
        excluded_pairs,
        touched_manuals,
        touched_banks,
    )
    .changes
}

/// The result of [`plan_duplicates`].
#[derive(Debug, Default)]
pub struct DupPlan {
    pub changes: Vec<DupTransition>,
    /// Amount in cents and day of every row that was reconsidered. The plan holds
    /// only if all rows near these were supplied.
    pub reached: BTreeSet<(i64, Day)>,
}

/// [`plan_duplicate_changes`], and which rows the answer depends on.
pub fn plan_duplicates(
    manuals: &[DupManual],
    banks: &[DupBank],
    excluded_pairs: &HashSet<(i64, i64)>,
    touched_manuals: &HashSet<i64>,
    touched_banks: &HashSet<DupBankKey>,
) -> DupPlan {
    type Group<'a> = (&'a str, &'a str, Money);
    let mut groups: HashMap<Group<'_>, (Vec<&DupManual>, Vec<&DupBank>)> = HashMap::new();
    for m in manuals {
        let group = groups.entry((&m.account, &m.merchant_key, m.amount));
        group.or_default().0.push(m);
    }
    for b in banks {
        let group = groups.entry((&b.account, &b.merchant_key, b.amount));
        group.or_default().1.push(b);
    }
    // An untouched pair keeps both its rows. A pair whose rows no longer share a
    // group was broken by an edit: its bank row is free for others.
    let group_of_bank: HashMap<DupBankKey, (&str, &str, Money)> = banks
        .iter()
        .map(|b| {
            (
                b.key,
                (b.account.as_str(), b.merchant_key.as_str(), b.amount),
            )
        })
        .collect();
    let mut freed_banks: HashSet<DupBankKey> = HashSet::new();
    let mut frozen_banks: HashSet<DupBankKey> = HashSet::new();
    for m in manuals {
        let Some(key) = m.current_duplicate_of.map(DupBankKey::Existing) else {
            continue;
        };
        let group = (m.account.as_str(), m.merchant_key.as_str(), m.amount);
        if !touched_manuals.contains(&m.id) {
            frozen_banks.insert(key);
        } else if group_of_bank.get(&key).is_some_and(|g| *g != group) {
            freed_banks.insert(key);
        }
    }
    let mut excluded_by_manual: HashMap<i64, Vec<i64>> = HashMap::new();
    for &(manual_id, bank_id) in excluded_pairs {
        excluded_by_manual
            .entry(manual_id)
            .or_default()
            .push(bank_id);
    }

    let mut plan = DupPlan::default();
    for ((_, _, amount), (mut manuals, mut banks)) in groups {
        manuals.sort_by_key(|m| m.id);
        banks.sort_by_key(|b| b.key);
        let bank_rank: HashMap<DupBankKey, usize> =
            banks.iter().enumerate().map(|(i, b)| (b.key, i)).collect();

        let mut excluded_manuals = vec![HashSet::new(); banks.len()];
        let mut manual_of: Vec<Option<usize>> = vec![None; banks.len()];
        let mut manual_rows = Vec::with_capacity(manuals.len());
        for (rank, m) in manuals.iter().enumerate() {
            let mut excluded = HashSet::new();
            for bank_id in excluded_by_manual.get(&m.id).into_iter().flatten() {
                if let Some(&bank) = bank_rank.get(&DupBankKey::Existing(*bank_id)) {
                    excluded.insert(bank);
                    excluded_manuals[bank].insert(rank);
                }
            }
            let recorded = m.current_duplicate_of.map(DupBankKey::Existing);
            let held = recorded
                .and_then(|key| bank_rank.get(&key).copied())
                .filter(|&bank| manual_of[bank].is_none());
            if let Some(bank) = held {
                manual_of[bank] = Some(rank);
            }
            manual_rows.push(PairRow {
                day: m.booked_on,
                held,
                excluded,
                closed: recorded.is_some() && !touched_manuals.contains(&m.id),
            });
        }
        let closed: Vec<bool> = manual_rows.iter().map(|r| r.closed).collect();
        let bank_rows = banks
            .iter()
            .zip(excluded_manuals)
            .zip(manual_of)
            .map(|((b, excluded), held)| PairRow {
                day: b.booked_on,
                held,
                excluded,
                closed: frozen_banks.contains(&b.key),
            })
            .collect();
        let mut pairing = Pairing::new(manual_rows, bank_rows, DUPLICATE_MAX_DAYS.unsigned_abs());

        for (rank, m) in manuals.iter().enumerate() {
            if !touched_manuals.contains(&m.id) {
                continue;
            }
            // Released, or now at another distance: others may want its bank row.
            if let Some(bank) = pairing.held(MANUAL, rank) {
                if !pairing.is_possible(MANUAL, rank, bank) {
                    pairing.release(MANUAL, rank);
                }
                pairing.open(BANK, bank);
            }
            pairing.open(MANUAL, rank);
        }
        for (rank, b) in banks.iter().enumerate() {
            if touched_banks.contains(&b.key) || freed_banks.contains(&b.key) {
                pairing.open(BANK, rank);
            }
        }
        pairing.settle();

        let reached = pairing.reached().iter().map(|day| (amount.cents(), *day));
        plan.reached.extend(reached);
        for (rank, m) in manuals.iter().enumerate() {
            let bank = pairing.held(MANUAL, rank).map(|b| banks[b].key);
            if !closed[rank] && bank != m.current_duplicate_of.map(DupBankKey::Existing) {
                plan.changes.push(DupTransition {
                    manual_id: m.id,
                    bank,
                });
            }
        }
    }
    plan.changes.sort_unstable();
    plan
}

/// `merchant_key` = the merchant upper-cased with runs of whitespace collapsed
/// to one space (Contract §2.3 Personal).
pub fn merchant_key(merchant: &str) -> String {
    merchant
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_uppercase()
}

/// Normalize text for CSV fingerprints: trim, collapse whitespace runs to one
/// space, and lower-case (Contract §2.3 Ledger writes).
pub fn normalize_for_fingerprint(text: &str) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

/// Derive a rule pattern from a merchant name (Contract §2.3 Ledger writes):
/// "The pattern is the merchant with a trailing number (and the space before it)
/// removed; if nothing remains, the whole merchant."
pub fn pattern_from_merchant(merchant: &str) -> String {
    let trimmed = merchant.trim();
    if let Some((prefix, last)) = trimmed.rsplit_once(' ')
        && !last.is_empty()
        && last.bytes().all(|b| b.is_ascii_digit())
    {
        let cleaned = prefix.trim_end();
        if !cleaned.is_empty() {
            return cleaned.to_owned();
        }
    }
    trimmed.to_owned()
}

/// The runs of `length` characters in `upper`, each packed into a number of its own.
fn runs(upper: &[char], length: usize) -> impl Iterator<Item = i64> + '_ {
    // A character takes at most 21 bits, so three of them fit.
    upper.windows(length).map(|run| {
        run.iter()
            .fold(0, |packed, c| (packed << 21) | i64::from(u32::from(*c)))
    })
}

/// Every one, two and three characters in a row of the upper-cased merchant,
/// ascending. A merchant contains a pattern only if it has all of its
/// [`pattern_grams`], so an index on these finds the few merchants to look at.
pub fn merchant_grams(merchant: &str) -> Vec<i64> {
    let upper: Vec<char> = merchant.to_uppercase().chars().collect();
    let grams: BTreeSet<i64> = (1..=3).flat_map(|length| runs(&upper, length)).collect();
    grams.into_iter().collect()
}

/// The longest grams of an upper-cased pattern: three characters, or all it has.
pub fn pattern_grams(pattern_key: &str) -> Vec<i64> {
    let upper: Vec<char> = pattern_key.chars().collect();
    let Some(length) = (1..=3).rev().find(|length| *length <= upper.len()) else {
        return Vec::new();
    };
    let grams: BTreeSet<i64> = runs(&upper, length).collect();
    grams.into_iter().collect()
}

/// A ledger rule stored in `ledger.rule`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoredRule {
    pub id: i64,
    pub priority: i32,
    pub match_type: RuleMatchType,
    pub pattern: String,
    pub pattern_key: String,
    pub category: Option<String>,
    pub flow: Option<String>,
    pub enabled: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RuleMatchType {
    Contains,
    Exact,
}

impl RuleMatchType {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Contains => "contains",
            Self::Exact => "exact",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "contains" => Some(Self::Contains),
            "exact" => Some(Self::Exact),
            _ => None,
        }
    }
}

impl StoredRule {
    pub fn matches_merchant(&self, merchant: &str) -> bool {
        if !self.enabled {
            return false;
        }
        let m_upper = merchant.to_uppercase();
        match self.match_type {
            RuleMatchType::Contains => m_upper.contains(&self.pattern_key),
            RuleMatchType::Exact => m_upper == self.pattern_key,
        }
    }
}

/// Find the highest-precedence (lowest `priority`, tie-break lowest `id`)
/// enabled rule that matches `merchant`.
pub fn find_matching_rule<'a>(rules: &'a [StoredRule], merchant: &str) -> Option<&'a StoredRule> {
    rules
        .iter()
        .filter(|r| r.matches_merchant(merchant))
        .min_by_key(|r| (r.priority, r.id))
}
