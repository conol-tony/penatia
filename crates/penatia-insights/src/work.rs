//! Pure Spending · Work view calculations, projections, fixed-bill 3-case
//! handling, cost per merged PR, indicative FX, and Today Work/Pace blocks
//! (Contract §2.3 & §8.4).

use std::collections::{BTreeMap, HashMap};

use crate::dates::{Day, Month};
use crate::money::{
    Decimal, Money, change_percent, convert_money, div_round_half_up, ratio_percent,
};
use crate::shares::distribute_shares;
use crate::status::{CoverageRow, DayClass, DayClassification, build_coverage, classify_day};
use crate::types::{
    Attention, AttentionLevel, BudgetAlertState, BudgetState, CostPerMergedPr, CostPerPrReason,
    DayBasis, Envelope, FixedDue, MoneyTrend, Pace, PaceMonth, PartLabel, PartUsage,
    PreviousAmount, Provider, ProviderPart, Source, Status, TodayWork, TokenRange, UsageKind,
    UsageLabel, WorkDaily, WorkDailySeries, WorkFx, WorkMonth, WorkProjection, WorkResponse,
};

pub const WORK_PROVIDERS: [(&str, u8, PartLabel, UsageLabel); 5] = [
    ("anthropic", 1, PartLabel::Model, UsageLabel::Tokens),
    ("openai", 2, PartLabel::Model, UsageLabel::Tokens),
    ("openrouter", 3, PartLabel::Model, UsageLabel::Tokens),
    ("aws", 4, PartLabel::Service, UsageLabel::Usage),
    ("fixed", 5, PartLabel::Bill, UsageLabel::Charged),
];

/// Raw observation row for a work source.
#[derive(Clone, Debug)]
pub struct WorkObsRow {
    pub source: String,
    pub metric: String, // "cost" | "usage" | "level"
    pub entity: String,
    pub day: Day,
    pub value_text: String,
    pub unit: String,
    pub estimated: bool,
}

/// Scheduled bill charge returned by `activity.bill_schedule(from, to)`.
#[derive(Clone, Debug)]
pub struct ScheduledBill {
    pub bill_id: String,
    pub name: String,
    pub day: Day,
    pub amount: Money,
}

/// Latest usable USD/SGD FX rate (within 5 days).
#[derive(Clone, Debug)]
pub struct FxRate {
    pub day: Day,
    pub rate_text: String,
    pub rate: Decimal,
}

/// All database facts needed to compute Work, TodayWork, and Work Pace.
#[derive(Clone, Debug)]
pub struct WorkFacts {
    pub sources: Vec<(Source, i32)>, // (derived Source, lag_s) for the 5 work providers
    pub coverage: HashMap<(String, Day), CoverageRow>,
    pub observations: Vec<WorkObsRow>,
    /// Current-month budget per provider id (`None` if no budget row or amount IS NULL).
    pub budgets: HashMap<String, Option<Money>>,
    /// Scheduled bills across the entire queried span (previous month + daily range + current month end).
    pub scheduled_bills: Vec<ScheduledBill>,
    /// Latest FX rate within 5 days of today (local), if any.
    pub latest_fx: Option<FxRate>,
    /// GitHub status (`NotConfigured` vs configured) and month merged PR count if all days 1..=today covered.
    pub github_configured: bool,
    pub github_month_merged_prs: Option<i64>,
}

/// Resolve `GET /spending/work` daily range (`mtd`, `7d`, `30d`, `90d`).
pub fn resolve_work_range(token: &str, today_utc: Day) -> Option<TokenRange> {
    let from = match token {
        "mtd" => today_utc.month().first_day(),
        "7d" => today_utc.sub_days(6),
        "30d" => today_utc.sub_days(29),
        "90d" => today_utc.sub_days(89),
        _ => return None,
    };
    Some(TokenRange {
        token: token.to_owned(),
        from,
        to: today_utc,
    })
}

/// Compute `BudgetState` on unrounded amounts (§2.3 Work).
pub fn compute_budget_state(
    spent: Option<Money>,
    budget: Option<Money>,
    source_incomplete_or_gap: bool,
) -> BudgetState {
    let Some(s) = spent else {
        return BudgetState::Unknown;
    };
    let Some(b) = budget else {
        return BudgetState::NoBudget;
    };
    if !b.is_positive() {
        return BudgetState::NoBudget;
    }
    if s > b {
        return BudgetState::Over;
    }
    if s == b {
        return BudgetState::At;
    }
    if source_incomplete_or_gap {
        return BudgetState::Incomplete;
    }
    // Unrounded 80% threshold: s * 5 >= b * 4
    if i128::from(s.cents()) * 5 >= i128::from(b.cents()) * 4 {
        BudgetState::Near
    } else {
        BudgetState::OnTrack
    }
}

/// Compute the full `WorkResponse`, plus reusable `TodayWork`, `Pace`, and
/// work-related `Attention` items.
pub struct WorkComputed {
    pub response: WorkResponse,
    pub today_work: TodayWork,
    pub pace: Option<Pace>,
    pub budget_attentions: Vec<Attention>,
}

