//! Rule matching, merchant key normalization, and pattern derivation.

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
