// Contract A wire types (CONTRACT.md §2.2 and §2.3).
// Plain types only so pure modules can import them under Node type stripping.

export type Money = string;
export type Rate = string;
export type Day = string;
export type Month = string;
export type Millis = number;
export type Percent = number;
export type Share = string;

export type Status = "current" | "partial" | "stale" | "error" | "not_configured";
export type Flag =
  | "awaiting"
  | "estimated"
  | "incomplete"
  | "manual"
  | "open"
  | "overdue"
  | "pending"
  | "settling";

export interface SourceError {
  kind: "auth" | "rate_limited" | "network" | "upstream" | "parse";
  http_status: number | null;
  message: string;
}

export interface Source {
  id: string;
  name: string;
  kind: "activity" | "work" | "fx" | "prices" | "ledger" | "manual";
  status: Status;
  flags: Flag[];
  day_basis: "utc" | "local";
  covered_through: Day | null;
  data_as_of: Millis | null;
  last_attempt_at: Millis | null;
  last_success_at: Millis | null;
  last_failure_at: Millis | null;
  last_incomplete_at: Millis | null;
  next_attempt_at: Millis | null;
  error: SourceError | null;
  note: string | null;
}

export type BlockError = "unavailable" | "timeout";

export interface TodayClock {
  utc: Day;
  local: Day;
  utc_offset_minutes: number;
}

export interface Envelope {
  as_of: Millis;
  today: TodayClock;
  sources: Source[];
  errors: Record<string, BlockError>;
}

export type DayState =
  | "complete"
  | "estimated"
  | "open"
  | "settling"
  | "incomplete"
  | "pending"
  | "missing";

export interface CoverageExclude {
  source: string;
  name: string;
  reason: "not_configured" | "awaiting" | "error" | "stale" | "missing" | "incomplete";
  from: Day | null;
  to: Day | null;
}

export interface CoveragePending {
  source: string;
  name: string;
  day: Day;
}

export interface CoverageProvisional {
  source: string;
  name: string;
  day: Day;
  reason: "open" | "settling";
}

export interface CoverageEstimated {
  source: string;
  name: string;
}

export interface Coverage {
  partial: boolean;
  excludes: CoverageExclude[];
  pending: CoveragePending[];
  provisional: CoverageProvisional[];
  estimated: CoverageEstimated[];
}

export interface Issue {
  key: string;
  level: "crit" | "warn";
  reason: string;
}

export interface ReviewSummary {
  total: number;
  uncategorised: number;
  duplicates: number;
  first_month: Month | null;
}

export interface SourcesResponse extends Envelope {
  issues: Issue[];
  to_check: number;
  worst: "ok" | "warn" | "crit";
  review: ReviewSummary | null;
}

export interface Pace {
  ccy: string;
  basis: "utc" | "local";
  limit: number;
  current: { month: Month; cumulative: (Money | null)[] };
  previous: { month: Month; cumulative: (Money | null)[] };
  delta: Money | null;
  coverage: Coverage;
  later_excluded: boolean;
}

export interface ShipCounts {
  commits: number;
  prs_merged: number;
  reviews: number;
  ci_pass_rate: Percent | null;
  failed_runs: number;
}

export type Attention =
  | {
      key: string;
      kind: "source";
      level: "crit" | "warn";
      source: string;
      name: string;
      reason: "stale" | "error" | "not_configured" | "awaiting" | "incomplete";
      from: Day | null;
      to: Day | null;
      view: "work" | "wealth" | "activity" | "personal";
    }
  | {
      key: string;
      kind: "price_missing";
      level: "warn";
      holding_id: string;
      name: string;
    }
  | {
      key: string;
      kind: "budget";
      level: "crit";
      state: "at" | "over";
      provider: string;
      name: string;
      spent: Money;
      budget: Money;
      ccy: string;
      through: Day | null;
      estimated: boolean;
    }
  | {
      key: string;
      kind: "balance_overdue";
      level: "warn";
      holding_id: string;
      name: string;
      reason: "overdue" | "no_balance";
      last_entry: Day | null;
    }
  | {
      key: string;
      kind: "personal_budget";
      level: "crit" | "warn";
      percent: Percent;
      spent: Money;
      budget: Money;
      ccy: string;
      month: Month;
    }
  | {
      key: string;
      kind: "review";
      level: "info";
      total: number;
      uncategorised: number;
      duplicates: number;
      month: Month;
    }
  | {
      key: string;
      kind: "budget_watch";
      level: "info";
      provider: string;
      name: string;
      percent: Percent;
      projected_percent: Percent;
      month_end: Day;
    }
  | {
      key: string;
      kind: "activity_unavailable";
      level: "info";
    };

