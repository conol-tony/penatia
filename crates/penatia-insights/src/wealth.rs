//! Pure Wealth view calculations: headline subtotal, exclusions, three change
//! anchors with 5-day walk-back, hierarchical allocation shares, series,
//! holdings, Today assets, and Wealth attention items (Contract §2.3 & §8.6).

use std::collections::{BTreeMap, BTreeSet, HashMap};

use crate::dates::Day;
use crate::money::{Decimal, Money, convert_money, signed_percent_tenths};
use crate::shares::{distribute_shares, distribute_tenths_raw, format_tenths};
use crate::types::{
    AllocationClass, AllocationHolding, Attention, AttentionLevel, BalanceOverdueReason,
    ConfigState, Envelope, Holding, HoldingExclude, HoldingExcludeReason, HoldingHistoryEntry,
    HoldingKind, HoldingOverdue, HoldingPl, HoldingState, LastGoodPrice, ManualHoldingOption,
    ManualLatest, ManualUpdateMarker, MoneyTrend, OtherCcyTotal, PriceSource, SeriesPointState,
    SimpleChange, TodayAssets, TokenRange, WealthAccountGroup, WealthCcy, WealthChange,
    WealthChanges, WealthFx, WealthResponse, WealthScope, WealthSeries,
};

/// Raw account row from `wealth.account`.
#[derive(Clone, Debug)]
pub struct AccountRow {
    pub id: String,
    pub name: String,
    pub sort: i32,
}

/// Raw holding row from `wealth.holding`.
#[derive(Clone, Debug)]
pub struct HoldingRow {
    pub id: String,
    pub account_id: String,
    pub name: String,
    pub class: String,
    pub ccy: String,
    pub liquid: bool,
    pub kind: HoldingKind,
    pub symbol: Option<String>,
    pub price_source: Option<PriceSource>,
    pub sort: i32,
    pub opened_on: Day,
    pub closed_on: Option<Day>,
}

/// Raw snapshot row from `wealth.snapshot`.
#[derive(Clone, Debug)]
pub struct SnapshotRow {
    pub day: Day,
    pub holding_id: String,
    pub value_native: Option<Money>,
    pub ccy: String,
    pub usd_sgd: Option<(String, Decimal)>,
    pub fx_day: Option<Day>,
    pub input_day: Option<Day>,
    pub state: String, // "ok" | "price_missing" | "no_balance"
}

/// Latest position row for a market holding as of today.
#[derive(Clone, Debug)]
pub struct PositionToday {
    pub quantity_text: String,
    pub cost_total: Option<Money>,
}

/// Raw valuation row from `wealth.valuation`.
#[derive(Clone, Debug)]
pub struct ValuationRow {
    pub subject: String,
    pub ccy: String,
    pub day: Day,
    pub source: PriceSource,
    pub value_text: String,
    pub fetched_at: i64,
}

/// All wealth facts loaded from the database.
#[derive(Clone, Debug)]
pub struct WealthFacts {
    pub accounts: Vec<AccountRow>,
    pub holdings: Vec<HoldingRow>,
    pub snapshots: Vec<SnapshotRow>,
    pub positions_today: HashMap<String, PositionToday>,
    pub valuations: Vec<ValuationRow>,
}

pub fn resolve_wealth_range(token: &str, today_local: Day) -> Option<TokenRange> {
    let from = match token {
        "7d" => today_local.sub_days(6),
        "30d" => today_local.sub_days(29),
        "90d" => today_local.sub_days(89),
        "12m" => today_local.sub_days(364),
        _ => return None,
    };
    Some(TokenRange {
        token: token.to_owned(),
        from,
        to: today_local,
    })
}

fn class_meta(class: &str) -> (&'static str, u8) {
    match class {
        "cash" => ("Cash", 1),
        "equities" => ("Equities", 2),
        "crypto" => ("Crypto", 3),
        "cpf" => ("CPF", 4),
        "property" => ("Property", 5),
        _ => ("Other", 6),
    }
}