fn checked_add_cents(a: i64, b: i64) -> Result<i64, String> {
    a.checked_add(b).ok_or_else(|| "money overflow".to_owned())
}

pub fn compute_work(
    facts: &WorkFacts,
    envelope: Envelope,
    today_utc: Day,
    daily_range_token: &str,
    include_fixed: bool,
) -> Result<WorkComputed, String> {
    let daily_range = resolve_work_range(daily_range_token, today_utc)
        .ok_or_else(|| "invalid range".to_owned())?;

    let cur_month = today_utc.month();
    let m_first = cur_month.first_day();
    let m_last = cur_month.last_day();
    let days_in_month = cur_month.days_in_month();
    let mtd_days = Day::range_inclusive(m_first, today_utc);

    let prev_month = cur_month.prev();
    let prev_first = prev_month.first_day();
    let prev_dom = today_utc.day().min(prev_month.days_in_month());
    let prev_to =
        Day::from_ymd(prev_month.year, prev_month.month, prev_dom).map_err(|e| e.to_owned())?;
    let prev_days = Day::range_inclusive(prev_first, prev_to);

    // Index sources and ensure all five work sources exist without panicking (Fable minor 19)
    let mut source_map: HashMap<&str, (&Source, i32)> = HashMap::new();
    for (s, lag) in &facts.sources {
        source_map.insert(s.id.as_str(), (s, *lag));
    }
    for &(pid, _, _, _) in &WORK_PROVIDERS {
        if !source_map.contains_key(pid) {
            return Err(format!("missing work source {pid}"));
        }
    }

    // Index cost observations strictly: parse errors propagate instead of silently dropping (Finding 10)
    type CostObsList<'a> = Vec<(&'a str, Money, bool)>;
    let mut costs_by_src_day: HashMap<(&str, Day), CostObsList<'_>> = HashMap::new();
    let mut posted_fixed: HashMap<(&str, Day), Money> = HashMap::new();

    for obs in &facts.observations {
        if obs.metric == "cost" {
            let m = Money::parse_sql(&obs.value_text).map_err(|e| {
                format!(
                    "invalid cost observation for {}/{}: {e}",
                    obs.source, obs.entity
                )
            })?;
            costs_by_src_day
                .entry((obs.source.as_str(), obs.day))
                .or_default()
                .push((obs.entity.as_str(), m, obs.estimated));
            if obs.source == "fixed" {
                posted_fixed.insert((obs.entity.as_str(), obs.day), m);
            }
        }
    }

    // Index scheduled bills by day for §2.2 fixed completeness verification
    let mut sched_by_day: HashMap<Day, Vec<&ScheduledBill>> = HashMap::new();
    for sb in &facts.scheduled_bills {
        sched_by_day.entry(sb.day).or_default().push(sb);
    }

    // Helper: classify (source_id, day) respecting fixed schedule completeness (§2.2)
    // Derive obs_estimated strictly from that day's stored observations (Finding 9 / Fable 7).
    let classify_work_day = |src_id: &str, day: Day| -> Result<DayClassification, String> {
        let &(src, lag_s) = source_map
            .get(src_id)
            .ok_or_else(|| format!("missing work source {src_id}"))?;
        let cov = facts.coverage.get(&(src_id.to_owned(), day)).copied();
        let obs_estimated = costs_by_src_day
            .get(&(src_id, day))
            .is_some_and(|v| v.iter().any(|(_, _, est)| *est));
        let mut effective_incomplete = false;
        if src_id == "fixed"
            && day <= today_utc
            && cov.is_some()
            && let Some(due_list) = sched_by_day.get(&day)
            && due_list
                .iter()
                .any(|sb| !posted_fixed.contains_key(&(sb.bill_id.as_str(), day)))
        {
            effective_incomplete = true;
        }
        Ok(classify_day(
            src,
            lag_s,
            today_utc,
            day,
            cov,
            obs_estimated,
            effective_incomplete,
        ))
    };

    // Index usage/level observations in current month ONLY for included days (Finding 9)
    let mut usage_cur_month: HashMap<(&str, &str), Vec<&WorkObsRow>> = HashMap::new();
    for obs in &facts.observations {
        if matches!(obs.metric.as_str(), "usage" | "level")
            && obs.day >= m_first
            && obs.day <= today_utc
            && source_map.contains_key(obs.source.as_str())
            && classify_work_day(&obs.source, obs.day)?.include_stored_value
        {
            usage_cur_month
                .entry((obs.source.as_str(), obs.entity.as_str()))
                .or_default()
                .push(obs);
        }
    }

    // Helper: day total for (src_id, day) under precedence rules with checked arithmetic
    let day_cost =
        |src_id: &str, day: Day, cls: DayClassification| -> Result<Option<Money>, String> {
            if !cls.include_stored_value {
                return Ok(None);
            }
            match costs_by_src_day.get(&(src_id, day)) {
                Some(rows) if !rows.is_empty() => {
                    let mut sum: i64 = 0;
                    for &(_, m, _) in rows {
                        sum = checked_add_cents(sum, m.cents())?;
                    }
                    Ok(Some(Money(sum)))
                }
                _ => Ok(cls.absent_is_zero.then_some(Money::ZERO)),
            }
        };

    // Build per-provider MTD, previous, projection, parts
    let mut providers = Vec::with_capacity(WORK_PROVIDERS.len());
    let mut month_cov_inputs: Vec<(&Source, Vec<(Day, DayClassification)>)> = Vec::new();
    let mut prev_has_any_gap = false;
    let mut any_prev_measured = false;
    let mut any_configured = false;
    let mut all_configured_have_budget = true;
    let mut total_budget_cents: i64 = 0;

    let mut month_spent_cents: i64 = 0;
    let mut any_month_spent = false;
    let mut prev_month_total_cents: i64 = 0;
    let mut any_prev_month_spent = false;

    let mut usage_proj_sum_cents: i64 = 0;
    let mut any_usage_proj = false;
    let mut any_configured_proj_null = false;
    let mut fixed_proj_cents: Option<i64> = None;

    let mut budget_attentions = Vec::new();

    for &(pid, slot, part_label, usage_label) in &WORK_PROVIDERS {
        let &(src, _) = source_map
            .get(pid)
            .ok_or_else(|| format!("missing work source {pid}"))?;
        let configured = src.status != Status::NotConfigured;
        if configured {
            any_configured = true;
        }
        let budget = facts.budgets.get(pid).copied().flatten();
        if configured {
            match budget {
                Some(b) => total_budget_cents = checked_add_cents(total_budget_cents, b.cents())?,
                None => all_configured_have_budget = false,
            }
        }

        let mut cur_day_classes = Vec::with_capacity(mtd_days.len());
        for &d in &mtd_days {
            cur_day_classes.push((d, classify_work_day(pid, d)?));
        }
        let mut prev_day_classes = Vec::with_capacity(prev_days.len());
        for &d in &prev_days {
            let cls = classify_work_day(pid, d)?;
            if day_cost(pid, d, cls)?.is_some() {
                any_prev_measured = true;
            }
            prev_day_classes.push((d, cls));
        }

        let cur_has_gap = cur_day_classes
            .iter()
            .any(|(_, c)| matches!(c.class, DayClass::Gap(_)));
        let prev_has_gap = prev_day_classes
            .iter()
            .any(|(_, c)| matches!(c.class, DayClass::Gap(_)));
        if prev_has_gap || cur_has_gap {
            prev_has_any_gap = true;
        }

        // Previous period total for this provider
        let prev_amount = if !configured || cur_has_gap || prev_has_gap {
            None
        } else {
            let mut s = 0_i64;
            let mut any = false;
            for &(d, c) in &prev_day_classes {
                if let Some(m) = day_cost(pid, d, c)? {
                    s = checked_add_cents(s, m.cents())?;
                    any = true;
                }
            }
            any.then_some(Money(s))
        };
        if let Some(pa) = prev_amount {
            prev_month_total_cents = checked_add_cents(prev_month_total_cents, pa.cents())?;
            any_prev_month_spent = true;
        }

        // Compute provider spent, settled_days, projection, parts
        let (prov_spent, settled_days, prov_proj, parts) = if pid == "fixed" {
            let month_bills: Vec<&ScheduledBill> = facts
                .scheduled_bills
                .iter()
                .filter(|b| b.day >= m_first && b.day <= m_last)
                .collect();

            // Previous-month posted amounts by bill_id
            let mut prev_by_bill: HashMap<&str, i64> = HashMap::new();
            if !cur_has_gap && !prev_has_gap && configured {
                for &(d, c) in &prev_day_classes {
                    if c.include_stored_value
                        && let Some(rows) = costs_by_src_day.get(&("fixed", d))
                    {
                        for (ent, m, _) in rows {
                            let entry = prev_by_bill.entry(*ent).or_default();
                            *entry = checked_add_cents(*entry, m.cents())?;
                        }
                    }
                }
            }

            let mut raw_parts: Vec<ProviderPart> = Vec::new();
            let mut posted_sum: i64 = 0;
            let mut any_posted = false;
            let mut all_future = true;
            let mut all_null = true;

            for sb in &month_bills {
                // Respect source configured flag and day classification (Finding 9)
                let (p_spent, charged_on, due) = if !configured {
                    all_future = false;
                    (None, None, None)
                } else if sb.day > today_utc {
                    // Case 2: future charge date
                    all_null = false;
                    (
                        Some(Money::ZERO),
                        None,
                        Some(FixedDue {
                            on: sb.day,
                            amount: sb.amount,
                        }),
                    )
                } else {
                    let cls = classify_work_day("fixed", sb.day)?;
                    let posted = if cls.include_stored_value {
                        posted_fixed.get(&(sb.bill_id.as_str(), sb.day)).copied()
                    } else {
                        None
                    };
                    if let Some(amt) = posted {
                        // Case 1: posted this month on an included day
                        posted_sum = checked_add_cents(posted_sum, amt.cents())?;
                        any_posted = true;
                        all_future = false;
                        all_null = false;
                        (Some(amt), Some(sb.day), None)
                    } else {
                        // Case 3: due today or earlier, unposted or excluded
                        all_future = false;
                        (None, None, None)
                    }
                };

                let prev_bill_amt = if !configured || cur_has_gap || prev_has_gap {
                    None
                } else {
                    prev_by_bill.get(sb.bill_id.as_str()).copied().map(Money)
                };
                let chg = match (p_spent, prev_bill_amt) {
                    (Some(c), Some(p)) => {
                        change_percent(i128::from(c.cents()), i128::from(p.cents()))?
                    }
                    _ => None,
                };
                raw_parts.push(ProviderPart {
                    id: sb.bill_id.clone(),
                    name: sb.name.clone(),
                    spent: p_spent,
                    share: None,
                    usage: None,
                    charged_on,
                    due,
                    previous: prev_bill_amt,
                    change_percent: chg,
                });
            }

            // Sort fixed parts: spent desc (nulls last), due amount desc, name asc
            raw_parts.sort_by(|a, b| {
                let sa = a.spent.map(|m| m.cents());
                let sb = b.spent.map(|m| m.cents());
                sb.cmp(&sa)
                    .then_with(|| {
                        b.due
                            .as_ref()
                            .map(|d| d.amount.cents())
                            .cmp(&a.due.as_ref().map(|d| d.amount.cents()))
                    })
                    .then_with(|| a.name.cmp(&b.name))
            });

            // Assign shares over fixed parts
            let part_vals: Vec<Option<i64>> = raw_parts
                .iter()
                .map(|p| p.spent.map(|m| m.cents()))
                .collect();
            let shares = distribute_shares(&part_vals, 1000);
            for (p, sh) in raw_parts.iter_mut().zip(shares) {
                p.share = sh;
            }

            let fixed_spent = if !configured {
                None
            } else if !month_bills.is_empty() {
                if all_null {
                    None
                } else if any_posted {
                    Some(Money(posted_sum))
                } else if all_future && !cur_has_gap {
                    Some(Money::ZERO)
                } else {
                    None
                }
            } else {
                // No scheduled bills: standard §2.2 daily coverage
                let mut s = 0_i64;
                let mut any = false;
                for &(d, c) in &cur_day_classes {
                    if let Some(m) = day_cost("fixed", d, c)? {
                        s = checked_add_cents(s, m.cents())?;
                        any = true;
                    }
                }
                any.then_some(Money(s))
            };

            let settled = cur_day_classes
                .iter()
                .filter(|&&(d, c)| d < today_utc && matches!(c.class, DayClass::Covered { .. }))
                .count() as u8;

            let f_proj = if configured && today_utc.day() > 5 {
                let mut total_sched: i64 = 0;
                for b in &month_bills {
                    total_sched = checked_add_cents(total_sched, b.amount.cents())?;
                }
                fixed_proj_cents = Some(total_sched);
                Some(Money(total_sched))
            } else {
                if configured {
                    any_configured_proj_null = true;
                }
                None
            };

            (fixed_spent, settled, f_proj, raw_parts)
        } else {
            // Usage providers (anthropic, openai, openrouter, aws)
            let mut cur_by_entity: BTreeMap<String, i64> = BTreeMap::new();
            let mut prev_by_entity: BTreeMap<String, i64> = BTreeMap::new();
            let mut sum_cents: i64 = 0;
            let mut any_val = false;

            let mut closed_sum: i64 = 0;
            let mut settled: u8 = 0;

            for &(d, c) in &cur_day_classes {
                if let Some(m) = day_cost(pid, d, c)? {
                    sum_cents = checked_add_cents(sum_cents, m.cents())?;
                    any_val = true;
                    if d < today_utc && matches!(c.class, DayClass::Covered { .. }) {
                        closed_sum = checked_add_cents(closed_sum, m.cents())?;
                        settled += 1;
                    }
                }
                if c.include_stored_value
                    && let Some(rows) = costs_by_src_day.get(&(pid, d))
                {
                    for &(ent, m, _) in rows {
                        let entry = cur_by_entity.entry(ent.to_owned()).or_default();
                        *entry = checked_add_cents(*entry, m.cents())?;
                    }
                }
            }

            if configured && !cur_has_gap && !prev_has_gap {
                for &(d, c) in &prev_day_classes {
                    if c.include_stored_value
                        && let Some(rows) = costs_by_src_day.get(&(pid, d))
                    {
                        for &(ent, m, _) in rows {
                            let entry = prev_by_entity.entry(ent.to_owned()).or_default();
                            *entry = checked_add_cents(*entry, m.cents())?;
                        }
                    }
                }
            }

            let prov_spent = if configured && any_val {
                Some(Money(sum_cents))
            } else {
                None
            };

            let prov_proj = if configured && today_utc.day() > 5 && settled > 0 {
                let p_raw = div_round_half_up(
                    i128::from(closed_sum) * i128::from(days_in_month),
                    i128::from(settled),
                );
                let p_cents =
                    i64::try_from(p_raw).map_err(|_| "projection money overflow".to_owned())?;
                usage_proj_sum_cents = checked_add_cents(usage_proj_sum_cents, p_cents)?;
                any_usage_proj = true;
                Some(Money(p_cents))
            } else {
                if configured {
                    any_configured_proj_null = true;
                }
                None
            };

            // Build parts from all entities with current-month costs
            let mut part_entries: Vec<(String, Money)> = cur_by_entity
                .into_iter()
                .map(|(k, v)| (k, Money(v)))
                .collect();
            part_entries.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

            let vals_for_share: Vec<Option<i64>> =
                part_entries.iter().map(|(_, m)| Some(m.cents())).collect();
            let shares = distribute_shares(&vals_for_share, 1000);

            let mut parts = Vec::with_capacity(part_entries.len());
            for ((ent, m), sh) in part_entries.into_iter().zip(shares) {
                let usage = compute_part_usage(usage_cur_month.get(&(pid, ent.as_str())))?;
                let prev_ent = if !configured || cur_has_gap || prev_has_gap {
                    None
                } else {
                    Some(Money(prev_by_entity.get(&ent).copied().unwrap_or(0)))
                };
                let chg = match prev_ent {
                    Some(p) => change_percent(i128::from(m.cents()), i128::from(p.cents()))?,
                    None => None,
                };
                parts.push(ProviderPart {
                    id: ent.clone(),
                    name: ent,
                    spent: Some(m),
                    share: sh,
                    usage,
                    charged_on: None,
                    due: None,
                    previous: prev_ent,
                    change_percent: chg,
                });
            }

            (prov_spent, settled, prov_proj, parts)
        };

        if let Some(ps) = prov_spent {
            month_spent_cents = checked_add_cents(month_spent_cents, ps.cents())?;
            any_month_spent = true;
        }

        let prov_percent = match (prov_spent, budget) {
            (Some(s), Some(b)) => ratio_percent(i128::from(s.cents()), i128::from(b.cents()))?,
            _ => None,
        };
        let prov_incomplete = cur_has_gap || matches!(src.status, Status::Stale | Status::Error);
        let budget_state = compute_budget_state(prov_spent, budget, prov_incomplete);
        let prov_chg = match (prov_spent, prev_amount) {
            (Some(s), Some(p)) => change_percent(i128::from(s.cents()), i128::from(p.cents()))?,
            _ => None,
        };

        // Attention items from provider budgets (§2.3 Today)
        if let (Some(s), Some(b)) = (prov_spent, budget)
            && b.is_positive()
        {
            if s >= b {
                budget_attentions.push(Attention::Budget {
                    key: format!("budget:{pid}"),
                    level: AttentionLevel::Crit,
                    state: if s > b {
                        BudgetAlertState::Over
                    } else {
                        BudgetAlertState::At
                    },
                    provider: pid.to_owned(),
                    name: src.name.clone(),
                    spent: s,
                    budget: b,
                    ccy: "USD".to_owned(),
                    through: src.covered_through,
                    estimated: src.flags.contains(&crate::types::Flag::Estimated),
                });
            } else if let Some(proj) = prov_proj
                && i128::from(proj.cents()) * 5 >= i128::from(b.cents()) * 4
                && let (Some(pct), Some(proj_pct)) = (
                    prov_percent,
                    ratio_percent(i128::from(proj.cents()), i128::from(b.cents()))?,
                )
            {
                budget_attentions.push(Attention::BudgetWatch {
                    key: format!("budget:{pid}"),
                    level: AttentionLevel::Info,
                    provider: pid.to_owned(),
                    name: src.name.clone(),
                    percent: pct,
                    projected_percent: proj_pct,
                    month_end: m_last,
                });
            }
        }

        month_cov_inputs.push((src, cur_day_classes));

        providers.push(Provider {
            id: pid.to_owned(),
            name: src.name.clone(),
            slot,
            status: src.status,
            flags: src.flags.clone(),
            note: src.note.clone(),
            error: src.error.clone(),
            last_success_at: src.last_success_at,
            next_attempt_at: src.next_attempt_at,
            spent: prov_spent,
            budget,
            percent: prov_percent,
            budget_state,
            through: src.covered_through,
            settled_days,
            projection: prov_proj,
            part_label,
            usage_label,
            parts,
            previous: PreviousAmount {
                from: prev_first,
                to: prev_to,
                amount: prev_amount,
            },
            change_percent: prov_chg,
        });
    }

    // Build month coverage
    let cov_refs: Vec<(&Source, &[(Day, DayClassification)])> = month_cov_inputs
        .iter()
        .map(|(s, v)| (*s, v.as_slice()))
        .collect();
    let month_coverage = build_coverage(&cov_refs);

    let month_spent = any_month_spent.then_some(Money(month_spent_cents));
    let month_budget =
        (any_configured && all_configured_have_budget).then_some(Money(total_budget_cents));
    let month_percent = match (month_spent, month_budget) {
        (Some(s), Some(b)) => ratio_percent(i128::from(s.cents()), i128::from(b.cents()))?,
        _ => None,
    };
    let month_left = match (month_spent, month_budget) {
        (Some(s), Some(b)) => Some(
            b.checked_sub(s)
                .ok_or_else(|| "budget remaining overflow".to_owned())?,
        ),
        _ => None,
    };
    let month_projection = if any_usage_proj {
        let amt = Money(checked_add_cents(
            usage_proj_sum_cents,
            fixed_proj_cents.unwrap_or(0),
        )?);
        let pct = match month_budget {
            Some(b) => ratio_percent(i128::from(amt.cents()), i128::from(b.cents()))?,
            None => None,
        };
        Some(WorkProjection {
            amount: amt,
            percent: pct,
            partial: any_configured_proj_null,
        })
    } else {
        None
    };

    let month_prev_amount =
        if !month_coverage.excludes.is_empty() || prev_has_any_gap || !any_prev_month_spent {
            None
        } else {
            Some(Money(prev_month_total_cents))
        };

    // Cost per merged PR (§2.3 Work first-match order)
    let cost_per_merged_pr = if !facts.github_configured {
        CostPerMergedPr {
            amount: None,
            merged_prs: None,
            reason: CostPerPrReason::NoGithub,
        }
    } else if month_spent.is_none()
        || !month_coverage.excludes.is_empty()
        || facts.github_month_merged_prs.is_none()
    {
        CostPerMergedPr {
            amount: None,
            merged_prs: None,
            reason: CostPerPrReason::Incomplete,
        }
    } else {
        let merged = facts.github_month_merged_prs.unwrap();
        if merged == 0 {
            CostPerMergedPr {
                amount: None,
                merged_prs: Some(0),
                reason: CostPerPrReason::NoMerges,
            }
        } else {
            let spent = month_spent.unwrap();
            let per_pr = i64::try_from(div_round_half_up(
                i128::from(spent.cents()),
                i128::from(merged),
            ))
            .map(Money)
            .map_err(|_| "cost per pull request out of range".to_owned())?;
            CostPerMergedPr {
                amount: Some(per_pr),
                merged_prs: Some(merged),
                reason: CostPerPrReason::Ok,
            }
        }
    };

    // Indicative FX conversion (§2.3 Work)
    let fx = match (month_spent, &facts.latest_fx) {
        (Some(spent), Some(rate)) => {
            convert_money(spent, "USD", "SGD", Some(rate.rate))?.map(|converted| WorkFx {
                pair: "USD/SGD".to_owned(),
                rate: rate.rate_text.clone(),
                day: rate.day,
                converted,
                indicative: true,
            })
        }
        _ => None,
    };

    // Build daily series for requested range
    let daily_days = Day::range_inclusive(daily_range.from, daily_range.to);
    let mut daily_cov_inputs: Vec<(&Source, Vec<(Day, DayClassification)>)> = Vec::new();
    let mut daily_series = Vec::new();
    let mut daily_total_cents: i64 = 0;
    let mut any_daily_val = false;

    for &(pid, slot, _, _) in &WORK_PROVIDERS {
        if pid == "fixed" && !include_fixed {
            continue;
        }
        let &(src, _) = source_map
            .get(pid)
            .ok_or_else(|| format!("missing work source {pid}"))?;
        let mut classes = Vec::with_capacity(daily_days.len());
        for &d in &daily_days {
            classes.push((d, classify_work_day(pid, d)?));
        }
        let mut values = Vec::with_capacity(daily_days.len());
        let mut states = Vec::with_capacity(daily_days.len());
        let mut subtotal: Option<i64> = None;
        for &(d, c) in &classes {
            let val = day_cost(pid, d, c)?;
            if let Some(m) = val {
                subtotal = Some(checked_add_cents(subtotal.unwrap_or(0), m.cents())?);
            }
            values.push(val);
            states.push(c.state);
        }
        // §2.2 Totals: when bills were due in the range but none is known to be
        // posted, the empty days around them do not make the fixed spend zero.
        if pid == "fixed" {
            let any_due = facts
                .scheduled_bills
                .iter()
                .any(|b| b.day >= daily_range.from && b.day <= daily_range.to);
            let any_posted = classes.iter().any(|&(d, c)| {
                c.include_stored_value && costs_by_src_day.contains_key(&("fixed", d))
            });
            if any_due && !any_posted {
                subtotal = None;
            }
        }
        if let Some(cents) = subtotal {
            daily_total_cents = checked_add_cents(daily_total_cents, cents)?;
            any_daily_val = true;
        }
        daily_cov_inputs.push((src, classes));
        daily_series.push(WorkDailySeries {
            provider: pid.to_owned(),
            name: src.name.clone(),
            slot,
            values,
            states,
        });
    }
    let daily_cov_refs: Vec<(&Source, &[(Day, DayClassification)])> = daily_cov_inputs
        .iter()
        .map(|(s, v)| (*s, v.as_slice()))
        .collect();
    let daily_coverage = build_coverage(&daily_cov_refs);

    let daily = WorkDaily {
        range: daily_range,
        include_fixed,
        days: daily_days,
        total: any_daily_val.then_some(Money(daily_total_cents)),
        coverage: daily_coverage,
        series: daily_series,
    };

    // Build TodayWork trend (cumulative known spend per UTC day in current month)
    let mut trend_values = Vec::with_capacity(mtd_days.len());
    let mut running_cents: i64 = 0;
    for (idx, &d) in mtd_days.iter().enumerate() {
        let mut day_sum = 0_i64;
        let mut any_on_day = false;
        for (i, &(pid, _, _, _)) in WORK_PROVIDERS.iter().enumerate() {
            let cls = month_cov_inputs[i].1[idx].1;
            if let Some(m) = day_cost(pid, d, cls)? {
                day_sum = checked_add_cents(day_sum, m.cents())?;
                any_on_day = true;
            }
        }
        if any_on_day {
            running_cents = checked_add_cents(running_cents, day_sum)?;
            trend_values.push(Some(Money(running_cents)));
        } else {
            trend_values.push(None);
        }
    }

    let today_work = TodayWork {
        ccy: "USD".to_owned(),
        month: cur_month,
        spent: month_spent,
        budget: month_budget,
        percent: month_percent,
        coverage: month_coverage.clone(),
        trend: MoneyTrend {
            from: m_first,
            values: trend_values,
        },
    };

    // Build Work Pace for Today (§2.3 Today)
    let pace = build_work_pace(
        cur_month,
        prev_month,
        today_utc,
        any_month_spent,
        any_prev_measured,
        &month_cov_inputs,
        &month_coverage,
        &classify_work_day,
        &day_cost,
    )?;

    let month = WorkMonth {
        id: cur_month,
        ccy: "USD".to_owned(),
        from: m_first,
        through: today_utc,
        days_in_month,
        spent: month_spent,
        budget: month_budget,
        percent: month_percent,
        left: month_left,
        projection: month_projection,
        previous: PreviousAmount {
            from: prev_first,
            to: prev_to,
            amount: month_prev_amount,
        },
        cost_per_merged_pr,
        fx,
        coverage: month_coverage,
    };

    Ok(WorkComputed {
        response: WorkResponse {
            envelope,
            month,
            providers,
            daily,
        },
        today_work,
        pace,
        budget_attentions,
    })
}