export interface WealthExclude {
  holding_id: string;
  name: string;
  reason: "price_missing" | "no_balance" | "fx_missing";
}

export interface TodayResponse extends Envelope {
  assets: null | {
    ccy: "SGD";
    total: Money | null;
    partial: boolean;
    excludes: WealthExclude[];
    change_day: { since: Day; amount: Money } | null;
    change_month: { since: Day; amount: Money } | null;
    trend: { from: Day; values: (Money | null)[] };
  };
  work: null | {
    ccy: "USD";
    month: Month;
    spent: Money | null;
    budget: Money | null;
    percent: Percent | null;
    coverage: Coverage;
    trend: { from: Day; values: (Money | null)[] };
  };
  personal: null | {
    ccy: "SGD";
    month: Month;
    state: "covered" | "partial" | "manual_only" | "empty";
    spent: Money | null;
    budget: Money | null;
    percent: Percent | null;
    through: Day | null;
    compared: { days: number; current: Money; previous: Money } | null;
    later: Money | null;
    daily: { from: Day; values: (Money | null)[] };
  };
  pace: null | {
    personal: Pace | null;
    work: Pace | null;
  };
  attention: Attention[] | null;
  shipped: null | {
    state: "ok" | "not_configured";
    through: Millis | null;
    yesterday: ShipCounts | null;
    last7: ShipCounts | null;
    daily: { day: Day; commits: number | null; state: DayState }[];
  };
  review: ReviewSummary | null;
}

export interface Stat {
  value: number | null;
  previous: number | null;
}

export interface Repo {
  id: string;
  name: string;
  slot: 1 | 2 | 3 | 4 | 5 | null;
}

export interface Run {
  id: string;
  repo: string;
  repo_name: string;
  workflow: string;
  run_number: number;
  result: "passed" | "failed" | "cancelled";
  timed_out: boolean;
  duration_s: number | null;
  finished_at: Millis;
  url: string | null;
}

export interface PullRequest {
  id: string;
  repo: string;
  repo_name: string;
  number: number;
  title: string;
  state: "open" | "merged" | "closed";
  opened_on: Day;
  merged_on: Day | null;
  closed_on: Day | null;
  reviewed: boolean;
  url: string | null;
}

export interface ActivityRepositoryRow {
  repo: string;
  name: string;
  slot: number | null;
  commits: number | null;
  additions: number | null;
  deletions: number | null;
  prs_merged: number | null;
  reviews: number | null;
  ci_pass_rate: Percent | null;
  median_run_s: number | null;
  last_commit: Day | null;
}

export interface ActivityResponse extends Envelope {
  state: "ok" | "not_configured";
  range: {
    token: string;
    days: number;
    from: Day;
    to: Day;
    previous_from: Day;
    previous_to: Day;
  } | null;
  repos: Repo[];
  repo: string | null;
  summary: null | {
    commits: Stat;
    prs_merged: Stat;
    reviews: Stat;
    ci_pass_rate: Stat;
    streak: {
      current: number | null;
      current_unconfirmed: boolean;
      longest: number | null;
      longest_or_more: boolean;
    };
  };
  heatmap: null | {
    from: Day;
    to: Day;
    total: number | null;
    uncovered_days: number;
    commits: (number | null)[];
    states: DayState[];
  };
  daily: null | {
    days: Day[];
    states: DayState[];
    series: { repo: string; name: string; slot: number | null; commits: (number | null)[] }[];
  };
  repositories: ActivityRepositoryRow[] | null;
  pull_requests: null | {
    state: "ok" | "incomplete";
    opened: number | null;
    reviewed: number | null;
    merged: number | null;
    merged_without_review: number | null;
    closed_unmerged: number | null;
    still_open: number | null;
    merged_in_range: number | null;
    merged_opened_earlier: number | null;
  };
  reviews_by_repo: null | { repo: string; name: string; slot: number | null; reviews: number | null }[];
  ci: null | {
    state: "ok" | "no_runs" | "partial_coverage" | "no_coverage";
    passed: number | null;
    failed: number | null;
    pass_rate: Percent | null;
    days: Day[];
    pass_rate_daily: (Percent | null)[];
    passed_daily: (number | null)[];
    failed_daily: (number | null)[];
  };
  latest_runs: Run[] | null;
}