/// Convert one snapshot row to `req_ccy`, returning `(HoldingState, Option<Money>)`.
fn eval_snapshot(snap: &SnapshotRow, req_ccy: WealthCcy) -> (HoldingState, Option<Money>) {
    match snap.state.as_str() {
        "no_balance" => (HoldingState::NoBalance, None),
        "price_missing" => (HoldingState::PriceMissing, None),
        "ok" => {
            let Some(native) = snap.value_native else {
                return (HoldingState::PriceMissing, None);
            };
            if snap.ccy == req_ccy.as_str() {
                (HoldingState::Ok, Some(native))
            } else {
                match snap
                    .usd_sgd
                    .as_ref()
                    .and_then(|(_, d)| convert_money(native, &snap.ccy, req_ccy.as_str(), Some(*d)))
                {
                    Some(v) => (HoldingState::Ok, Some(v)),
                    None => (HoldingState::FxMissing, None),
                }
            }
        }
        _ => (HoldingState::PriceMissing, None),
    }
}

/// Build `WealthResponse`, plus `TodayAssets` and Wealth `Attention` items.
pub struct WealthComputed {
    pub response: WealthResponse,
    pub today_assets: Option<TodayAssets>,
    pub holding_excludes_today: Vec<(String, String, HoldingExcludeReason)>,
    pub attentions: Vec<Attention>,
}

