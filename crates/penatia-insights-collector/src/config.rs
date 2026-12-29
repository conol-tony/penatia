//! Configuration file (`insights.toml`) parser, validator, and `check-config` preview.
//!
//! Enforces `deny_unknown_fields`, rejects literal secrets without echoing the file,
//! and validates bill version sets using the shared schedule rule (§3.3, §6.2).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use time::{Date, OffsetDateTime};

use crate::clock::{format_date, local_date, parse_date, parse_utc_offset_minutes};
use crate::links::is_valid_github_repo_id;
use crate::money::Decimal;
use crate::redact::looks_like_secret_token;
use crate::schedule::{
    BillInterval, BillVersionSpec, preview_next_due_dates, validate_version_set,
};
use crate::secrets::{read_aws_credentials_file, read_token_file};
use crate::types::{DayBasis, SourceId};

/// Raw TOML configuration schema for `insights.toml`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InsightsConfig {
    /// Fixed local UTC offset, e.g. `"+08:00"`. Defaults to `"+08:00"`.
    #[serde(default = "default_utc_offset")]
    pub local_utc_offset: String,

    #[serde(default)]
    pub github: GitHubConfig,

    #[serde(default)]
    pub anthropic: TokenSourceConfig,

    #[serde(default)]
    pub openai: TokenSourceConfig,

    #[serde(default)]
    pub openrouter: TokenSourceConfig,

    #[serde(default)]
    pub aws: AwsConfig,

    #[serde(default)]
    pub fixed: ToggleSourceConfig,

    #[serde(default)]
    pub fx: ToggleSourceConfig,

    #[serde(default)]
    pub yahoo: ToggleSourceConfig,

    #[serde(default)]
    pub coingecko: TokenSourceConfig,

    /// Days the owner does not expect from a provider any more.
    #[serde(default, rename = "accepted_gap")]
    pub accepted_gaps: Vec<AcceptedGapConfig>,

    #[serde(default, rename = "budget")]
    pub budgets: Vec<BudgetConfig>,

    #[serde(default, rename = "bill")]
    pub bills: Vec<BillConfig>,

    #[serde(default, rename = "account")]
    pub accounts: Vec<AccountConfig>,

    #[serde(default, rename = "holding")]
    pub holdings: Vec<HoldingConfig>,

    #[serde(default, rename = "position")]
    pub positions: Vec<PositionConfig>,
}

fn default_utc_offset() -> String {
    "+08:00".to_owned()
}