export interface ActivityDayResponse extends Envelope {
  day: Day;
  repo: string | null;
  state: DayState;
  commits: number | null;
  reviews: number | null;
  ci_passed: number | null;
  ci_failed: number | null;
  by_repo: { repo: string; name: string; slot: number | null; commits: number }[];
  pull_requests: PullRequest[];
  runs: Run[];
  lists_complete: boolean;
}

export interface ActivityRepoResponse extends Envelope {
  repo: string;
  range: { from: Day; to: Day };
  pull_requests: PullRequest[];
  failed_runs: Run[];
  lists_complete: boolean;
}

export interface ProviderPart {
  id: string;
  name: string;
  spent: Money | null;
  share: Share | null;
  usage: { value: Rate; unit: string; kind: "sum" | "level" } | null;
  charged_on: Day | null;
  due: { on: Day; amount: Money } | null;
  previous: Money | null;
  change_percent: Percent | null;
}

export interface Provider {
  id: string;
  name: string;
  slot: 1 | 2 | 3 | 4 | 5 | 6;
  status: Status;
  flags: Flag[];
  note: string | null;
  error: Source["error"];
  last_success_at: Millis | null;
  next_attempt_at: Millis | null;
  spent: Money | null;
  budget: Money | null;
  percent: Percent | null;
  budget_state: "on_track" | "near" | "at" | "over" | "incomplete" | "no_budget" | "unknown";
  through: Day | null;
  settled_days: number;
  projection: Money | null;
  part_label: "model" | "service" | "bill";
  usage_label: "tokens" | "usage" | "charged";
  parts: ProviderPart[];
  previous: { from: Day; to: Day; amount: Money | null };
  change_percent: Percent | null;
}

export interface WorkResponse extends Envelope {
  month: {
    id: Month;
    ccy: "USD";
    from: Day;
    through: Day;
    days_in_month: number;
    spent: Money | null;
    budget: Money | null;
    percent: Percent | null;
    left: Money | null;
    projection: null | { amount: Money; percent: Percent | null; partial: boolean };
    previous: { from: Day; to: Day; amount: Money | null };
    cost_per_merged_pr: {
      amount: Money | null;
      merged_prs: number | null;
      reason: "ok" | "no_merges" | "no_github" | "incomplete";
    };
    fx: null | { pair: "USD/SGD"; rate: Rate; day: Day; converted: Money; indicative: true };
    coverage: Coverage;
  };
  providers: Provider[];
  daily: {
    range: { token: string; from: Day; to: Day };
    include_fixed: boolean;
    days: Day[];
    total: Money | null;
    coverage: Coverage;
    series: { provider: string; name: string; slot: number; values: (Money | null)[]; states: DayState[] }[];
  };
}

export type TxFlow = "spend" | "refund" | "income" | "transfer" | "work";

export interface Tx {
  id: string;
  version: number;
  account: string;
  day: Day;
  merchant: string;
  description: string;
  amount: Money;
  ccy: string;
  flow: TxFlow;
  category: string | null;
  category_source: null | { by: "manual" | "bank" } | { by: "rule"; pattern: string };
  origin: "csv" | "manual";
  provisional: boolean;
  duplicate_of: string | null;
  counted: boolean;
  note: string;
}

export interface PersonalCoverage {
  ranges: { from: Day; to: Day }[];
  through: Day | null;
  last_row: Day | null;
  accounts: { account: string; through: Day | null; rows_only: boolean }[];
}

export interface PersonalSubscriptions {
  state: "ok" | "need_history";
  monthly_total: Money | null;
  items: {
    merchant: string;
    merchant_key: string;
    amount: Money;
    delta: Money | null;
    last_charged: Day;
    next_expected: Day;
  }[];
  candidate: null | { merchant: string; merchant_key: string; amount: Money; charges: Day[] };
  decided: null | { merchant: string; merchant_key: string; decision: "confirmed" | "dismissed" };
}

