//! Rule matching, merchant key normalization, and pattern derivation.

use std::collections::{HashMap, HashSet};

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

/// Deterministic 1-to-1 closest-match duplicate planner shared by CSV preview,
/// CSV commit, manual creation, and manual edit (Contract §2.3, Finding 2, Fable 3 & 4).
///
/// Matches any provisional manual row with any posted bank row (regardless of
/// `flow`) sharing `(account, merchant_key, signed amount)` within ±2 days that
/// is not excluded by `excluded_pairs` (`ledger.duplicate_pair` with `both`).
/// Ties break by `(day_distance ASC, bank_key ASC, manual_id ASC)`.
///
/// Returns `manual_id -> Option<DupBankKey>` for every manual row in `manuals`.
pub fn plan_duplicates(
    manuals: &[DupManual],
    banks: &[DupBank],
    excluded_pairs: &HashSet<(i64, i64)>,
) -> HashMap<i64, Option<DupBankKey>> {
    let mut candidates: Vec<(u64, DupBankKey, i64)> = Vec::new();
    for m in manuals {
        for b in banks {
            if m.account != b.account || m.amount != b.amount || m.merchant_key != b.merchant_key {
                continue;
            }
            let dist = m.booked_on.days_since(b.booked_on).unsigned_abs();
            if dist > 2 {
                continue;
            }
            if let DupBankKey::Existing(bid) = b.key
                && excluded_pairs.contains(&(m.id, bid))
            {
                continue;
            }
            candidates.push((dist, b.key, m.id));
        }
    }
    candidates.sort_unstable();

    let mut used_manuals: HashSet<i64> = HashSet::new();
    let mut used_banks: HashSet<DupBankKey> = HashSet::new();
    let mut result: HashMap<i64, Option<DupBankKey>> =
        manuals.iter().map(|m| (m.id, None)).collect();

    for (_, bkey, mid) in candidates {
        if used_manuals.contains(&mid) || used_banks.contains(&bkey) {
            continue;
        }
        used_manuals.insert(mid);
        used_banks.insert(bkey);
        result.insert(mid, Some(bkey));
    }
    result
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