pub fn compute_wealth(
    facts: &WealthFacts,
    envelope: Envelope,
    today_local: Day,
    range_token: &str,
    ccy: WealthCcy,
    scope: WealthScope,
) -> Result<WealthComputed, String> {
    let range =
        resolve_wealth_range(range_token, today_local).ok_or_else(|| "invalid range".to_owned())?;

    // Check if any active holdings exist at all
    let active_holdings_all: Vec<&HoldingRow> = facts
        .holdings
        .iter()
        .filter(|h| h.opened_on <= today_local && h.closed_on.is_none_or(|c| today_local < c))
        .collect();

    if facts.holdings.is_empty() {
        return Ok(WealthComputed {
            response: WealthResponse {
                envelope,
                state: ConfigState::NotConfigured,
                ccy,
                scope,
                total: None,
                partial: false,
                excludes: Vec::new(),
                other_ccy: None,
                fx: None,
                excluded_illiquid: None,
                changes: None,
                allocation: Vec::new(),
                series: None,
                accounts: Vec::new(),
                manual_holdings: Vec::new(),
                attributions: Vec::new(),
            },
            today_assets: None,
            holding_excludes_today: Vec::new(),
            attentions: Vec::new(),
        });
    }

    // Index accounts by id and order holdings by (account.sort, holding.sort, holding.id)
    let mut acct_by_id: HashMap<&str, &AccountRow> = HashMap::new();
    for a in &facts.accounts {
        acct_by_id.insert(a.id.as_str(), a);
    }
    let mut ordered_holdings: Vec<&HoldingRow> = active_holdings_all;
    ordered_holdings.sort_by(|a, b| {
        let sa = acct_by_id
            .get(a.account_id.as_str())
            .map_or(i32::MAX, |x| x.sort);
        let sb = acct_by_id
            .get(b.account_id.as_str())
            .map_or(i32::MAX, |x| x.sort);
        sa.cmp(&sb)
            .then_with(|| a.sort.cmp(&b.sort))
            .then_with(|| a.id.cmp(&b.id))
    });

    let holding_by_id: HashMap<&str, &HoldingRow> =
        facts.holdings.iter().map(|h| (h.id.as_str(), h)).collect();

    // Index snapshots by day -> holding_id -> &SnapshotRow
    let mut snaps_by_day: HashMap<Day, HashMap<&str, &SnapshotRow>> = HashMap::new();
    for s in &facts.snapshots {
        snaps_by_day
            .entry(s.day)
            .or_default()
            .insert(s.holding_id.as_str(), s);
    }

    // Index valuations by (subject, ccy) -> Vec<&ValuationRow>
    let mut vals_by_subj: HashMap<(&str, &str), Vec<&ValuationRow>> = HashMap::new();
    for v in &facts.valuations {
        vals_by_subj
            .entry((v.subject.as_str(), v.ccy.as_str()))
            .or_default()
            .push(v);
    }

    // In-scope holdings that have a snapshot today (market holdings with qty=0 have none)
    let today_snaps = snaps_by_day.get(&today_local);
    let in_scope = |h: &HoldingRow| scope == WealthScope::All || h.liquid;

    // Evaluate a day's total in a given currency & scope:
    // returns (has_rows, complete_all_ok, known_total_opt, fx_opt)
    let eval_day = |day: Day,
                    eval_ccy: WealthCcy,
                    eval_scope: WealthScope|
     -> Result<(bool, bool, Option<Money>, Option<WealthFx>), String> {
        let Some(day_map) = snaps_by_day.get(&day) else {
            return Ok((false, false, None, None));
        };
        let mut any_row = false;
        let mut all_ok = true;
        let mut sum: i64 = 0;
        let mut any_val = false;
        let mut fx_out: Option<WealthFx> = None;

        for (&hid, &snap) in day_map {
            let Some(&h) = holding_by_id.get(hid) else {
                continue;
            };
            // Holding lifetime guard (Finding 15): exclude out-of-scope snapshots.
            if day < h.opened_on || h.closed_on.is_some_and(|c| day >= c) {
                continue;
            }
            if eval_scope == WealthScope::Liquid && !h.liquid {
                continue;
            }
            any_row = true;
            if fx_out.is_none()
                && let (Some((rate_text, _)), Some(fx_day)) = (&snap.usd_sgd, snap.fx_day)
            {
                fx_out = Some(WealthFx {
                    pair: "USD/SGD".to_owned(),
                    rate: rate_text.clone(),
                    day: fx_day,
                });
            }
            let (st, val) = eval_snapshot(snap, eval_ccy);
            if st != HoldingState::Ok {
                all_ok = false;
            }
            if let Some(m) = val {
                sum = sum
                    .checked_add(m.cents())
                    .ok_or_else(|| "wealth total overflow".to_owned())?;
                any_val = true;
            }
        }
        Ok((
            any_row,
            any_row && all_ok,
            any_val.then_some(Money(sum)),
            fx_out,
        ))
    };

    // Today's evaluated holdings (in requested scope & ccy)
    let mut excludes = Vec::new();
    let mut all_excludes_for_issues = Vec::new();
    let mut total_cents: i64 = 0;
    let mut any_valued = false;
    let mut fx_today: Option<WealthFx> = None;

    // Also compute illiquid known subtotal when scope == Liquid
    let mut illiquid_cents: i64 = 0;
    let mut any_illiquid_val = false;

    // Build Holding structs (without shares yet)
    let mut built_holdings: Vec<(&HoldingRow, Holding)> = Vec::new();
    let mut used_price_sources: BTreeSet<PriceSource> = BTreeSet::new();
    let mut attentions = Vec::new();

    for &h in &ordered_holdings {
        let snap_opt = today_snaps.and_then(|m| m.get(h.id.as_str()).copied());
        // Market holdings with no snapshot today (zero qty or no position yet) are not listed
        if h.kind == HoldingKind::Market && snap_opt.is_none() {
            continue;
        }
        let Some(snap) = snap_opt else {
            continue;
        };

        if fx_today.is_none()
            && let (Some((rate_text, _)), Some(fx_day)) = (&snap.usd_sgd, snap.fx_day)
        {
            fx_today = Some(WealthFx {
                pair: "USD/SGD".to_owned(),
                rate: rate_text.clone(),
                day: fx_day,
            });
        }

        // Issues & attention items (always evaluated across all active holdings, SGD)
        let (st_sgd, _) = eval_snapshot(snap, WealthCcy::Sgd);
        match st_sgd {
            HoldingState::PriceMissing => {
                all_excludes_for_issues.push((
                    h.id.clone(),
                    h.name.clone(),
                    HoldingExcludeReason::PriceMissing,
                ));
                attentions.push(Attention::PriceMissing {
                    key: format!("price:{}", h.id),
                    level: AttentionLevel::Warn,
                    holding_id: h.id.clone(),
                    name: h.name.clone(),
                });
            }
            HoldingState::NoBalance => {
                all_excludes_for_issues.push((
                    h.id.clone(),
                    h.name.clone(),
                    HoldingExcludeReason::NoBalance,
                ));
                attentions.push(Attention::BalanceOverdue {
                    key: format!("balance:{}", h.id),
                    level: AttentionLevel::Warn,
                    holding_id: h.id.clone(),
                    name: h.name.clone(),
                    reason: BalanceOverdueReason::NoBalance,
                    last_entry: None,
                });
            }
            HoldingState::FxMissing => {
                all_excludes_for_issues.push((
                    h.id.clone(),
                    h.name.clone(),
                    HoldingExcludeReason::FxMissing,
                ));
            }
            HoldingState::Ok => {}
        }

        // Overdue manual illiquid balance check
        let overdue = if h.kind == HoldingKind::Manual && !h.liquid {
            snap.input_day.and_then(|last_d| {
                let age = today_local.days_since(last_d);
                if age > 90 {
                    attentions.push(Attention::BalanceOverdue {
                        key: format!("balance:{}", h.id),
                        level: AttentionLevel::Warn,
                        holding_id: h.id.clone(),
                        name: h.name.clone(),
                        reason: BalanceOverdueReason::Overdue,
                        last_entry: Some(last_d),
                    });
                    Some(HoldingOverdue { days: age })
                } else {
                    None
                }
            })
        } else {
            None
        };

        let (state, value) = eval_snapshot(snap, ccy);
        if !in_scope(h) {
            if !h.liquid
                && let Some(m) = value
            {
                illiquid_cents = illiquid_cents
                    .checked_add(m.cents())
                    .ok_or_else(|| "illiquid total overflow".to_owned())?;
                any_illiquid_val = true;
            }
            continue;
        }

        if let Some(m) = value {
            total_cents = total_cents
                .checked_add(m.cents())
                .ok_or_else(|| "wealth total overflow".to_owned())?;
            any_valued = true;
        } else {
            let reason = match state {
                HoldingState::PriceMissing => HoldingExcludeReason::PriceMissing,
                HoldingState::NoBalance => HoldingExcludeReason::NoBalance,
                HoldingState::FxMissing | HoldingState::Ok => HoldingExcludeReason::FxMissing,
            };
            excludes.push(HoldingExclude {
                holding_id: h.id.clone(),
                name: h.name.clone(),
                reason,
            });
        }

        let holding = build_single_holding(
            h,
            snap,
            state,
            value,
            overdue,
            facts.positions_today.get(&h.id),
            &vals_by_subj,
            today_local,
        )?;
        if let Some(ps) = holding.price_source {
            used_price_sources.insert(ps);
        }
        built_holdings.push((h, holding));
    }

    let total = any_valued.then_some(Money(total_cents));
    let partial = !excludes.is_empty();

    // Hierarchical shares: class shares first, then each class's tenths across its valued holdings
    let mut class_groups: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    for (idx, (h, _)) in built_holdings.iter().enumerate() {
        class_groups.entry(h.class.clone()).or_default().push(idx);
    }
    struct RawClass {
        class: String,
        name: &'static str,
        slot: u8,
        value: Money,
        indices: Vec<usize>,
    }
    let mut raw_classes: Vec<RawClass> = Vec::new();
    for (cls, indices) in class_groups {
        let mut sum: i64 = 0;
        for &i in &indices {
            if let Some(m) = built_holdings[i].1.value {
                sum = sum
                    .checked_add(m.cents())
                    .ok_or_else(|| "allocation sum overflow".to_owned())?;
            }
        }
        if sum > 0 {
            let (cname, cslot) = class_meta(&cls);
            raw_classes.push(RawClass {
                class: cls,
                name: cname,
                slot: cslot,
                value: Money(sum),
                indices,
            });
        }
    }
    raw_classes.sort_by(|a, b| b.value.cmp(&a.value).then_with(|| a.slot.cmp(&b.slot)));

    let class_vals: Vec<Option<i64>> = raw_classes.iter().map(|c| Some(c.value.cents())).collect();
    let class_tenths = distribute_tenths_raw(&class_vals, 1000);

    let mut allocation = Vec::with_capacity(raw_classes.len());
    for (rc, maybe_tenths) in raw_classes.into_iter().zip(class_tenths) {
        let share_str = maybe_tenths.map(|t| format_tenths(i128::from(t)));
        if let Some(t) = maybe_tenths {
            let h_vals: Vec<Option<i64>> = rc
                .indices
                .iter()
                .map(|&i| built_holdings[i].1.value.map(Money::cents))
                .collect();
            let h_shares = distribute_shares(&h_vals, t);
            for (&idx, sh) in rc.indices.iter().zip(h_shares) {
                built_holdings[idx].1.share = sh;
            }
        }
        let alloc_holdings = rc
            .indices
            .iter()
            .map(|&i| {
                let (h, ref built) = built_holdings[i];
                let acct_name = acct_by_id
                    .get(h.account_id.as_str())
                    .map_or("", |a| a.name.as_str());
                AllocationHolding {
                    holding_id: built.id.clone(),
                    name: built.name.clone(),
                    account: acct_name.to_owned(),
                    value: built.value,
                }
            })
            .collect();
        allocation.push(AllocationClass {
            class: rc.class,
            name: rc.name.to_owned(),
            slot: rc.slot,
            value: rc.value,
            share: share_str,
            holdings: alloc_holdings,
        });
    }

    // Group holdings by account in account.sort order
    let mut acct_order: Vec<&AccountRow> = facts.accounts.iter().collect();
    acct_order.sort_by_key(|a| (a.sort, a.id.as_str()));
    let mut accounts_out = Vec::new();
    for acct in acct_order {
        let hs: Vec<Holding> = built_holdings
            .iter()
            .filter(|(h, _)| h.account_id == acct.id)
            .map(|(_, built)| built.clone())
            .collect();
        if hs.is_empty() {
            continue;
        }
        let acct_partial = hs.iter().any(|h| h.value.is_none());
        let any_v = hs.iter().any(|h| h.value.is_some());
        let mut sum: i64 = 0;
        for h in &hs {
            if let Some(m) = h.value {
                sum = sum
                    .checked_add(m.cents())
                    .ok_or_else(|| "account sum overflow".to_owned())?;
            }
        }
        accounts_out.push(WealthAccountGroup {
            name: acct.name.clone(),
            value: any_v.then_some(Money(sum)),
            partial: acct_partial,
            holdings: hs,
        });
    }

    // Other currency total (null if partial or if other_ccy has an fx_missing holding)
    let other_ccy = if partial {
        None
    } else {
        let other = ccy.other();
        let (_, other_complete, other_total, _) = eval_day(today_local, other, scope)?;
        if other_complete {
            Some(OtherCcyTotal {
                ccy: other.as_str().to_owned(),
                total: other_total,
            })
        } else {
            None
        }
    };

    // Changes: day, month, year (null as a whole when today is partial)
    let compute_change_anchor = |target: Day,
                                 cur_total: Money,
                                 eval_ccy: WealthCcy,
                                 eval_scope: WealthScope|
     -> Result<WealthChange, String> {
        for k in 0..=5 {
            let d = target.sub_days(k);
            let (has_rows, complete, old_total, _) = eval_day(d, eval_ccy, eval_scope)?;
            if has_rows
                && complete
                && let Some(old) = old_total
            {
                let diff = cur_total
                    .checked_sub(old)
                    .ok_or_else(|| "wealth change overflow".to_owned())?;
                return Ok(WealthChange {
                    since: Some(d),
                    amount: Some(diff),
                    percent: signed_percent_tenths(
                        i128::from(diff.cents()),
                        i128::from(old.cents()),
                    ),
                });
            }
        }
        Ok(WealthChange {
            since: None,
            amount: None,
            percent: None,
        })
    };

    let target_day = today_local.sub_days(1);
    let target_month = today_local.month().prev().last_day();
    let target_year = Day::from_ymd(today_local.year() - 1, 12, 31).expect("valid previous Dec 31");

    let changes = if partial {
        None
    } else if let Some(cur) = total {
        Some(WealthChanges {
            day: compute_change_anchor(target_day, cur, ccy, scope)?,
            month: compute_change_anchor(target_month, cur, ccy, scope)?,
            year: compute_change_anchor(target_year, cur, ccy, scope)?,
        })
    } else {
        None
    };

    // Series over requested range
    let series_days = Day::range_inclusive(range.from, range.to);
    let mut series_values = Vec::with_capacity(series_days.len());
    let mut series_states = Vec::with_capacity(series_days.len());
    let mut series_fx = Vec::with_capacity(series_days.len());
    let mut series_fx_day = Vec::with_capacity(series_days.len());

    for &d in &series_days {
        let (has_rows, complete, val, fx_d) = eval_day(d, ccy, scope)?;
        let (st, out_val) = if !has_rows {
            (SeriesPointState::Missing, None)
        } else if !complete {
            (SeriesPointState::Partial, None)
        } else if d == today_local {
            (SeriesPointState::Live, val)
        } else {
            (SeriesPointState::Ok, val)
        };
        series_states.push(st);
        series_values.push(out_val);
        series_fx.push(fx_d.as_ref().map(|f| f.rate.clone()));
        series_fx_day.push(fx_d.map(|f| f.day));
    }

    // Manual update markers inside series range (display names in holding order, deduplicated per day)
    let mut updates_by_day: BTreeMap<Day, Vec<String>> = BTreeMap::new();
    for (h, _) in &built_holdings {
        if h.kind != HoldingKind::Manual {
            continue;
        }
        let subj = format!("bal:{}", h.id);
        if let Some(entries) = vals_by_subj.get(&(subj.as_str(), h.ccy.as_str())) {
            for v in entries {
                if v.source == PriceSource::Manual && v.day >= range.from && v.day <= range.to {
                    let list = updates_by_day.entry(v.day).or_default();
                    if !list.contains(&h.name) {
                        list.push(h.name.clone());
                    }
                }
            }
        }
    }
    let manual_updates = updates_by_day
        .into_iter()
        .map(|(day, holdings)| ManualUpdateMarker { day, holdings })
        .collect();

    let series = WealthSeries {
        range,
        days: series_days,
        values: series_values,
        states: series_states,
        fx: series_fx,
        fx_day: series_fx_day,
        manual_updates,
    };

    // Manual holdings options for "Update balance" dialog (all active manual holdings)
    let mut manual_holdings = Vec::new();
    for h in ordered_holdings
        .iter()
        .filter(|h| h.kind == HoldingKind::Manual)
    {
        let subj = format!("bal:{}", h.id);
        let latest = match vals_by_subj
            .get(&(subj.as_str(), h.ccy.as_str()))
            .and_then(|entries| {
                entries
                    .iter()
                    .filter(|v| v.source == PriceSource::Manual && v.day <= today_local)
                    .max_by_key(|v| v.day)
            }) {
            Some(v) => {
                let amount = Money::parse_sql(&v.value_text)
                    .map_err(|e| format!("invalid manual balance for {}: {e}", h.id))?;
                Some(ManualLatest { day: v.day, amount })
            }
            None => None,
        };
        manual_holdings.push(ManualHoldingOption {
            holding_id: h.id.clone(),
            name: h.name.clone(),
            ccy: h.ccy.clone(),
            min_day: h.opened_on,
            latest,
        });
    }

    // Attributions
    let mut attributions = Vec::new();
    if used_price_sources.contains(&PriceSource::Coingecko) {
        attributions.push("Crypto prices by CoinGecko".to_owned());
    }
    if used_price_sources.contains(&PriceSource::Yahoo) {
        attributions.push("Market prices by Yahoo Finance".to_owned());
    }

    // TodayAssets (always SGD, All, 31 local days ending today)
    let (_, all_sgd_complete, all_sgd_total, _) =
        eval_day(today_local, WealthCcy::Sgd, WealthScope::All)?;
    let today_excludes: Vec<HoldingExclude> = all_excludes_for_issues
        .iter()
        .map(|(id, name, reason)| HoldingExclude {
            holding_id: id.clone(),
            name: name.clone(),
            reason: *reason,
        })
        .collect();
    let today_partial = !today_excludes.is_empty();
    let (change_day, change_month) = if today_partial || !all_sgd_complete {
        (None, None)
    } else if let Some(cur) = all_sgd_total {
        let cd = compute_change_anchor(target_day, cur, WealthCcy::Sgd, WealthScope::All)?;
        let cm = compute_change_anchor(target_month, cur, WealthCcy::Sgd, WealthScope::All)?;
        (
            cd.since
                .zip(cd.amount)
                .map(|(since, amount)| SimpleChange { since, amount }),
            cm.since
                .zip(cm.amount)
                .map(|(since, amount)| SimpleChange { since, amount }),
        )
    } else {
        (None, None)
    };
    let trend_from = today_local.sub_days(30);
    let mut trend_values = Vec::with_capacity(31);
    for d in Day::range_inclusive(trend_from, today_local) {
        let (has_rows, complete, val, _) = eval_day(d, WealthCcy::Sgd, WealthScope::All)?;
        trend_values.push(if has_rows && complete { val } else { None });
    }
    let today_assets = Some(TodayAssets {
        ccy: "SGD".to_owned(),
        total: all_sgd_total,
        partial: today_partial,
        excludes: today_excludes,
        change_day,
        change_month,
        trend: MoneyTrend {
            from: trend_from,
            values: trend_values,
        },
    });

    let excluded_illiquid = if scope == WealthScope::Liquid && any_illiquid_val {
        Some(Money(illiquid_cents))
    } else {
        None
    };

    Ok(WealthComputed {
        response: WealthResponse {
            envelope,
            state: ConfigState::Ok,
            ccy,
            scope,
            total,
            partial,
            excludes,
            other_ccy,
            fx: fx_today,
            excluded_illiquid,
            changes,
            allocation,
            series: Some(series),
            accounts: accounts_out,
            manual_holdings,
            attributions,
        },
        today_assets,
        holding_excludes_today: all_excludes_for_issues,
        attentions,
    })
}