fn default_aws_region() -> String {
    "us-east-1".to_owned()
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GitHubConfig {
    #[serde(default)]
    pub enabled: bool,
    /// GitHub login whose reviews are counted.
    #[serde(default)]
    pub actor: Option<String>,
    /// One entry per owner (user or org), each with its own fine-grained token file.
    #[serde(default, rename = "owner")]
    pub owners: Vec<GitHubOwnerConfig>,
    /// Up to 5 pinned repositories (`owner/name`), assigned colour slots 1..=5 in order.
    #[serde(default)]
    pub pinned_repos: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GitHubOwnerConfig {
    pub login: String,
    pub token_file: String,
    #[serde(default)]
    pub repos: Vec<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TokenSourceConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub token_file: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AwsConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub credentials_file: Option<String>,
    #[serde(default = "default_aws_region")]
    pub region: String,
}

impl Default for AwsConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            credentials_file: None,
            region: default_aws_region(),
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToggleSourceConfig {
    #[serde(default)]
    pub enabled: bool,
}

/// Longest `activity.source.note` that `sync-config` writes.
pub const MAX_SOURCE_NOTE_CHARS: usize = 200;

/// Past days that a provider never answers. They are not collected or reported as an open gap any
/// more; their coverage stays as it is, so totals still name them.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AcceptedGapConfig {
    pub source: String,
    pub from: String,
    pub to: String,
}

impl AcceptedGapConfig {
    fn parse(&self) -> Result<(SourceId, Date, Date), String> {
        let source = SourceId::parse(&self.source)
            .map_err(|_| "accepted_gap.source is not a known source".to_owned())?;
        let day = |key: &str, text: &str| {
            parse_date(text).map_err(|_| format!("accepted_gap.{key} is not a date (YYYY-MM-DD)"))
        };
        let (from, to) = (day("from", &self.from)?, day("to", &self.to)?);
        if source == SourceId::Fixed {
            return Err("accepted_gap.source must be a provider, not 'fixed'".to_owned());
        }
        if from > to {
            return Err("accepted_gap.from must be on or before accepted_gap.to".to_owned());
        }
        Ok((source, from, to))
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BudgetConfig {
    pub scope: String,
    pub effective_from: String,
    #[serde(default)]
    pub amount: Option<String>,
    pub ccy: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BillConfig {
    pub id: String,
    pub name: String,
    pub starts_on: String,
    #[serde(default)]
    pub ends_on: Option<String>,
    pub amount: String,
    pub ccy: String,
    pub interval: BillInterval,
    pub day_of_month: u8,
    #[serde(default)]
    pub month_of_year: Option<u8>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AccountConfig {
    pub id: String,
    pub name: String,
    pub sort: i32,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HoldingConfig {
    pub id: String,
    pub account_id: String,
    pub name: String,
    pub class: String,
    pub ccy: String,
    pub liquid: bool,
    pub kind: String,
    #[serde(default)]
    pub symbol: Option<String>,
    #[serde(default)]
    pub price_source: Option<String>,
    pub sort: i32,
    pub opened_on: String,
    #[serde(default)]
    pub closed_on: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PositionConfig {
    pub holding_id: String,
    pub as_of: String,
    pub quantity: String,
    #[serde(default)]
    pub cost_total: Option<String>,
}

/// Validated repository configuration ready for sync and collection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedRepo {
    pub id: String,
    pub owner: String,
    pub name: String,
    pub slot: Option<i16>,
    pub token_file: PathBuf,
}

/// Summary produced by `check-config` without reading any secret file contents.
#[derive(Debug, Clone)]
pub struct CheckConfigReport {
    pub local_utc_offset_minutes: i32,
    pub enabled_sources: Vec<SourceId>,
    pub warnings: Vec<String>,
    pub bill_previews: Vec<BillPreview>,
}

#[derive(Debug, Clone)]
pub struct BillPreview {
    pub id: String,
    pub name: String,
    pub next_due_dates: Vec<Date>,
}

/// Forbidden literal secret key names (§6.2 step 3).
const FORBIDDEN_SECRET_KEYS: &[&str] = &[
    "token",
    "secret",
    "password",
    "key",
    "authorization",
    "api_key",
    "access_key",
    "access_key_id",
    "secret_access_key",
    "session_token",
];

impl InsightsConfig {
    /// Load and validate `insights.toml` from disk without echoing secret values.
    pub fn load_file(path: &Path) -> Result<(Self, Vec<String>), String> {
        let content = fs::read_to_string(path)
            .map_err(|e| format!("failed to read config '{}': {e}", path.display()))?;
        Self::parse_and_validate(&content)
    }

    /// Parse TOML text, scan for forbidden secret keys/values without echoing them,
    /// deserialize with `deny_unknown_fields`, and validate all domain constraints.
    pub fn parse_and_validate(content: &str) -> Result<(Self, Vec<String>), String> {
        // 1. Parse raw TOML value first so we can inspect for secret literals before
        // serde errors might include text, and reject forbidden keys cleanly.
        let raw_val: toml::Value = toml::from_str(content)
            .map_err(|_| "invalid TOML syntax in insights.toml".to_owned())?;
        scan_toml_for_secrets(&raw_val, "")?;

        // 2. Deserialize strictly (`deny_unknown_fields`) from `content` so we get
        //    the exact TOML span for reporting key paths without echoing any RHS value.
        let cfg: Self = toml::from_str(content).map_err(|e| sanitize_toml_error(content, &e))?;

        // 3. Domain validation.
        let warnings = cfg.validate()?;
        Ok((cfg, warnings))
    }

    pub fn local_utc_offset_minutes(&self) -> Result<i32, String> {
        parse_utc_offset_minutes(&self.local_utc_offset)
            .map_err(|problem| format!("local_utc_offset: {problem}"))
    }

    /// Resolve all configured GitHub repositories and their pinned slots (1..=5).
    pub fn resolved_github_repos(&self) -> Result<Vec<ResolvedRepo>, String> {
        let mut seen = BTreeSet::new();
        let mut seen_owners = BTreeSet::new();
        let mut repos = Vec::new();

        for owner in &self.github.owners {
            if owner.login.trim().is_empty() {
                return Err("github.owner.login must not be empty".to_owned());
            }
            if !seen_owners.insert(owner.login.to_ascii_lowercase()) {
                return Err(format!(
                    "duplicate [[github.owner]] entry for login '{}'",
                    owner.login
                ));
            }
            for raw_repo in &owner.repos {
                let full_id = if raw_repo.contains('/') {
                    raw_repo.clone()
                } else {
                    format!("{}/{}", owner.login, raw_repo)
                };
                if !is_valid_github_repo_id(&full_id) {
                    return Err(format!("invalid GitHub repository id '{full_id}'"));
                }
                let (repo_owner, repo_name) = full_id
                    .split_once('/')
                    .ok_or_else(|| format!("invalid GitHub repository id '{full_id}'"))?;
                if repo_owner != owner.login {
                    return Err(format!(
                        "github.owner '{}': repository '{full_id}' does not belong to owner '{}'",
                        owner.login, owner.login
                    ));
                }
                if !seen.insert(full_id.clone()) {
                    return Err(format!("duplicate GitHub repository '{full_id}'"));
                }
                let owner_owned = repo_owner.to_owned();
                let name_owned = repo_name.to_owned();
                repos.push(ResolvedRepo {
                    id: full_id,
                    owner: owner_owned,
                    name: name_owned,
                    slot: None,
                    token_file: PathBuf::from(&owner.token_file),
                });
            }
        }

        if self.github.pinned_repos.len() > 5 {
            return Err("github.pinned_repos may list at most 5 repositories".to_owned());
        }
        let mut pinned_seen = BTreeSet::new();
        for (idx, pin) in self.github.pinned_repos.iter().enumerate() {
            if !pinned_seen.insert(pin.as_str()) {
                return Err(format!("duplicate pinned repository '{pin}'"));
            }
            let Some(repo) = repos.iter_mut().find(|r| r.id == *pin || r.name == *pin) else {
                return Err(format!(
                    "github.pinned_repos entry '{pin}' is not in any [[github.owner]] repos list"
                ));
            };
            repo.slot = Some((idx + 1) as i16);
        }

        Ok(repos)
    }

    /// Resolve the GitHub actor login used for counting reviews given.
    pub fn github_actor(&self) -> Option<&str> {
        if let Some(actor) = self.github.actor.as_deref()
            && !actor.trim().is_empty()
        {
            return Some(actor.trim());
        }
        if self.github.owners.len() == 1 {
            return Some(self.github.owners[0].login.as_str());
        }
        None
    }

    /// Whether the owner accepted that `source` has no whole answer for `day`.
    pub fn is_gap_accepted(&self, source: SourceId, day: Date) -> bool {
        self.accepted_gaps
            .iter()
            .filter_map(|gap| gap.parse().ok())
            .any(|(id, from, to)| id == source && (from..=to).contains(&day))
    }

    /// Refuse an accepted gap that reaches the current day of its source: it would accept days
    /// that nobody has seen missing yet. Checked wherever the clock is known, before any request.
    pub fn check_accepted_gaps(&self, now_utc: OffsetDateTime) -> Result<(), String> {
        let local_offset = self.local_utc_offset_minutes()?;
        for gap in &self.accepted_gaps {
            let (source, _, to) = gap.parse()?;
            let today = match source.day_basis() {
                DayBasis::Utc => now_utc.date(),
                DayBasis::Local => local_date(now_utc, local_offset),
            };
            if to >= today {
                return Err(format!(
                    "accepted_gap for '{source}' from {} to {}: the last day must be before the current day ({})",
                    gap.from,
                    gap.to,
                    format_date(today)
                ));
            }
        }
        Ok(())
    }

    /// The accepted ranges of `source` in ascending order; overlapping and adjoining entries are
    /// one range.
    pub fn accepted_ranges(&self, source: SourceId) -> Vec<(Date, Date)> {
        let mut entries: Vec<(Date, Date)> = self
            .accepted_gaps
            .iter()
            .filter_map(|gap| gap.parse().ok())
            .filter(|(id, _, _)| *id == source)
            .map(|(_, from, to)| (from, to))
            .collect();
        entries.sort_unstable();
        let mut ranges: Vec<(Date, Date)> = Vec::new();
        for (from, to) in entries {
            match ranges.last_mut() {
                Some((_, end)) if end.next_day().is_none_or(|next| from <= next) => {
                    *end = to.max(*end);
                }
                _ => ranges.push((from, to)),
            }
        }
        ranges
    }

    /// Exact text of the accepted ranges. `sync-config` stores it, and every run compares it with
    /// its own file, so that the collector and the source note cannot disagree.
    pub fn accepted_gaps_text(&self, source: SourceId) -> String {
        let ranges: Vec<String> = self
            .accepted_ranges(source)
            .into_iter()
            .map(|(from, to)| format!("{}..{}", format_date(from), format_date(to)))
            .collect();
        ranges.join(",")
    }

    /// Text for `activity.source.note`: what the source always says, plus its accepted gaps, in
    /// at most [`MAX_SOURCE_NOTE_CHARS`] characters. When they do not fit, their number and the
    /// first ranges are named.
    pub fn source_note(&self, source: SourceId) -> Option<String> {
        let base = source.default_note();
        let ranges: Vec<String> = self
            .accepted_ranges(source)
            .into_iter()
            .map(|(from, to)| format!("{} to {}", format_date(from), format_date(to)))
            .collect();
        let gaps = |shown: usize| match (ranges.len(), ranges.len() - shown) {
            (1, _) => format!("accepted gap {}", ranges[0]),
            (all, 0) => format!("{all} accepted gaps: {}", ranges.join(", ")),
            (all, more) => format!(
                "{all} accepted gaps: {}, and {more} more",
                ranges[..shown].join(", ")
            ),
        };
        if ranges.is_empty() {
            return base.map(str::to_owned);
        }
        (1..=ranges.len())
            .rev()
            .map(|shown| match base {
                Some(base) => format!("{base}; {}", gaps(shown)),
                None => gaps(shown),
            })
            .find(|note| note.chars().count() <= MAX_SOURCE_NOTE_CHARS)
    }

    /// Validate all structural and business rules (no DB, no token file reads).
    pub fn validate(&self) -> Result<Vec<String>, String> {
        let mut warnings = Vec::new();
        let _offset = self.local_utc_offset_minutes()?;
        for gap in &self.accepted_gaps {
            gap.parse()?;
        }

        // GitHub repos & actor
        let repos = self.resolved_github_repos()?;
        if let Some(actor) = self.github.actor.as_deref() {
            let trimmed = actor.trim();
            if trimmed.is_empty()
                || !trimmed
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
            {
                return Err(
                    "github.actor must contain only ASCII letters, digits, or hyphens".to_owned(),
                );
            }
        }
        if self.github.enabled && self.github.owners.len() > 1 && self.github.actor.is_none() {
            return Err(
                "github.actor is required when multiple [[github.owner]] entries are configured"
                    .to_owned(),
            );
        }
        if self.github.enabled && repos.is_empty() {
            warnings.push("github is enabled but has no repositories configured".to_owned());
        }

        // AWS Cost Explorer endpoint is global in us-east-1; reject mismatched regions.
        if self.aws.enabled && self.aws.region != "us-east-1" {
            return Err(format!(
                "aws.region must be 'us-east-1' for the Cost Explorer endpoint (got '{}')",
                self.aws.region
            ));
        }

        // Budgets
        let valid_budget_scopes = [
            "anthropic",
            "openai",
            "openrouter",
            "aws",
            "fixed",
            "personal",
        ];
        let mut budget_keys = BTreeSet::new();
        for b in &self.budgets {
            if !valid_budget_scopes.contains(&b.scope.as_str()) {
                return Err(format!("invalid budget scope '{}'", b.scope));
            }
            let d = parse_date(&b.effective_from)?;
            if d.day() != 1 {
                return Err(format!(
                    "budget '{}' effective_from '{}' must be the first day of a month",
                    b.scope, b.effective_from
                ));
            }
            if b.scope == "personal" {
                if b.ccy != "SGD" {
                    return Err("personal budget currency must be SGD".to_owned());
                }
            } else if b.ccy != "USD" {
                return Err(format!(
                    "work budget '{}' currency must be USD (got '{}')",
                    b.scope, b.ccy
                ));
            }
            if let Some(amt) = &b.amount {
                let dec = Decimal::parse(amt)
                    .map_err(|e| format!("budget '{}' invalid amount: {e}", b.scope))?;
                if !dec.is_positive() {
                    return Err(format!("budget '{}' amount must be positive", b.scope));
                }
                if dec.scale() > 2 {
                    return Err(format!(
                        "budget '{}' amount may have at most 2 decimal places",
                        b.scope
                    ));
                }
            }
            if !budget_keys.insert((b.scope.as_str(), d)) {
                return Err(format!(
                    "duplicate budget for scope '{}' effective_from '{}'",
                    b.scope, b.effective_from
                ));
            }
        }

        // Bills
        let mut bills_by_id: BTreeMap<&str, Vec<BillVersionSpec>> = BTreeMap::new();
        let mut bill_pks = BTreeSet::new();
        for b in &self.bills {
            if b.id.trim().is_empty() {
                return Err("bill id must not be empty".to_owned());
            }
            if b.name.trim().is_empty() {
                return Err(format!("bill '{}' name must not be empty", b.id));
            }
            if b.ccy != "USD" {
                return Err(format!(
                    "bill '{}' currency must be USD (got '{}')",
                    b.id, b.ccy
                ));
            }
            let amt = Decimal::parse(&b.amount)
                .map_err(|e| format!("bill '{}' invalid amount: {e}", b.id))?;
            if !amt.is_positive() || amt.scale() > 2 {
                return Err(format!(
                    "bill '{}' amount must be positive with at most 2 decimal places",
                    b.id
                ));
            }
            let starts_on = parse_date(&b.starts_on)?;
            let ends_on = b.ends_on.as_deref().map(parse_date).transpose()?;
            if !bill_pks.insert((b.id.as_str(), starts_on)) {
                return Err(format!(
                    "duplicate bill version for id '{}' starts_on '{}'",
                    b.id, b.starts_on
                ));
            }
            bills_by_id
                .entry(b.id.as_str())
                .or_default()
                .push(BillVersionSpec {
                    starts_on,
                    ends_on,
                    interval: b.interval,
                    day_of_month: b.day_of_month,
                    month_of_year: b.month_of_year,
                });
        }
        for (id, versions) in &bills_by_id {
            let mut w = validate_version_set(id, versions)?;
            warnings.append(&mut w);
        }

        // Accounts
        let mut account_ids = BTreeSet::new();
        for a in &self.accounts {
            if a.id.trim().is_empty() || a.name.trim().is_empty() {
                return Err("account id and name must not be empty".to_owned());
            }
            if !account_ids.insert(a.id.as_str()) {
                return Err(format!("duplicate account id '{}'", a.id));
            }
        }

        // Holdings
        let valid_classes = ["cash", "equities", "crypto", "cpf", "property", "other"];
        let mut holdings_map: BTreeMap<&str, &HoldingConfig> = BTreeMap::new();
        for h in &self.holdings {
            if h.id.trim().is_empty() || h.name.trim().is_empty() {
                return Err("holding id and name must not be empty".to_owned());
            }
            if !account_ids.contains(h.account_id.as_str()) {
                return Err(format!(
                    "holding '{}' references unknown account '{}'",
                    h.id, h.account_id
                ));
            }
            if !valid_classes.contains(&h.class.as_str()) {
                return Err(format!(
                    "holding '{}' has invalid class '{}'",
                    h.id, h.class
                ));
            }
            if !matches!(h.ccy.as_str(), "SGD" | "USD") {
                return Err(format!(
                    "holding '{}' has unsupported currency '{}'",
                    h.id, h.ccy
                ));
            }
            match h.kind.as_str() {
                "manual" => {
                    if h.symbol.is_some() || h.price_source.is_some() {
                        return Err(format!(
                            "manual holding '{}' must not set symbol or price_source",
                            h.id
                        ));
                    }
                }
                "market" => {
                    if h.symbol.as_deref().unwrap_or("").trim().is_empty() {
                        return Err(format!("market holding '{}' requires symbol", h.id));
                    }
                    if !matches!(
                        h.price_source.as_deref(),
                        Some("yahoo" | "coingecko" | "manual")
                    ) {
                        return Err(format!(
                            "market holding '{}' requires price_source in yahoo|coingecko|manual",
                            h.id
                        ));
                    }
                }
                other => {
                    return Err(format!("holding '{}' has invalid kind '{other}'", h.id));
                }
            }
            let opened = parse_date(&h.opened_on)?;
            if let Some(closed_s) = &h.closed_on {
                let closed = parse_date(closed_s)?;
                if closed <= opened {
                    return Err(format!(
                        "holding '{}' closed_on must be after opened_on",
                        h.id
                    ));
                }
            }
            if holdings_map.insert(h.id.as_str(), h).is_some() {
                return Err(format!("duplicate holding id '{}'", h.id));
            }
        }

        // Positions
        let mut pos_pks = BTreeSet::new();
        for p in &self.positions {
            let Some(h) = holdings_map.get(p.holding_id.as_str()) else {
                return Err(format!(
                    "position references unknown holding '{}'",
                    p.holding_id
                ));
            };
            if h.kind != "market" {
                return Err(format!(
                    "position for holding '{}' is only valid on market holdings",
                    p.holding_id
                ));
            }
            let as_of = parse_date(&p.as_of)?;
            let qty = Decimal::parse(&p.quantity)
                .map_err(|e| format!("position '{}' invalid quantity: {e}", p.holding_id))?;
            if qty.is_negative() {
                return Err(format!(
                    "position '{}' quantity must be non-negative",
                    p.holding_id
                ));
            }
            if let Some(cost) = &p.cost_total {
                let c = Decimal::parse(cost)
                    .map_err(|e| format!("position '{}' invalid cost_total: {e}", p.holding_id))?;
                if c.scale() > 2 {
                    return Err(format!(
                        "position '{}' cost_total may have at most 2 decimal places",
                        p.holding_id
                    ));
                }
            }
            if !pos_pks.insert((p.holding_id.as_str(), as_of)) {
                return Err(format!(
                    "duplicate position for holding '{}' as_of '{}'",
                    p.holding_id, p.as_of
                ));
            }
        }

        Ok(warnings)
    }

    /// Best-effort read of all mounted secret values referenced by this config,
    /// used strictly for redaction so opaque mounted tokens can never appear in
    /// errors, logs, persisted rows, or cursors. Never logs or returns file contents.
    pub fn collect_mounted_secrets(&self) -> Vec<String> {
        let mut out = Vec::new();
        for owner in &self.github.owners {
            if let Ok(tok) = read_token_file(Path::new(&owner.token_file)) {
                out.push(tok);
            }
        }
        for opt in [
            self.anthropic.token_file.as_deref(),
            self.openai.token_file.as_deref(),
            self.openrouter.token_file.as_deref(),
            self.coingecko.token_file.as_deref(),
        ] {
            if let Some(p) = opt
                && let Ok(tok) = read_token_file(Path::new(p))
            {
                out.push(tok);
            }
        }
        if let Some(p) = self.aws.credentials_file.as_deref()
            && let Ok(creds) = read_aws_credentials_file(Path::new(p))
        {
            out.push(creds.access_key_id);
            out.push(creds.secret_access_key);
            if let Some(st) = creds.session_token {
                out.push(st);
            }
        }
        out
    }

    /// Check whether a source is enabled in config (without reading token contents).
    pub fn is_source_enabled(&self, id: SourceId) -> bool {
        match id {
            SourceId::Github => self.github.enabled,
            SourceId::Anthropic => self.anthropic.enabled,
            SourceId::OpenAi => self.openai.enabled,
            SourceId::OpenRouter => self.openrouter.enabled,
            SourceId::Aws => self.aws.enabled,
            SourceId::Fixed => self.fixed.enabled,
            SourceId::Fx => self.fx.enabled,
            SourceId::Yahoo => self.yahoo.enabled,
            SourceId::CoinGecko => self.coingecko.enabled,
        }
    }

    /// Determine whether a source should be marked `configured = true` during `sync-config` (§3.3).
    ///
    /// An absent or disabled source, or one lacking a readable required secret file,
    /// becomes unconfigured (`false`). Checked locally without making any network call
    /// or exposing secret contents.
    pub fn is_source_activatable(&self, id: SourceId) -> bool {
        self.is_source_enabled(id) && self.source_problem(id).is_none()
    }

    /// Why an enabled source cannot be used: a secret file, or an entry that is missing. Names
    /// files, never their contents. `None` for a source that is usable or not enabled.
    pub fn source_problem(&self, id: SourceId) -> Option<String> {
        if !self.is_source_enabled(id) {
            return None;
        }
        let token = |file: Option<&str>| match file {
            Some(path) => read_token_file(Path::new(path)).err(),
            None => Some("no token_file is given".to_owned()),
        };
        match id {
            SourceId::Github if self.github.owners.is_empty() => {
                Some("no [[github.owner]] is given".to_owned())
            }
            SourceId::Github => {
                let problems: Vec<String> = self
                    .github
                    .owners
                    .iter()
                    .filter_map(|owner| {
                        if owner.repos.is_empty() {
                            return Some(format!("owner '{}' has no repos", owner.login));
                        }
                        token(Some(&owner.token_file))
                    })
                    .collect();
                (!problems.is_empty()).then(|| problems.join("; "))
            }
            SourceId::Anthropic => token(self.anthropic.token_file.as_deref()),
            SourceId::OpenAi => token(self.openai.token_file.as_deref()),
            SourceId::OpenRouter => token(self.openrouter.token_file.as_deref()),
            SourceId::Aws => match self.aws.credentials_file.as_deref() {
                Some(path) => read_aws_credentials_file(Path::new(path)).err(),
                None => Some("no credentials_file is given".to_owned()),
            },
            SourceId::CoinGecko => self
                .coingecko
                .token_file
                .as_deref()
                .and_then(|path| token(Some(path))),
            SourceId::Fixed | SourceId::Fx | SourceId::Yahoo => None,
        }
    }

    /// Build the `check-config` preview report without reading token contents.
    pub fn check_report(
        &self,
        today_utc: Date,
        warnings: Vec<String>,
    ) -> Result<CheckConfigReport, String> {
        let local_utc_offset_minutes = self.local_utc_offset_minutes()?;
        let enabled_sources = SourceId::ALL
            .iter()
            .copied()
            .filter(|id| self.is_source_enabled(*id))
            .collect();

        let mut grouped: BTreeMap<&str, (String, Vec<BillVersionSpec>)> = BTreeMap::new();
        for b in &self.bills {
            let starts_on = parse_date(&b.starts_on)?;
            let ends_on = b.ends_on.as_deref().map(parse_date).transpose()?;
            let entry = grouped
                .entry(b.id.as_str())
                .or_insert_with(|| (b.name.clone(), Vec::new()));
            entry.0 = b.name.clone();
            entry.1.push(BillVersionSpec {
                starts_on,
                ends_on,
                interval: b.interval,
                day_of_month: b.day_of_month,
                month_of_year: b.month_of_year,
            });
        }

        let mut bill_previews = Vec::new();
        for (id, (name, versions)) in grouped {
            let next_due_dates = preview_next_due_dates(&versions, today_utc, 3);
            bill_previews.push(BillPreview {
                id: id.to_owned(),
                name,
                next_due_dates,
            });
        }

        Ok(CheckConfigReport {
            local_utc_offset_minutes,
            enabled_sources,
            warnings,
            bill_previews,
        })
    }

    /// Format a human-readable summary for `check-config` stdout.
    pub fn format_check_report(report: &CheckConfigReport) -> String {
        let mut lines = Vec::new();
        lines.push(format!(
            "Configuration OK (local_utc_offset_minutes={})",
            report.local_utc_offset_minutes
        ));
        let sources: Vec<&str> = report.enabled_sources.iter().map(|s| s.as_str()).collect();
        lines.push(format!(
            "Enabled sources: {}",
            if sources.is_empty() {
                "(none)".to_owned()
            } else {
                sources.join(", ")
            }
        ));
        if !report.bill_previews.is_empty() {
            lines.push("Next bill charges:".to_owned());
            for bp in &report.bill_previews {
                let dates: Vec<String> =
                    bp.next_due_dates.iter().copied().map(format_date).collect();
                lines.push(format!(
                    "  {} ({}): {}",
                    bp.id,
                    bp.name,
                    if dates.is_empty() {
                        "(none scheduled)".to_owned()
                    } else {
                        dates.join(", ")
                    }
                ));
            }
        }
        for w in &report.warnings {
            lines.push(format!("WARNING: {w}"));
        }
        lines.join("\n")
    }
}

fn scan_toml_for_secrets(val: &toml::Value, prefix: &str) -> Result<(), String> {
    match val {
        toml::Value::Table(map) => {
            for (k, v) in map {
                let full_key = if prefix.is_empty() {
                    k.clone()
                } else {
                    format!("{prefix}.{k}")
                };
                if looks_like_secret_token(k) {
                    return Err(
                        "forbidden secret literal found in insights.toml key name; secrets must be provided via mounted *_file paths"
                            .to_owned(),
                    );
                }
                let lower = k.to_ascii_lowercase();
                if FORBIDDEN_SECRET_KEYS.contains(&lower.as_str()) {
                    return Err(format!(
                        "forbidden secret key '{full_key}': secrets must be provided via mounted *_file paths"
                    ));
                }
                if lower.ends_with("_file") {
                    let Some(s) = v.as_str() else {
                        return Err(format!(
                            "key '{full_key}' must be a string containing an absolute path"
                        ));
                    };
                    if s.is_empty()
                        || !Path::new(s).is_absolute()
                        || s.chars().any(|c| c.is_control() || c.is_whitespace())
                        || s.contains('=')
                        || looks_like_secret_token(s)
                    {
                        return Err(format!(
                            "key '{full_key}' must be an absolute file path, not a secret literal"
                        ));
                    }
                } else {
                    scan_toml_for_secrets(v, &full_key)?;
                }
            }
        }
        toml::Value::Array(arr) => {
            for (i, item) in arr.iter().enumerate() {
                let item_prefix = format!("{prefix}[{i}]");
                scan_toml_for_secrets(item, &item_prefix)?;
            }
        }
        toml::Value::String(s)
            if looks_like_secret_token(s) || s.split_whitespace().any(looks_like_secret_token) =>
        {
            return Err(format!(
                "key '{prefix}' appears to contain a secret token; secrets must be provided via mounted *_file paths"
            ));
        }
        _ => {}
    }
    Ok(())
}

fn extract_toml_key_path(content: &str, span: Option<std::ops::Range<usize>>) -> Option<String> {
    let range = span?;
    let pos = range.start.min(content.len());
    let mut current_table = String::new();
    let mut offset = 0usize;

    for raw_line in content.split_inclusive('\n') {
        let line_end = offset + raw_line.len();
        let trimmed = raw_line.trim();

        if pos < line_end {
            // Span falls on this line: inspect ONLY the LHS key before `=` (never the RHS value!).
            if let Some((lhs, _rhs)) = trimmed.split_once('=') {
                let key = lhs.trim().trim_matches('"');
                if !key.is_empty()
                    && key
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
                {
                    return Some(if current_table.is_empty() {
                        key.to_owned()
                    } else {
                        format!("{current_table}.{key}")
                    });
                }
            }
            if !current_table.is_empty() {
                return Some(current_table);
            }
            return None;
        }

        if let Some(header) = trimmed
            .strip_prefix("[[")
            .and_then(|s| s.strip_suffix("]]"))
            .or_else(|| trimmed.strip_prefix('[').and_then(|s| s.strip_suffix(']')))
        {
            let h = header.trim();
            if h.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
            {
                current_table = h.to_owned();
            }
        }
        offset = line_end;
    }
    None
}

fn sanitize_toml_error(content: &str, err: &toml::de::Error) -> String {
    // Never echo raw values, invalid variants, or TOML snippets from insights.toml,
    // while preserving the offending key name to aid debugging (Fable R2-4).
    let msg = err.message();
    let key_hint = extract_toml_key_path(content, err.span());

    if msg.starts_with("missing field") {
        // Missing field names come exclusively from our schema, never from user values.
        return match key_hint {
            Some(k) => format!("invalid insights.toml ({k}): {msg}"),
            None => format!("invalid insights.toml: {msg}"),
        };
    }
    let kind = if msg.starts_with("unknown field") {
        "is an unknown configuration field"
    } else if msg.starts_with("unknown variant") {
        "has an invalid enum value"
    } else if msg.starts_with("invalid type") {
        "has an invalid value type"
    } else if msg.starts_with("invalid value") {
        "has an invalid value"
    } else {
        "failed schema validation"
    };
    match key_hint {
        Some(k) => format!("invalid insights.toml: key '{k}' {kind}"),
        None => format!("invalid insights.toml: a field {kind}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_secret_literals_without_echoing() {
        let secret = "ghp_TOPSECRETVALUE1234567890";
        let cfg = format!(
            r#"
[github]
enabled = true
token = "{secret}"
"#
        );
        let err = InsightsConfig::parse_and_validate(&cfg).unwrap_err();
        assert!(err.contains("github.token"));
        assert!(!err.contains(secret));

        let cfg2 = format!(
            r#"
[openai]
enabled = true
token_file = "{secret}"
"#
        );
        let err2 = InsightsConfig::parse_and_validate(&cfg2).unwrap_err();
        assert!(err2.contains("openai.token_file"));
        assert!(!err2.contains(secret));

        let cfg3 = r#"
[anthropic]
enabled = true
token_file = "relative/path/token"
"#;
        let err3 = InsightsConfig::parse_and_validate(cfg3).unwrap_err();
        assert!(err3.contains("anthropic.token_file"));
    }

    #[test]
    fn accepted_gaps_are_inclusive_and_validated() {
        let gap = |source: &str, from: &str, to: &str| {
            InsightsConfig::parse_and_validate(&format!(
                "[[accepted_gap]]\nsource = \"{source}\"\nfrom = \"{from}\"\nto = \"{to}\"\n"
            ))
            .map(|(cfg, _)| cfg)
        };
        let cfg = gap("openai", "2026-03-08", "2026-03-10").unwrap();
        for (source, day, accepted) in [
            (SourceId::OpenAi, "2026-03-07", false),
            (SourceId::OpenAi, "2026-03-08", true),
            (SourceId::OpenAi, "2026-03-10", true),
            (SourceId::OpenAi, "2026-03-11", false),
            (SourceId::Anthropic, "2026-03-08", false),
        ] {
            assert_eq!(
                cfg.is_gap_accepted(source, parse_date(day).unwrap()),
                accepted
            );
        }
        assert!(gap("nowhere", "2026-03-08", "2026-03-10").is_err());
        assert!(gap("fixed", "2026-03-08", "2026-03-10").is_err());
        assert!(gap("openai", "2026-03-10", "2026-03-08").is_err());
        assert!(gap("openai", "2026-03-32", "2026-04-01").is_err());
    }

    #[test]
    fn the_source_note_has_a_fixed_maximum_and_the_stored_text_is_exact() {
        for source in SourceId::ALL
            .into_iter()
            .filter(|id| *id != SourceId::Fixed)
        {
            let gaps = |entries: &[(&str, &str)]| {
                let toml: String = entries
                    .iter()
                    .map(|(from, to)| {
                        format!("[[accepted_gap]]\nsource = \"{source}\"\nfrom = \"{from}\"\nto = \"{to}\"\n")
                    })
                    .collect();
                InsightsConfig::parse_and_validate(&toml).unwrap().0
            };
            assert_eq!(
                gaps(&[]).source_note(source).as_deref(),
                source.default_note()
            );
            assert_eq!(gaps(&[]).accepted_gaps_text(source), "");
            // Overlapping, adjoining and unordered entries are one range.
            let one = gaps(&[
                ("2026-03-05", "2026-03-06"),
                ("2026-03-01", "2026-03-04"),
                ("2026-03-02", "2026-03-03"),
            ]);
            assert_eq!(one.accepted_gaps_text(source), "2026-03-01..2026-03-06");
            assert!(
                one.source_note(source)
                    .unwrap()
                    .ends_with("accepted gap 2026-03-01 to 2026-03-06")
            );
            let two = gaps(&[("2026-03-01", "2026-03-01"), ("2026-03-03", "2026-03-04")]);
            assert!(
                two.source_note(source).unwrap().ends_with(
                    "2 accepted gaps: 2026-03-01 to 2026-03-01, 2026-03-03 to 2026-03-04"
                )
            );
            let days: Vec<String> = (1000..3000).map(|year| format!("{year}-01-01")).collect();
            let entries: Vec<(&str, &str)> =
                days.iter().map(|d| (d.as_str(), d.as_str())).collect();
            let many = gaps(&entries);
            let note = many.source_note(source).unwrap();
            assert!(note.chars().count() <= MAX_SOURCE_NOTE_CHARS, "{note}");
            assert!(
                note.contains("2000 accepted gaps: 1000-01-01 to 1000-01-01, "),
                "{note}"
            );
            assert!(note.ends_with(" more"), "{note}");
            assert_eq!(many.accepted_gaps_text(source).split(',').count(), 2000);
        }
    }

    #[test]
    fn rejects_unknown_fields() {
        let cfg = r#"
[fx]
enabled = true
bogus = 123
"#;
        assert!(InsightsConfig::parse_and_validate(cfg).is_err());
    }

    #[test]
    fn validates_bills_and_previews_next_three_charges() {
        let cfg = r#"
[fixed]
enabled = true

[[bill]]
id = "month-end"
name = "Month End"
starts_on = "2026-01-01"
amount = "10.00"
ccy = "USD"
interval = "monthly"
day_of_month = 31

[[bill]]
id = "leap"
name = "Leap Annual"
starts_on = "2024-01-01"
amount = "50.00"
ccy = "USD"
interval = "yearly"
day_of_month = 29
month_of_year = 2
"#;
        let (parsed, warnings) = InsightsConfig::parse_and_validate(cfg).unwrap();
        assert!(warnings.is_empty());
        let report = parsed
            .check_report(parse_date("2026-01-01").unwrap(), warnings)
            .unwrap();
        let me = report
            .bill_previews
            .iter()
            .find(|b| b.id == "month-end")
            .unwrap();
        assert_eq!(
            me.next_due_dates
                .iter()
                .copied()
                .map(format_date)
                .collect::<Vec<_>>(),
            vec!["2026-01-31", "2026-02-28", "2026-03-31"]
        );
        let leap = report
            .bill_previews
            .iter()
            .find(|b| b.id == "leap")
            .unwrap();
        assert_eq!(
            leap.next_due_dates
                .iter()
                .copied()
                .map(format_date)
                .collect::<Vec<_>>(),
            vec!["2026-02-28", "2027-02-28", "2028-02-29"]
        );
    }

    /// Every value of the example, replaced by others: accepted or refused, never a crash. A
    /// running collector reads the file while the owner edits it.
    #[test]
    fn no_value_in_the_file_can_crash_the_program() {
        fn paths(value: &toml::Value, at: &[String], out: &mut Vec<Vec<String>>) {
            let children: Vec<(String, &toml::Value)> = match value {
                toml::Value::Table(table) => table.iter().map(|(k, v)| (k.clone(), v)).collect(),
                toml::Value::Array(items) => {
                    (0..).map(|n: usize| n.to_string()).zip(items).collect()
                }
                _ => return out.push(at.to_vec()),
            };
            for (key, child) in children {
                paths(child, &[at, &[key]].concat(), out);
            }
        }
        fn set(value: &mut toml::Value, path: &[String], new: toml::Value) {
            match path.split_first() {
                None => *value = new,
                Some((key, rest)) => match value {
                    toml::Value::Table(table) => set(&mut table[key.as_str()], rest, new),
                    toml::Value::Array(items) => {
                        set(&mut items[key.parse::<usize>().unwrap()], rest, new);
                    }
                    _ => unreachable!(),
                },
            }
        }
        let example = include_str!("../../../deploy/insights.example.toml")
            .replace("enabled = false", "enabled = true")
            .replace("# [[accepted_gap]]", "[[accepted_gap]]")
            .replace("# source = ", "source = ")
            .replace("# from = ", "from = ")
            .replace("# to = ", "to = ")
            .replace("# token_file = ", "token_file = ")
            .replace(
                "day_of_month = 1",
                "ends_on = \"2026-12-31\"\nday_of_month = 1",
            );
        let base: toml::Value = toml::from_str(&example).unwrap();
        assert!(InsightsConfig::parse_and_validate(&example).is_ok());
        let mut found = Vec::new();
        paths(&base, &[], &mut found);
        assert!(found.len() > 60, "{}", found.len());
        let texts = [
            "",
            " ",
            "东八",
            "东",
            "é",
            "+0八:0",
            "二〇二六-〇一-〇一",
            "2026-0é-1",
            "🙂🙂🙂🙂",
            "0000-01-01",
            "0001-01-01",
            "9999-12-31",
            "9999-12-01",
            "-999-01-01",
            "2026-02-30",
            "-",
            "+",
            ".",
            "/",
            "a/b/c",
            "/é",
            "1e999999999",
            "1e-999999999",
            "-0",
            "0.001",
            "99999999999999999999999999999999999999999999999999",
            "NaN",
            "yearly",
            "USD",
        ]
        .map(|text| toml::Value::String(text.to_owned()));
        let others = [
            toml::Value::Integer(i64::MAX),
            toml::Value::Integer(i64::MIN),
            toml::Value::Integer(-1),
            toml::Value::Integer(0),
            toml::Value::Float(f64::NAN),
            toml::Value::Boolean(true),
            toml::Value::Array(Vec::new()),
            toml::Value::Table(toml::Table::new()),
        ];
        let now = crate::clock::parse_rfc3339("2026-12-28T22:30:00Z").unwrap();
        let mut crashed = Vec::new();
        for path in &found {
            for new in texts.iter().chain(&others) {
                let mut changed = base.clone();
                set(&mut changed, path, new.clone());
                let text = toml::to_string(&changed).unwrap();
                let ran = std::panic::catch_unwind(|| {
                    let Ok((cfg, warnings)) = InsightsConfig::parse_and_validate(&text) else {
                        return;
                    };
                    let _ = cfg.check_accepted_gaps(now);
                    let _ = cfg.check_report(now.date(), warnings);
                    let _ = cfg.resolved_github_repos();
                    for id in SourceId::ALL {
                        let _ = (cfg.accepted_gaps_text(id), cfg.source_note(id));
                        let _ = cfg.source_problem(id);
                    }
                });
                if ran.is_err() {
                    crashed.push(format!("{} = {new}", path.join(".")));
                }
            }
        }
        assert!(crashed.is_empty(), "{crashed:#?}");
    }

    #[test]
    fn rejects_invalid_bills() {
        for bad in [
            // day 0
            r#"[[bill]]
id = "b"
name = "B"
starts_on = "2026-01-01"
amount = "10.00"
ccy = "USD"
interval = "monthly"
day_of_month = 0"#,
            // day 32
            r#"[[bill]]
id = "b"
name = "B"
starts_on = "2026-01-01"
amount = "10.00"
ccy = "USD"
interval = "monthly"
day_of_month = 32"#,
            // non-USD
            r#"[[bill]]
id = "b"
name = "B"
starts_on = "2026-01-01"
amount = "10.00"
ccy = "SGD"
interval = "monthly"
day_of_month = 5"#,
            // overlapping versions
            r#"[[bill]]
id = "b"
name = "B"
starts_on = "2026-01-01"
ends_on = "2026-12-31"
amount = "10.00"
ccy = "USD"
interval = "monthly"
day_of_month = 5

[[bill]]
id = "b"
name = "B"
starts_on = "2026-12-01"
amount = "12.00"
ccy = "USD"
interval = "monthly"
day_of_month = 5"#,
            // two due in December
            r#"[[bill]]
id = "b"
name = "B"
starts_on = "2026-01-01"
ends_on = "2026-12-10"
amount = "10.00"
ccy = "USD"
interval = "monthly"
day_of_month = 5

[[bill]]
id = "b"
name = "B"
starts_on = "2026-12-11"
amount = "12.00"
ccy = "USD"
interval = "monthly"
day_of_month = 20"#,
            // interval change
            r#"[[bill]]
id = "b"
name = "B"
starts_on = "2026-01-01"
ends_on = "2026-12-31"
amount = "10.00"
ccy = "USD"
interval = "monthly"
day_of_month = 5

[[bill]]
id = "b"
name = "B"
starts_on = "2027-01-01"
amount = "100.00"
ccy = "USD"
interval = "yearly"
day_of_month = 5
month_of_year = 1"#,
        ] {
            assert!(
                InsightsConfig::parse_and_validate(bad).is_err(),
                "expected error for:\n{bad}"
            );
        }
    }
}
