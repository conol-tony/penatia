//! Rule matching, merchant key normalization, and pattern derivation.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BinaryHeap, HashMap, HashSet};

use crate::dates::Day;
use crate::money::Money;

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

/// Preference of one possible pair: closest date, then lowest bank row, then
/// lowest manual row. Smaller is better, and no two pairs compare equal.
type DupWeight = (u64, DupBankKey, i64);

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
/// The pairs recorded in `current_duplicate_of` stand unless a change reaches
/// them. Only the rows in `touched_manuals` and `touched_banks` (added, edited,
/// or released by an edit) are reconsidered; a row that loses its partner to a
/// better pair is reconsidered in turn, until nothing changes. Every other pair
/// is left alone, and a bank row is never given to two manual rows.
///
/// The caller must supply every row reachable from the touched rows through
/// possible pairs, and every manual row that currently claims a supplied bank
/// row. Returns only the manual rows whose pairing changes, by ascending id.
pub fn plan_duplicate_changes(
    manuals: &[DupManual],
    banks: &[DupBank],
    excluded_pairs: &HashSet<(i64, i64)>,
    touched_manuals: &HashSet<i64>,
    touched_banks: &HashSet<DupBankKey>,
) -> Vec<DupTransition> {
    type Group<'a> = (&'a str, &'a str, Money);
    let mut manuals_by_group: HashMap<Group<'_>, BTreeMap<Day, Vec<usize>>> = HashMap::new();
    for (i, m) in manuals.iter().enumerate() {
        manuals_by_group
            .entry((&m.account, &m.merchant_key, m.amount))
            .or_default()
            .entry(m.booked_on)
            .or_default()
            .push(i);
    }
    let mut banks_by_group: HashMap<Group<'_>, BTreeMap<Day, Vec<usize>>> = HashMap::new();
    for (i, b) in banks.iter().enumerate() {
        banks_by_group
            .entry((&b.account, &b.merchant_key, b.amount))
            .or_default()
            .entry(b.booked_on)
            .or_default()
            .push(i);
    }
    let bank_index: HashMap<DupBankKey, usize> =
        banks.iter().enumerate().map(|(i, b)| (b.key, i)).collect();

    // Without its bank row an untouched pair cannot be judged, so it stays as it is.
    let unknown_partner: Vec<bool> = manuals
        .iter()
        .map(|m| {
            !touched_manuals.contains(&m.id)
                && m.current_duplicate_of
                    .is_some_and(|id| !bank_index.contains_key(&DupBankKey::Existing(id)))
        })
        .collect();

    let weight = |mi: usize, bi: usize| -> Option<DupWeight> {
        let (m, b) = (&manuals[mi], &banks[bi]);
        if unknown_partner[mi] {
            return None;
        }
        if m.account != b.account || m.amount != b.amount || m.merchant_key != b.merchant_key {
            return None;
        }
        let distance = m.booked_on.days_since(b.booked_on).unsigned_abs();
        if distance > DUPLICATE_MAX_DAYS.unsigned_abs() {
            return None;
        }
        if let DupBankKey::Existing(bank_id) = b.key
            && excluded_pairs.contains(&(m.id, bank_id))
        {
            return None;
        }
        Some((distance, b.key, m.id))
    };
    // A recorded pair that is no longer a possible one still holds its bank row
    // until the manual row itself is touched; any possible pair is better.
    let held_weight = |mi: usize, bi: usize| -> DupWeight {
        weight(mi, bi).unwrap_or((u64::MAX, banks[bi].key, manuals[mi].id))
    };
    let near = |day: Day| day.sub_days(DUPLICATE_MAX_DAYS)..=day.add_days(DUPLICATE_MAX_DAYS);
    let pairs_of_manual = |mi: usize| -> Vec<(DupWeight, usize, usize)> {
        let m = &manuals[mi];
        banks_by_group
            .get(&(m.account.as_str(), m.merchant_key.as_str(), m.amount))
            .into_iter()
            .flat_map(|days| days.range(near(m.booked_on)))
            .flat_map(|(_, rows)| rows)
            .filter_map(|&bi| weight(mi, bi).map(|w| (w, mi, bi)))
            .collect()
    };
    let pairs_of_bank = |bi: usize| -> Vec<(DupWeight, usize, usize)> {
        let b = &banks[bi];
        manuals_by_group
            .get(&(b.account.as_str(), b.merchant_key.as_str(), b.amount))
            .into_iter()
            .flat_map(|days| days.range(near(b.booked_on)))
            .flat_map(|(_, rows)| rows)
            .filter_map(|&mi| weight(mi, bi).map(|w| (w, mi, bi)))
            .collect()
    };

    let mut bank_of: Vec<Option<usize>> = vec![None; manuals.len()];
    let mut manual_of: Vec<Option<usize>> = vec![None; banks.len()];
    for (mi, m) in manuals.iter().enumerate() {
        if let Some(bank_id) = m.current_duplicate_of
            && let Some(&bi) = bank_index.get(&DupBankKey::Existing(bank_id))
            && manual_of[bi].is_none()
        {
            bank_of[mi] = Some(bi);
            manual_of[bi] = Some(mi);
        }
    }

    let mut open: BinaryHeap<Reverse<(DupWeight, usize, usize)>> = BinaryHeap::new();
    for (mi, m) in manuals.iter().enumerate() {
        if !touched_manuals.contains(&m.id) {
            continue;
        }
        if let Some(bi) = bank_of[mi] {
            if weight(mi, bi).is_none() {
                bank_of[mi] = None;
                manual_of[bi] = None;
            }
            // Released, or now at another distance: others may want this bank row.
            open.extend(pairs_of_bank(bi).into_iter().map(Reverse));
        }
        open.extend(pairs_of_manual(mi).into_iter().map(Reverse));
    }
    for (bi, b) in banks.iter().enumerate() {
        if touched_banks.contains(&b.key) {
            open.extend(pairs_of_bank(bi).into_iter().map(Reverse));
        }
    }

    // Best open pair first. A pair is made only when both rows prefer it to what
    // they have, so every step strictly improves the pairing and this ends.
    while let Some(Reverse((w, mi, bi))) = open.pop() {
        let manual_prefers = bank_of[mi].is_none_or(|held| w < held_weight(mi, held));
        let bank_prefers = manual_of[bi].is_none_or(|held| w < held_weight(held, bi));
        if !manual_prefers || !bank_prefers {
            continue;
        }
        if let Some(old_bank) = bank_of[mi].replace(bi) {
            manual_of[old_bank] = None;
            open.extend(pairs_of_bank(old_bank).into_iter().map(Reverse));
        }
        if let Some(old_manual) = manual_of[bi].replace(mi) {
            bank_of[old_manual] = None;
            open.extend(pairs_of_manual(old_manual).into_iter().map(Reverse));
        }
    }

    let mut changes: Vec<DupTransition> = manuals
        .iter()
        .enumerate()
        .filter(|&(mi, _)| !unknown_partner[mi])
        .filter_map(|(mi, m)| {
            let bank = bank_of[mi].map(|bi| banks[bi].key);
            (bank != m.current_duplicate_of.map(DupBankKey::Existing)).then_some(DupTransition {
                manual_id: m.id,
                bank,
            })
        })
        .collect();
    changes.sort_unstable();
    changes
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