#[allow(clippy::too_many_arguments)]
fn build_single_holding(
    h: &HoldingRow,
    snap: &SnapshotRow,
    state: HoldingState,
    value: Option<Money>,
    overdue: Option<HoldingOverdue>,
    pos_today: Option<&PositionToday>,
    vals_by_subj: &HashMap<(&str, &str), Vec<&ValuationRow>>,
    today_local: Day,
) -> Result<Holding, String> {
    let native_value = snap.value_native;
    match h.kind {
        HoldingKind::Manual => {
            let subj = format!("bal:{}", h.id);
            let mut entries: Vec<&ValuationRow> = vals_by_subj
                .get(&(subj.as_str(), h.ccy.as_str()))
                .map(|v| {
                    v.iter()
                        .copied()
                        .filter(|r| r.source == PriceSource::Manual && r.day <= today_local)
                        .collect()
                })
                .unwrap_or_default();
            entries.sort_by_key(|a| std::cmp::Reverse(a.day));
            let mut history = Vec::with_capacity(entries.len());
            for r in &entries {
                let m = Money::parse_sql(&r.value_text)
                    .map_err(|e| format!("invalid balance valuation for {}: {e}", h.id))?;
                history.push(HoldingHistoryEntry {
                    day: r.day,
                    value: m.to_wire(),
                });
            }
            Ok(Holding {
                id: h.id.clone(),
                name: h.name.clone(),
                class: h.class.clone(),
                ccy: h.ccy.clone(),
                liquid: h.liquid,
                kind: HoldingKind::Manual,
                opened_on: h.opened_on,
                value,
                native_value,
                share: None,
                state,
                quantity: None,
                unit_price: None,
                price_day: snap.input_day,
                price_source: snap.input_day.map(|_| PriceSource::Manual),
                price_configured: None,
                cost: None,
                pl: None,
                overdue,
                history,
                last_good: None,
            })
        }
        HoldingKind::Market => {
            let sym = h.symbol.as_deref().unwrap_or("");
            let subj = format!("px:{sym}");
            let permitted =
                |src: PriceSource| src == PriceSource::Manual || h.price_source == Some(src);
            // Deduplicate by day (manual wins same-day tie), newest first
            let mut best_by_day: BTreeMap<Day, &ValuationRow> = BTreeMap::new();
            if let Some(rows) = vals_by_subj.get(&(subj.as_str(), h.ccy.as_str())) {
                for &r in rows {
                    if r.day > today_local || !permitted(r.source) {
                        continue;
                    }
                    best_by_day
                        .entry(r.day)
                        .and_modify(|cur| {
                            if r.source == PriceSource::Manual {
                                *cur = r;
                            }
                        })
                        .or_insert(r);
                }
            }
            let winning_today = snap.input_day.and_then(|d| best_by_day.get(&d).copied());

            let unit_price = match winning_today {
                Some(r) => {
                    Decimal::parse_sql(&r.value_text)
                        .map_err(|e| format!("invalid market price for {}: {e}", h.id))?;
                    Some(r.value_text.trim().to_owned())
                }
                None => None,
            };
            let price_source = winning_today.map(|r| r.source);
            let price_day = winning_today.map(|r| r.day);

            let mut history = Vec::new();
            for r in best_by_day.values().rev().take(5) {
                Decimal::parse_sql(&r.value_text)
                    .map_err(|e| format!("invalid market price history for {}: {e}", h.id))?;
                history.push(HoldingHistoryEntry {
                    day: r.day,
                    value: r.value_text.trim().to_owned(),
                });
            }

            let last_good = if state == HoldingState::PriceMissing {
                match best_by_day.values().next_back() {
                    Some(r) => {
                        Decimal::parse_sql(&r.value_text)
                            .map_err(|e| format!("invalid last_good price for {}: {e}", h.id))?;
                        Some(LastGoodPrice {
                            day: r.day,
                            unit_price: r.value_text.trim().to_owned(),
                        })
                    }
                    None => None,
                }
            } else {
                None
            };

            let quantity = match pos_today {
                Some(p) => {
                    Decimal::parse_sql(&p.quantity_text)
                        .map_err(|e| format!("invalid position quantity for {}: {e}", h.id))?;
                    Some(p.quantity_text.trim().to_owned())
                }
                None => None,
            };
            let cost = pos_today.and_then(|p| p.cost_total);
            let pl = match (native_value, cost) {
                (Some(nat), Some(c)) => {
                    let diff = nat
                        .checked_sub(c)
                        .ok_or_else(|| "holding P/L overflow".to_owned())?;
                    Some(HoldingPl {
                        amount: diff,
                        percent: signed_percent_tenths(
                            i128::from(diff.cents()),
                            i128::from(c.cents()),
                        ),
                    })
                }
                _ => None,
            };

            Ok(Holding {
                id: h.id.clone(),
                name: h.name.clone(),
                class: h.class.clone(),
                ccy: h.ccy.clone(),
                liquid: h.liquid,
                kind: HoldingKind::Market,
                opened_on: h.opened_on,
                value,
                native_value,
                share: None,
                state,
                quantity,
                unit_price,
                price_day,
                price_source,
                price_configured: h.price_source,
                cost,
                pl,
                overdue: None,
                history,
                last_good,
            })
        }
    }
}
