//! Wire types for Contract A (§2.2 and §2.3).
//!
//! Every field name, enum serialization, and nullability matches `CONTRACT.md`.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::dates::{Day, Month};
use crate::money::Money;

// ============================================================================
// §2.2 Shared objects
// ============================================================================

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Current,
    Partial,
    Stale,
    Error,
    NotConfigured,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Flag {
    Awaiting,
    Estimated,
    Incomplete,
    Manual,
    Open,
    Overdue,
    Pending,
    Settling,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SourceKind {
    Activity,
    Work,
    Fx,
    Prices,
    Ledger,
    Manual,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DayBasis {
    Utc,
    Local,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorKind {
    Auth,
    RateLimited,
    Network,
    Upstream,
    Parse,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceError {
    pub kind: ErrorKind,
    pub http_status: Option<i32>,
    pub message: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Source {
    pub id: String,
    pub name: String,
    pub kind: SourceKind,
    pub status: Status,
    pub flags: Vec<Flag>,
    pub day_basis: DayBasis,
    pub covered_through: Option<Day>,
    pub data_as_of: Option<i64>,
    pub last_attempt_at: Option<i64>,
    pub last_success_at: Option<i64>,
    pub last_failure_at: Option<i64>,
    pub last_incomplete_at: Option<i64>,
    pub next_attempt_at: Option<i64>,
    pub error: Option<SourceError>,
    pub note: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BlockError {
    Unavailable,
    Timeout,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TodayClock {
    pub utc: Day,
    pub local: Day,
    pub utc_offset_minutes: i32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Envelope {
    pub as_of: i64,
    pub today: TodayClock,
    pub sources: Vec<Source>,
    pub errors: BTreeMap<String, BlockError>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DayState {
    Complete,
    Estimated,
    Open,
    Settling,
    Incomplete,
    Pending,
    Missing,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExcludeReason {
    NotConfigured,
    Awaiting,
    Error,
    Stale,
    Missing,
    Incomplete,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoverageExclude {
    pub source: String,
    pub name: String,
    pub reason: ExcludeReason,
    pub from: Option<Day>,
    pub to: Option<Day>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoveragePending {
    pub source: String,
    pub name: String,
    pub day: Day,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProvisionalReason {
    Open,
    Settling,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoverageProvisional {
    pub source: String,
    pub name: String,
    pub day: Day,
    pub reason: ProvisionalReason,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoverageEstimated {
    pub source: String,
    pub name: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Coverage {
    pub partial: bool,
    pub excludes: Vec<CoverageExclude>,
    pub pending: Vec<CoveragePending>,
    pub provisional: Vec<CoverageProvisional>,
    pub estimated: Vec<CoverageEstimated>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IssueLevel {
    Crit,
    Warn,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Issue {
    pub key: String,
    pub level: IssueLevel,
    pub reason: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorstLevel {
    Ok,
    Warn,
    Crit,
}

// ============================================================================
// GET /sources
// ============================================================================

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewSummary {
    pub total: i64,
    pub uncategorised: i64,
    pub duplicates: i64,
    pub first_month: Option<Month>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourcesResponse {
    #[serde(flatten)]
    pub envelope: Envelope,
    pub issues: Vec<Issue>,
    pub to_check: usize,
    pub worst: WorstLevel,
    pub review: Option<ReviewSummary>,
}

// ============================================================================
// GET /today
// ============================================================================

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HoldingExcludeReason {
    PriceMissing,
    NoBalance,
    FxMissing,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HoldingExclude {
    pub holding_id: String,
    pub name: String,
    pub reason: HoldingExcludeReason,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SimpleChange {
    pub since: Day,
    pub amount: Money,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MoneyTrend {
    pub from: Day,
    pub values: Vec<Option<Money>>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TodayAssets {
    pub ccy: String,
    pub total: Option<Money>,
    pub partial: bool,
    pub excludes: Vec<HoldingExclude>,
    pub change_day: Option<SimpleChange>,
    pub change_month: Option<SimpleChange>,
    pub trend: MoneyTrend,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TodayWork {
    pub ccy: String,
    pub month: Month,
    pub spent: Option<Money>,
    pub budget: Option<Money>,
    pub percent: Option<i64>,
    pub coverage: Coverage,
    pub trend: MoneyTrend,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PersonalState {
    Covered,
    Partial,
    ManualOnly,
    Empty,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TodayPersonalCompared {
    pub days: u8,
    pub current: Money,
    pub previous: Money,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TodayPersonal {
    pub ccy: String,
    pub month: Month,
    pub state: PersonalState,
    pub spent: Option<Money>,
    pub budget: Option<Money>,
    pub percent: Option<i64>,
    pub through: Option<Day>,
    pub compared: Option<TodayPersonalCompared>,
    pub later: Option<Money>,
    pub daily: MoneyTrend,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaceMonth {
    pub month: Month,
    pub cumulative: Vec<Option<Money>>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pace {
    pub ccy: String,
    pub basis: DayBasis,
    pub limit: u8,
    pub current: PaceMonth,
    pub previous: PaceMonth,
    pub delta: Option<Money>,
    pub coverage: Coverage,
    pub later_excluded: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TodayPace {
    pub personal: Option<Pace>,
    pub work: Option<Pace>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShipCounts {
    pub commits: i64,
    pub prs_merged: i64,
    pub reviews: i64,
    pub ci_pass_rate: Option<i64>,
    pub failed_runs: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShipDaily {
    pub day: Day,
    pub commits: Option<i64>,
    pub state: DayState,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConfigState {
    Ok,
    NotConfigured,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TodayShipped {
    pub state: ConfigState,
    pub through: Option<i64>,
    pub yesterday: Option<ShipCounts>,
    pub last7: Option<ShipCounts>,
    pub daily: Vec<ShipDaily>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttentionLevel {
    Crit,
    Warn,
    Info,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttentionView {
    Work,
    Wealth,
    Activity,
    Personal,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SourceAttentionReason {
    Stale,
    Error,
    NotConfigured,
    Awaiting,
    Incomplete,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BudgetAlertState {
    At,
    Over,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BalanceOverdueReason {
    Overdue,
    NoBalance,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Attention {
    Source {
        key: String,
        level: AttentionLevel,
        source: String,
        name: String,
        reason: SourceAttentionReason,
        from: Option<Day>,
        to: Option<Day>,
        view: AttentionView,
    },
    PriceMissing {
        key: String,
        level: AttentionLevel,
        holding_id: String,
        name: String,
    },
    Budget {
        key: String,
        level: AttentionLevel,
        state: BudgetAlertState,
        provider: String,
        name: String,
        spent: Money,
        budget: Money,
        ccy: String,
        through: Option<Day>,
        estimated: bool,
    },
    BalanceOverdue {
        key: String,
        level: AttentionLevel,
        holding_id: String,
        name: String,
        reason: BalanceOverdueReason,
        last_entry: Option<Day>,
    },
    PersonalBudget {
        key: String,
        level: AttentionLevel,
        percent: i64,
        spent: Money,
        budget: Money,
        ccy: String,
        month: Month,
    },
    Review {
        key: String,
        level: AttentionLevel,
        total: i64,
        uncategorised: i64,
        duplicates: i64,
        month: Month,
    },
    BudgetWatch {
        key: String,
        level: AttentionLevel,
        provider: String,
        name: String,
        percent: i64,
        projected_percent: i64,
        month_end: Day,
    },
    ActivityUnavailable {
        key: String,
        level: AttentionLevel,
    },
}

impl Attention {
    pub fn level(&self) -> AttentionLevel {
        match self {
            Self::Source { level, .. }
            | Self::PriceMissing { level, .. }
            | Self::Budget { level, .. }
            | Self::BalanceOverdue { level, .. }
            | Self::PersonalBudget { level, .. }
            | Self::Review { level, .. }
            | Self::BudgetWatch { level, .. }
            | Self::ActivityUnavailable { level, .. } => *level,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TodayResponse {
    #[serde(flatten)]
    pub envelope: Envelope,
    pub assets: Option<TodayAssets>,
    pub work: Option<TodayWork>,
    pub personal: Option<TodayPersonal>,
    pub pace: Option<TodayPace>,
    pub attention: Option<Vec<Attention>>,
    pub shipped: Option<TodayShipped>,
    pub review: Option<ReviewSummary>,
}

// ============================================================================
// GET /activity, /activity/day, /activity/repo
// ============================================================================

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActivityRangeInfo {
    pub token: String,
    pub days: i64,
    pub from: Day,
    pub to: Day,
    pub previous_from: Day,
    pub previous_to: Day,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoInfo {
    pub id: String,
    pub name: String,
    pub slot: Option<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stat {
    pub value: Option<i64>,
    pub previous: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Streak {
    pub current: Option<i64>,
    pub current_unconfirmed: bool,
    pub longest: Option<i64>,
    pub longest_or_more: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActivitySummary {
    pub commits: Stat,
    pub prs_merged: Stat,
    pub reviews: Stat,
    pub ci_pass_rate: Stat,
    pub streak: Streak,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Heatmap {
    pub from: Day,
    pub to: Day,
    pub total: Option<i64>,
    pub uncovered_days: i64,
    pub commits: Vec<Option<i64>>,
    pub states: Vec<DayState>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DailyRepoSeries {
    pub repo: String,
    pub name: String,
    pub slot: Option<u8>,
    pub commits: Vec<Option<i64>>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActivityDaily {
    pub days: Vec<Day>,
    pub states: Vec<DayState>,
    pub series: Vec<DailyRepoSeries>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoStats {
    pub repo: String,
    pub name: String,
    pub slot: Option<u8>,
    pub commits: Option<i64>,
    pub additions: Option<i64>,
    pub deletions: Option<i64>,
    pub prs_merged: Option<i64>,
    pub reviews: Option<i64>,
    pub ci_pass_rate: Option<i64>,
    pub median_run_s: Option<i64>,
    pub last_commit: Option<Day>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrFunnelState {
    Ok,
    Incomplete,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PullRequestFunnel {
    pub state: PrFunnelState,
    pub opened: Option<i64>,
    pub reviewed: Option<i64>,
    pub merged: Option<i64>,
    pub merged_without_review: Option<i64>,
    pub closed_unmerged: Option<i64>,
    pub still_open: Option<i64>,
    pub merged_in_range: Option<i64>,
    pub merged_opened_earlier: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewsByRepo {
    pub repo: String,
    pub name: String,
    pub slot: Option<u8>,
    pub reviews: Option<i64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CiState {
    Ok,
    NoRuns,
    PartialCoverage,
    NoCoverage,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CiSummary {
    pub state: CiState,
    pub passed: Option<i64>,
    pub failed: Option<i64>,
    pub pass_rate: Option<i64>,
    pub days: Vec<Day>,
    pub pass_rate_daily: Vec<Option<i64>>,
    pub passed_daily: Vec<Option<i64>>,
    pub failed_daily: Vec<Option<i64>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunResult {
    Passed,
    Failed,
    Cancelled,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Run {
    pub id: String,
    pub repo: String,
    pub repo_name: String,
    pub workflow: String,
    pub run_number: i64,
    pub result: RunResult,
    pub timed_out: bool,
    pub duration_s: Option<i64>,
    pub finished_at: i64,
    pub url: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrState {
    Open,
    Merged,
    Closed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PullRequest {
    pub id: String,
    pub repo: String,
    pub repo_name: String,
    pub number: i64,
    pub title: String,
    pub state: PrState,
    pub opened_on: Day,
    pub merged_on: Option<Day>,
    pub closed_on: Option<Day>,
    pub reviewed: bool,
    pub url: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActivityResponse {
    #[serde(flatten)]
    pub envelope: Envelope,
    pub state: ConfigState,
    pub range: Option<ActivityRangeInfo>,
    pub repos: Vec<RepoInfo>,
    pub repo: Option<String>,
    pub summary: Option<ActivitySummary>,
    pub heatmap: Option<Heatmap>,
    pub daily: Option<ActivityDaily>,
    pub repositories: Option<Vec<RepoStats>>,
    pub pull_requests: Option<PullRequestFunnel>,
    pub reviews_by_repo: Option<Vec<ReviewsByRepo>>,
    pub ci: Option<CiSummary>,
    pub latest_runs: Option<Vec<Run>>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DayRepoCommits {
    pub repo: String,
    pub name: String,
    pub slot: Option<u8>,
    pub commits: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActivityDayResponse {
    #[serde(flatten)]
    pub envelope: Envelope,
    pub day: Day,
    pub repo: Option<String>,
    pub state: DayState,
    pub commits: Option<i64>,
    pub reviews: Option<i64>,
    pub ci_passed: Option<i64>,
    pub ci_failed: Option<i64>,
    pub by_repo: Vec<DayRepoCommits>,
    pub pull_requests: Vec<PullRequest>,
    pub runs: Vec<Run>,
    pub lists_complete: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaySpan {
    pub from: Day,
    pub to: Day,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActivityRepoResponse {
    #[serde(flatten)]
    pub envelope: Envelope,
    pub repo: String,
    pub range: DaySpan,
    pub pull_requests: Vec<PullRequest>,
    pub failed_runs: Vec<Run>,
    pub lists_complete: bool,
}

// ============================================================================
// GET /spending/work
// ============================================================================

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkProjection {
    pub amount: Money,
    pub percent: Option<i64>,
    pub partial: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreviousAmount {
    pub from: Day,
    pub to: Day,
    pub amount: Option<Money>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CostPerPrReason {
    Ok,
    NoMerges,
    NoGithub,
    Incomplete,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CostPerMergedPr {
    pub amount: Option<Money>,
    pub merged_prs: Option<i64>,
    pub reason: CostPerPrReason,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkFx {
    pub pair: String,
    pub rate: String,
    pub day: Day,
    pub converted: Money,
    pub indicative: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkMonth {
    pub id: Month,
    pub ccy: String,
    pub from: Day,
    pub through: Day,
    pub days_in_month: u8,
    pub spent: Option<Money>,
    pub budget: Option<Money>,
    pub percent: Option<i64>,
    pub left: Option<Money>,
    pub projection: Option<WorkProjection>,
    pub previous: PreviousAmount,
    pub cost_per_merged_pr: CostPerMergedPr,
    pub fx: Option<WorkFx>,
    pub coverage: Coverage,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BudgetState {
    OnTrack,
    Near,
    At,
    Over,
    Incomplete,
    NoBudget,
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PartLabel {
    Model,
    Service,
    Bill,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UsageLabel {
    Tokens,
    Usage,
    Charged,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UsageKind {
    Sum,
    Level,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PartUsage {
    pub value: String,
    pub unit: String,
    pub kind: UsageKind,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FixedDue {
    pub on: Day,
    pub amount: Money,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderPart {
    pub id: String,
    pub name: String,
    pub spent: Option<Money>,
    pub share: Option<String>,
    pub usage: Option<PartUsage>,
    pub charged_on: Option<Day>,
    pub due: Option<FixedDue>,
    pub previous: Option<Money>,
    pub change_percent: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Provider {
    pub id: String,
    pub name: String,
    pub slot: u8,
    pub status: Status,
    pub flags: Vec<Flag>,
    pub note: Option<String>,
    pub error: Option<SourceError>,
    pub last_success_at: Option<i64>,
    pub next_attempt_at: Option<i64>,
    pub spent: Option<Money>,
    pub budget: Option<Money>,
    pub percent: Option<i64>,
    pub budget_state: BudgetState,
    pub through: Option<Day>,
    pub settled_days: u8,
    pub projection: Option<Money>,
    pub part_label: PartLabel,
    pub usage_label: UsageLabel,
    pub parts: Vec<ProviderPart>,
    pub previous: PreviousAmount,
    pub change_percent: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenRange {
    pub token: String,
    pub from: Day,
    pub to: Day,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkDailySeries {
    pub provider: String,
    pub name: String,
    pub slot: u8,
    pub values: Vec<Option<Money>>,
    pub states: Vec<DayState>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkDaily {
    pub range: TokenRange,
    pub include_fixed: bool,
    pub days: Vec<Day>,
    pub total: Option<Money>,
    pub coverage: Coverage,
    pub series: Vec<WorkDailySeries>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkResponse {
    #[serde(flatten)]
    pub envelope: Envelope,
    pub month: WorkMonth,
    pub providers: Vec<Provider>,
    pub daily: WorkDaily,
}

// ============================================================================
// GET /spending/personal & Ledger writes
// ============================================================================

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TxFlow {
    Spend,
    Refund,
    Income,
    Transfer,
    Work,
}

impl TxFlow {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Spend => "spend",
            Self::Refund => "refund",
            Self::Income => "income",
            Self::Transfer => "transfer",
            Self::Work => "work",
        }
    }

    /// Stored SQL `flow` column (`refund` is stored as `'spend'` with `amount > 0`).
    pub const fn stored_flow(self) -> &'static str {
        match self {
            Self::Spend | Self::Refund => "spend",
            Self::Income => "income",
            Self::Transfer => "transfer",
            Self::Work => "work",
        }
    }

    pub const fn is_spend_like(self) -> bool {
        matches!(self, Self::Spend | Self::Refund)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TxOrigin {
    Csv,
    Manual,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "by", rename_all = "snake_case")]
pub enum CategorySource {
    Manual,
    Bank,
    Rule { pattern: String },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tx {
    pub id: String,
    pub version: i32,
    pub account: String,
    pub day: Day,
    pub merchant: String,
    pub description: String,
    pub amount: Money,
    pub ccy: String,
    pub flow: TxFlow,
    pub category: Option<String>,
    pub category_source: Option<CategorySource>,
    pub origin: TxOrigin,
    pub provisional: bool,
    pub duplicate_of: Option<String>,
    pub counted: bool,
    pub note: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountCoverage {
    pub account: String,
    pub through: Option<Day>,
    pub rows_only: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersonalCoverage {
    pub ranges: Vec<DaySpan>,
    pub through: Option<Day>,
    pub last_row: Option<Day>,
    pub accounts: Vec<AccountCoverage>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersonalCompared {
    pub days: u8,
    pub current: Money,
    pub previous: Money,
    pub previous_month: Month,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersonalSummary {
    pub spent: Option<Money>,
    pub budget: Option<Money>,
    pub percent: Option<i64>,
    pub compared: Option<PersonalCompared>,
    pub later: Option<Money>,
    pub income: Option<Money>,
    pub after_spending: Option<Money>,
    pub income_recorded: Option<Money>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[allow(clippy::large_enum_variant)]
pub enum ReviewItem {
    Uncategorised { tx: Tx },
    Duplicate { tx: Tx, original: Tx },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersonalReview {
    pub total_all_months: i64,
    pub in_month: i64,
    pub next_month: Option<Month>,
    pub items: Vec<ReviewItem>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CategoryBreakdown {
    pub name: String,
    pub spent: Money,
    pub previous: Option<Money>,
    pub matched: Option<Money>,
    pub refund: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubscriptionsState {
    Ok,
    NeedHistory,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubscriptionItem {
    pub merchant: String,
    pub merchant_key: String,
    pub amount: Money,
    pub delta: Option<Money>,
    pub last_charged: Day,
    pub next_expected: Day,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubscriptionCandidate {
    pub merchant: String,
    pub merchant_key: String,
    pub amount: Money,
    pub charges: Vec<Day>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubscriptionDecisionKind {
    Confirmed,
    Dismissed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubscriptionDecided {
    pub merchant: String,
    pub merchant_key: String,
    pub decision: SubscriptionDecisionKind,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubscriptionsBlock {
    pub state: SubscriptionsState,
    pub monthly_total: Option<Money>,
    pub items: Vec<SubscriptionItem>,
    pub candidate: Option<SubscriptionCandidate>,
    pub decided: Option<SubscriptionDecided>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersonalResponse {
    #[serde(flatten)]
    pub envelope: Envelope,
    pub months: Vec<Month>,
    pub month: Month,
    pub ccy: String,
    pub state: PersonalState,
    pub coverage: PersonalCoverage,
    pub summary: PersonalSummary,
    pub review: PersonalReview,
    pub categories: Vec<CategoryBreakdown>,
    pub subscriptions: SubscriptionsBlock,
    pub category_options: Vec<String>,
    pub merchants_recent: Vec<String>,
    pub accounts: Vec<String>,
    pub transactions: Vec<Tx>,
}

// Ledger write request/response types

fn deserialize_required_nullable<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer)
}

fn deserialize_non_null_opt<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    let opt = Option::<T>::deserialize(deserializer)?;
    match opt {
        Some(v) => Ok(Some(v)),
        None => Err(serde::de::Error::custom("field cannot be null")),
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateTransactionRequest {
    pub client_id: String,
    pub merchant: String,
    pub amount: String,
    pub day: String,
    pub flow: TxFlow,
    #[serde(deserialize_with = "deserialize_required_nullable")]
    pub category: Option<String>,
    pub note: String,
    #[serde(default, deserialize_with = "deserialize_non_null_opt")]
    pub account: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransactionMutationResponse {
    pub tx: Tx,
    pub possible_duplicate: bool,
    pub review_total: i64,
}

/// Optional nullable patch field that distinguishes omitted vs explicit `null`.
#[derive(Clone, Debug, Default)]
pub enum PatchField<T> {
    #[default]
    Missing,
    Null,
    Value(T),
}

impl<'de, T: Deserialize<'de>> Deserialize<'de> for PatchField<T> {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Option::<T>::deserialize(deserializer).map(|opt| match opt {
            Some(v) => Self::Value(v),
            None => Self::Null,
        })
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PatchTransactionRequest {
    pub expected_version: i32,
    #[serde(default, deserialize_with = "deserialize_non_null_opt")]
    pub flow: Option<TxFlow>,
    #[serde(default)]
    pub category: PatchField<String>,
    #[serde(default, deserialize_with = "deserialize_non_null_opt")]
    pub note: Option<String>,
    #[serde(default, deserialize_with = "deserialize_non_null_opt")]
    pub merchant: Option<String>,
    #[serde(default, deserialize_with = "deserialize_non_null_opt")]
    pub amount: Option<String>,
    #[serde(default, deserialize_with = "deserialize_non_null_opt")]
    pub day: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RulePreviewResponse {
    pub pattern: String,
    pub matches: Vec<Tx>,
    pub preview: String,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetCategoryRequest {
    pub category: String,
    pub rule: bool,
    pub expected_version: i32,
    #[serde(default)]
    pub preview: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetCategoryResponse {
    pub tx: Tx,
    pub rule_applied_to: i64,
    pub review_total: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DuplicateResolution {
    Same,
    Both,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResolveDuplicateRequest {
    pub resolution: DuplicateResolution,
    pub expected_version: i32,
    pub original_expected_version: i32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolveDuplicateResponse {
    pub kept: Vec<Tx>,
    pub review_total: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubscriptionAction {
    Confirmed,
    Dismissed,
    Undo,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PutSubscriptionRequest {
    pub decision: SubscriptionAction,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PutSubscriptionResponse {
    pub subscriptions: SubscriptionsBlock,
    pub review_total: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MonthThrough {
    pub month: Month,
    pub through: Option<Day>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportPreviewRule {
    pub id: String,
    pub pattern: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImportItemResult {
    New,
    NewManualMatch,
    Duplicate,
    Rejected,
}

impl ImportItemResult {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::New => "new",
            Self::NewManualMatch => "new_manual_match",
            Self::Duplicate => "duplicate",
            Self::Rejected => "rejected",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportPreviewItem {
    pub line: usize,
    pub result: ImportItemResult,
    pub day: Option<Day>,
    pub merchant: Option<String>,
    pub amount: Option<Money>,
    pub flow: Option<TxFlow>,
    pub category: Option<String>,
    pub rule: Option<ImportPreviewRule>,
    pub manual_match: Option<String>,
    pub reason: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImportWarning {
    RejectedRows,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportPreview {
    pub file_name: String,
    pub account: String,
    pub sha256: String,
    pub parser: String,
    pub preview: String,
    pub rows: i64,
    pub new: i64,
    pub duplicate: i64,
    pub rejected: i64,
    pub period: Option<DaySpan>,
    pub period_certified: bool,
    pub warning: Option<ImportWarning>,
    pub coverage_after: Vec<MonthThrough>,
    pub rows_from: Option<Day>,
    pub rows_to: Option<Day>,
    pub items: Vec<ImportPreviewItem>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportCommitResponse {
    pub batch_id: String,
    pub rows_new: i64,
    pub rows_duplicate: i64,
    pub rows_rejected: i64,
    pub period_certified: bool,
    pub warning: Option<ImportWarning>,
    pub coverage: Option<PersonalCoverage>,
    pub review_total: i64,
}

// ============================================================================
// GET /wealth, POST /wealth/balances, POST /wealth/prices
// ============================================================================

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum WealthCcy {
    Sgd,
    Usd,
}

impl WealthCcy {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Sgd => "SGD",
            Self::Usd => "USD",
        }
    }

    pub const fn other(self) -> Self {
        match self {
            Self::Sgd => Self::Usd,
            Self::Usd => Self::Sgd,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WealthScope {
    All,
    Liquid,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OtherCcyTotal {
    pub ccy: String,
    pub total: Option<Money>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WealthFx {
    pub pair: String,
    pub rate: String,
    pub day: Day,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WealthChange {
    pub since: Option<Day>,
    pub amount: Option<Money>,
    pub percent: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WealthChanges {
    pub day: WealthChange,
    pub month: WealthChange,
    pub year: WealthChange,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AllocationHolding {
    pub holding_id: String,
    pub name: String,
    pub account: String,
    pub value: Option<Money>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AllocationClass {
    pub class: String,
    pub name: String,
    pub slot: u8,
    pub value: Money,
    pub share: Option<String>,
    pub holdings: Vec<AllocationHolding>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SeriesPointState {
    Ok,
    Live,
    Partial,
    Missing,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManualUpdateMarker {
    pub day: Day,
    pub holdings: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WealthSeries {
    pub range: TokenRange,
    pub days: Vec<Day>,
    pub values: Vec<Option<Money>>,
    pub states: Vec<SeriesPointState>,
    pub fx: Vec<Option<String>>,
    pub fx_day: Vec<Option<Day>>,
    pub manual_updates: Vec<ManualUpdateMarker>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HoldingKind {
    Manual,
    Market,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HoldingState {
    Ok,
    PriceMissing,
    NoBalance,
    FxMissing,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PriceSource {
    Manual,
    Yahoo,
    Coingecko,
}

impl PriceSource {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "manual" => Some(Self::Manual),
            "yahoo" => Some(Self::Yahoo),
            "coingecko" => Some(Self::Coingecko),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HoldingPl {
    pub amount: Money,
    pub percent: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HoldingOverdue {
    pub days: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HoldingHistoryEntry {
    pub day: Day,
    pub value: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LastGoodPrice {
    pub day: Day,
    pub unit_price: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Holding {
    pub id: String,
    pub name: String,
    pub class: String,
    pub ccy: String,
    pub liquid: bool,
    pub kind: HoldingKind,
    pub opened_on: Day,
    pub value: Option<Money>,
    pub native_value: Option<Money>,
    pub share: Option<String>,
    pub state: HoldingState,
    pub quantity: Option<String>,
    pub unit_price: Option<String>,
    pub price_day: Option<Day>,
    pub price_source: Option<PriceSource>,
    pub price_configured: Option<PriceSource>,
    pub cost: Option<Money>,
    pub pl: Option<HoldingPl>,
    pub overdue: Option<HoldingOverdue>,
    pub history: Vec<HoldingHistoryEntry>,
    pub last_good: Option<LastGoodPrice>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WealthAccountGroup {
    pub name: String,
    pub value: Option<Money>,
    pub partial: bool,
    pub holdings: Vec<Holding>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManualLatest {
    pub day: Day,
    pub amount: Money,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManualHoldingOption {
    pub holding_id: String,
    pub name: String,
    pub ccy: String,
    pub min_day: Day,
    pub latest: Option<ManualLatest>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WealthResponse {
    #[serde(flatten)]
    pub envelope: Envelope,
    pub state: ConfigState,
    pub ccy: WealthCcy,
    pub scope: WealthScope,
    pub total: Option<Money>,
    pub partial: bool,
    pub excludes: Vec<HoldingExclude>,
    pub other_ccy: Option<OtherCcyTotal>,
    pub fx: Option<WealthFx>,
    pub excluded_illiquid: Option<Money>,
    pub changes: Option<WealthChanges>,
    pub allocation: Vec<AllocationClass>,
    pub series: Option<WealthSeries>,
    pub accounts: Vec<WealthAccountGroup>,
    pub manual_holdings: Vec<ManualHoldingOption>,
    pub attributions: Vec<String>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PostManualBalanceRequest {
    pub holding_id: String,
    pub amount: String,
    pub day: String,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PostManualPriceRequest {
    pub holding_id: String,
    pub price: String,
    pub day: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WealthMutationResponse {
    pub holding: Holding,
}