export interface PersonalResponse extends Envelope {
  months: Month[];
  month: Month;
  ccy: "SGD";
  state: "covered" | "partial" | "manual_only" | "empty";
  coverage: PersonalCoverage;
  summary: {
    spent: Money | null;
    budget: Money | null;
    percent: Percent | null;
    compared: null | { days: number; current: Money; previous: Money; previous_month: Month };
    later: Money | null;
    income: Money | null;
    after_spending: Money | null;
    income_recorded: Money | null;
  };
  review: {
    total_all_months: number;
    in_month: number;
    next_month: Month | null;
    items: ({ kind: "uncategorised"; tx: Tx } | { kind: "duplicate"; tx: Tx; original: Tx })[];
  };
  categories: { name: string; spent: Money; previous: Money | null; matched: Money | null; refund: boolean }[];
  subscriptions: PersonalSubscriptions;
  category_options: string[];
  merchants_recent: string[];
  accounts: string[];
  transactions: Tx[];
}

export interface RulePreviewResponse {
  pattern: string;
  matches: Tx[];
  preview: string;
}

export interface TransactionWriteResponse {
  tx: Tx;
  possible_duplicate: boolean;
  review_total: number;
}

export interface CategoryWriteResponse {
  tx: Tx;
  rule_applied_to: number;
  review_total: number;
}

export interface DuplicateWriteResponse {
  kept: Tx[];
  review_total: number;
}

export interface SubscriptionWriteResponse {
  subscriptions: PersonalSubscriptions;
  review_total: number;
}

export interface ImportPreviewItem {
  line: number;
  result: "new" | "new_manual_match" | "duplicate" | "rejected";
  day: Day | null;
  merchant: string | null;
  amount: Money | null;
  flow: TxFlow | null;
  category: string | null;
  rule: { id: string; pattern: string } | null;
  manual_match: string | null;
  reason: string | null;
}

export interface ImportPreview {
  file_name: string;
  account: string;
  sha256: string;
  parser: "dbs-v1";
  preview: string;
  rows: number;
  new: number;
  duplicate: number;
  rejected: number;
  period: { from: Day; to: Day } | null;
  period_certified: boolean;
  warning: "rejected_rows" | null;
  coverage_after: { month: Month; through: Day | null }[];
  rows_from: Day | null;
  rows_to: Day | null;
  items: ImportPreviewItem[];
}

export interface ImportConfirmResponse {
  batch_id: string | number;
  rows_new: number;
  rows_duplicate: number;
  rows_rejected: number;
  period_certified: boolean;
  warning: "rejected_rows" | null;
  coverage: PersonalCoverage | null;
  review_total: number;
}

export interface Change {
  since: Day | null;
  amount: Money | null;
  percent: string | null;
}

export interface Holding {
  id: string;
  name: string;
  class: string;
  ccy: string;
  liquid: boolean;
  kind: "manual" | "market";
  opened_on: Day;
  value: Money | null;
  native_value: Money | null;
  share: Share | null;
  state: "ok" | "price_missing" | "no_balance" | "fx_missing";
  quantity: Rate | null;
  unit_price: Rate | null;
  price_day: Day | null;
  price_source: "manual" | "yahoo" | "coingecko" | null;
  price_configured: "manual" | "yahoo" | "coingecko" | null;
  cost: Money | null;
  pl: { amount: Money; percent: string | null } | null;
  overdue: { days: number } | null;
  history: { day: Day; value: Rate }[];
  last_good: { day: Day; unit_price: Rate } | null;
}

export interface WealthResponse extends Envelope {
  state: "ok" | "not_configured";
  ccy: "SGD" | "USD";
  scope: "all" | "liquid";
  total: Money | null;
  partial: boolean;
  excludes: WealthExclude[];
  other_ccy: { ccy: string; total: Money | null } | null;
  fx: { pair: "USD/SGD"; rate: Rate; day: Day } | null;
  excluded_illiquid: Money | null;
  changes: { day: Change; month: Change; year: Change } | null;
  allocation: {
    class: string;
    name: string;
    slot: number;
    value: Money;
    share: Share | null;
    holdings: { holding_id: string; name: string; account: string; value: Money | null }[];
  }[];
  series: {
    range: { token: string; from: Day; to: Day };
    days: Day[];
    values: (Money | null)[];
    states: ("ok" | "live" | "partial" | "missing")[];
    fx: (Rate | null)[];
    fx_day: (Day | null)[];
    manual_updates: { day: Day; holdings: string[] }[];
  } | null;
  accounts: { name: string; value: Money | null; partial: boolean; holdings: Holding[] }[];
  manual_holdings: {
    holding_id: string;
    name: string;
    ccy: string;
    min_day: Day;
    latest: { day: Day; amount: Money } | null;
  }[];
  attributions: string[];
}

export interface WealthWriteResponse {
  holding: Holding;
}