#[allow(clippy::too_many_arguments, clippy::type_complexity)]
fn build_work_pace(
    cur_month: Month,
    prev_month: Month,
    today_utc: Day,
    any_month_spent: bool,
    any_prev_measured: bool,
    month_cov_inputs: &[(&Source, Vec<(Day, DayClassification)>)],
    month_coverage: &crate::types::Coverage,
    classify_work_day: &dyn Fn(&str, Day) -> Result<DayClassification, String>,
    day_cost: &dyn Fn(&str, Day, DayClassification) -> Result<Option<Money>, String>,
) -> Result<Option<Pace>, String> {
    let limit = today_utc.day();
    let cur_first = cur_month.first_day();
    let prev_first = prev_month.first_day();
    let prev_days_in_month = prev_month.days_in_month();

    let mut cur_cum = vec![None; 31];
    let mut cur_running: i64 = 0;
    let mut any_cur = false;
    let mut cur_broken = false;

    for dom in 1..=limit {
        if cur_broken {
            break;
        }
        let d = cur_first.add_days(i64::from(dom - 1));
        let idx = usize::from(dom - 1);
        let mut day_sum = 0_i64;
        let mut any_day = false;
        let mut day_gap = false;
        for (i, &(pid, _, _, _)) in WORK_PROVIDERS.iter().enumerate() {
            let cls = month_cov_inputs[i].1[idx].1;
            if matches!(cls.class, DayClass::Gap(_)) {
                day_gap = true;
            }
            if let Some(m) = day_cost(pid, d, cls)? {
                day_sum = checked_add_cents(day_sum, m.cents())?;
                any_day = true;
            }
        }
        if day_gap || !any_day {
            cur_broken = true;
        } else {
            cur_running = checked_add_cents(cur_running, day_sum)?;
            any_cur = true;
            cur_cum[idx] = Some(Money(cur_running));
        }
    }

    let mut prev_cum = vec![None; 31];
    let mut prev_running: i64 = 0;
    let mut any_prev = false;
    let mut prev_broken = false;
    let mut prev_measured_any = any_prev_measured;
    for dom in 1..=prev_days_in_month {
        let d = prev_first.add_days(i64::from(dom - 1));
        let idx = usize::from(dom - 1);
        let mut day_sum = 0_i64;
        let mut any_day = false;
        let mut day_gap = false;
        for &(pid, _, _, _) in &WORK_PROVIDERS {
            let cls = classify_work_day(pid, d)?;
            if matches!(cls.class, DayClass::Gap(_)) {
                day_gap = true;
            }
            if let Some(m) = day_cost(pid, d, cls)? {
                day_sum = checked_add_cents(day_sum, m.cents())?;
                any_day = true;
                prev_measured_any = true;
            }
        }
        if !prev_broken {
            if day_gap || !any_day {
                prev_broken = true;
            } else {
                prev_running = checked_add_cents(prev_running, day_sum)?;
                any_prev = true;
                prev_cum[idx] = Some(Money(prev_running));
            }
        }
    }

    // §2.3: pace.work is null only when nothing was measured in either month (Finding 16).
    if !any_cur && !any_prev && !any_month_spent && !prev_measured_any {
        return Ok(None);
    }

    let prev_idx = usize::from(limit.min(prev_days_in_month) - 1);
    let cur_idx = usize::from(limit - 1);
    let delta = match (cur_cum[cur_idx], prev_cum[prev_idx]) {
        (Some(c), Some(p)) if month_coverage.excludes.is_empty() => Some(
            c.checked_sub(p)
                .ok_or_else(|| "work pace delta overflow".to_owned())?,
        ),
        _ => None,
    };

    Ok(Some(Pace {
        ccy: "USD".to_owned(),
        basis: DayBasis::Utc,
        limit,
        current: PaceMonth {
            month: cur_month,
            cumulative: cur_cum,
        },
        previous: PaceMonth {
            month: prev_month,
            cumulative: prev_cum,
        },
        delta,
        coverage: month_coverage.clone(),
        later_excluded: false,
    }))
}

fn compute_part_usage(rows: Option<&Vec<&WorkObsRow>>) -> Result<Option<PartUsage>, String> {
    let Some(rows) = rows else {
        return Ok(None);
    };
    if rows.is_empty() {
        return Ok(None);
    }
    let first_metric = rows[0].metric.as_str();
    let first_unit = rows[0].unit.as_str();
    // Mixed units or mixed metric kinds -> usage: null (§2.3 Work)
    if rows
        .iter()
        .any(|r| r.metric != first_metric || r.unit != first_unit)
    {
        return Ok(None);
    }
    match first_metric {
        "usage" => {
            // Sum over the month's days using exact Decimal addition
            let mut max_scale = 0_u8;
            let mut parsed = Vec::with_capacity(rows.len());
            for r in rows {
                let d = Decimal::parse_sql(r.value_text.trim()).map_err(|e| {
                    format!(
                        "invalid usage observation for {}/{}: {e}",
                        r.source, r.entity
                    )
                })?;
                max_scale = max_scale.max(d.scale);
                parsed.push(d);
            }
            let mut total: i128 = 0;
            for d in parsed {
                let factor = crate::money::pow10(u32::from(max_scale - d.scale))
                    .map_err(|e| e.to_owned())?;
                let scaled = d
                    .mantissa
                    .checked_mul(factor)
                    .ok_or_else(|| "usage sum overflow".to_owned())?;
                total = total
                    .checked_add(scaled)
                    .ok_or_else(|| "usage sum overflow".to_owned())?;
            }
            Ok(Some(PartUsage {
                value: Decimal::new(total, max_scale).to_trimmed_string(),
                unit: first_unit.to_owned(),
                kind: UsageKind::Sum,
            }))
        }
        "level" => {
            // Latest stored value, never a sum
            let Some(latest) = rows.iter().max_by_key(|r| r.day) else {
                return Ok(None);
            };
            let d = Decimal::parse_sql(latest.value_text.trim()).map_err(|e| {
                format!(
                    "invalid level observation for {}/{}: {e}",
                    latest.source, latest.entity
                )
            })?;
            Ok(Some(PartUsage {
                value: d.to_trimmed_string(),
                unit: first_unit.to_owned(),
                kind: UsageKind::Level,
            }))
        }
        _ => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn budget_state_uses_unrounded_thresholds() {
        // 99.6% is Near, never At
        assert_eq!(
            compute_budget_state(Some(Money(9960)), Some(Money(10000)), false),
            BudgetState::Near
        );
        // Exact equal is At
        assert_eq!(
            compute_budget_state(Some(Money(10000)), Some(Money(10000)), false),
            BudgetState::At
        );
        // One cent over is Over, even when incomplete
        assert_eq!(
            compute_budget_state(Some(Money(10001)), Some(Money(10000)), true),
            BudgetState::Over
        );
        // Below budget when incomplete -> Incomplete
        assert_eq!(
            compute_budget_state(Some(Money(9500)), Some(Money(10000)), true),
            BudgetState::Incomplete
        );
        // No budget
        assert_eq!(
            compute_budget_state(Some(Money(500)), None, false),
            BudgetState::NoBudget
        );
        // Unknown spend
        assert_eq!(
            compute_budget_state(None, Some(Money(10000)), false),
            BudgetState::Unknown
        );
    }
}
