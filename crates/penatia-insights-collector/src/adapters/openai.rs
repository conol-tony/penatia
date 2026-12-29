//! OpenAI organization costs and completions usage adapter (Contract §3.3, §6.2, §8.2, §8.4).
//!
//! - Keeps exact decimal text from JSON `RawValue` (never `f64`).
//! - Stores undetailed charges under `"Unattributed"` without guessing across models.
//! - Emits no synthetic `0 tokens` when usage is absent.

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::path::Path;
use std::pin::Pin;

use reqwest::Method;
use serde::Deserialize;
use serde_json::json;
use serde_json::value::RawValue;
use time::{Date, Duration, OffsetDateTime};

use crate::adapters::{Adapter, AdapterContext};
use crate::clock::{date_range_inclusive, format_date, start_of_utc_day, sub_days};
use crate::http::send_with_retry;
use crate::money::Decimal;
use crate::secrets::read_token_file;
use crate::store::missing_credential_error;
use crate::types::{
    CoverageState, DayOutcome, FetchError, FetchWindow, FetchedBatch, ObservationRow,
    PartialReason, SourceId,
};

const MAX_CHUNK_DAYS: i64 = 180;

pub struct OpenAiAdapter;

#[derive(Debug, Deserialize)]
struct CostsPage {
    data: Vec<CostBucket>,
    #[serde(default)]
    has_more: bool,
    #[serde(default)]
    next_page: Option<String>,
    #[serde(default)]
    incomplete: bool,
}

#[derive(Debug, Deserialize)]
struct CostBucket {
    start_time: i64,
    results: Vec<CostItem>,
    #[serde(default)]
    incomplete: bool,
}

#[derive(Debug, Deserialize)]
struct CostItem {
    amount: CostAmount,
    #[serde(default)]
    line_item: Option<String>,
    #[serde(default)]
    model: Option<String>,
}

#[derive(Debug, Deserialize)]
struct CostAmount {
    value: Box<RawValue>,
    currency: String,
}

#[derive(Debug, Deserialize)]
struct UsagePage {
    data: Vec<UsageBucket>,
    #[serde(default)]
    has_more: bool,
    #[serde(default)]
    next_page: Option<String>,
    #[serde(default)]
    incomplete: bool,
}

#[derive(Debug, Deserialize)]
struct UsageBucket {
    start_time: i64,
    results: Vec<UsageItem>,
    #[serde(default)]
    incomplete: bool,
}

#[derive(Debug, Deserialize)]
struct UsageItem {
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    input_tokens: Option<u64>,
    #[serde(default)]
    output_tokens: Option<u64>,
}

/// Pure combiner for OpenAI costs and usage pages.
pub fn build_openai_batch(
    cost_pages: &[String],
    usage_pages: &[String],
    window: FetchWindow,
) -> Result<FetchedBatch, FetchError> {
    let utc_today = window.now_utc.date();
    let mut costs: BTreeMap<(Date, String), Decimal> = BTreeMap::new();
    let mut tokens: BTreeMap<(Date, String), u128> = BTreeMap::new();
    let mut incomplete_days: BTreeSet<Date> = BTreeSet::new();
    let mut report_incomplete = false;

    for body in cost_pages {
        let page: CostsPage = serde_json::from_str(body)
            .map_err(|e| FetchError::parse(format!("invalid openai costs JSON: {e}")))?;
        if page.incomplete {
            report_incomplete = true;
        }
        for bucket in &page.data {
            let day = unix_to_utc_date(bucket.start_time)?;
            if bucket.incomplete {
                incomplete_days.insert(day);
            }
            for item in &bucket.results {
                if !item.amount.currency.eq_ignore_ascii_case("USD") {
                    return Err(FetchError::parse(format!(
                        "openai returned non-USD currency '{}'",
                        item.amount.currency
                    )));
                }
                let dec = Decimal::parse_raw_json(&item.amount.value)
                    .map_err(|e| FetchError::parse(format!("invalid openai cost amount: {e}")))?;
                let entity = item
                    .model
                    .as_deref()
                    .or(item.line_item.as_deref())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("Unattributed")
                    .to_owned();
                let entry = costs.entry((day, entity)).or_insert(Decimal::ZERO);
                *entry = entry
                    .checked_add(dec)
                    .map_err(|e| FetchError::parse(format!("openai cost overflow: {e}")))?;
            }
        }
    }

    for body in usage_pages {
        let page: UsagePage = serde_json::from_str(body)
            .map_err(|e| FetchError::parse(format!("invalid openai usage JSON: {e}")))?;
        if page.incomplete {
            report_incomplete = true;
        }
        for bucket in &page.data {
            let day = unix_to_utc_date(bucket.start_time)?;
            if bucket.incomplete {
                incomplete_days.insert(day);
            }
            for item in &bucket.results {
                if item.input_tokens.is_none() && item.output_tokens.is_none() {
                    continue;
                }
                let entity = item
                    .model
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("Unattributed")
                    .to_owned();
                let sum = u128::from(item.input_tokens.unwrap_or(0))
                    + u128::from(item.output_tokens.unwrap_or(0));
                *tokens.entry((day, entity)).or_insert(0) += sum;
            }
        }
    }

    let mut batch = FetchedBatch::new();
    let eff_to = window.to.min(utc_today);
    for day in date_range_inclusive(window.from, eff_to) {
        let mut obs = Vec::new();
        for ((d, entity), dec) in &costs {
            if *d == day {
                obs.push(ObservationRow {
                    metric: "cost".to_owned(),
                    entity: entity.clone(),
                    day,
                    value: dec
                        .to_cents_string()
                        .map_err(|e| FetchError::parse(format!("rounding error: {e}")))?,
                    unit: "USD".to_owned(),
                    estimated: false,
                });
            }
        }
        for ((d, entity), tok) in &tokens {
            if *d == day {
                obs.push(ObservationRow {
                    metric: "usage".to_owned(),
                    entity: entity.clone(),
                    day,
                    value: tok.to_string(),
                    unit: "tokens".to_owned(),
                    estimated: false,
                });
            }
        }

        // On an open day with zero fetched cost, store an explicit 0.00 under Unattributed
        // so the day is recorded as a measured zero rather than unknown (§3.3).
        if day == utc_today && !obs.iter().any(|o| o.metric == "cost") && !report_incomplete {
            obs.push(ObservationRow {
                metric: "cost".to_owned(),
                entity: "Unattributed".to_owned(),
                day,
                value: "0.00".to_owned(),
                unit: "USD".to_owned(),
                estimated: false,
            });
        }

        if report_incomplete || incomplete_days.contains(&day) {
            batch.incomplete = true;
            if batch.first_uncertified_day.is_none() {
                batch.first_uncertified_day = Some(day);
            }
            batch.days.push((
                day,
                DayOutcome::Incomplete {
                    certified_observations: obs,
                    certified_events: Vec::new(),
                    certified_prices: Vec::new(),
                },
            ));
        } else {
            let coverage = if day == utc_today {
                CoverageState::Partial(PartialReason::Open)
            } else {
                CoverageState::Complete
            };
            batch.days.push((
                day,
                DayOutcome::Certified {
                    coverage,
                    observations: obs,
                    events: Vec::new(),
                    prices: Vec::new(),
                },
            ));
        }
    }

    let cursor_day = batch
        .first_uncertified_day
        .map(|d| sub_days(d, 1))
        .unwrap_or(eff_to);
    batch.next_cursor = Some(json!({ "last_day": format_date(cursor_day) }));
    batch.data_as_of = Some(window.now_utc);
    Ok(batch)
}

fn unix_to_utc_date(ts: i64) -> Result<Date, FetchError> {
    OffsetDateTime::from_unix_timestamp(ts)
        .map(|dt| dt.date())
        .map_err(|e| FetchError::parse(format!("invalid openai unix timestamp {ts}: {e}")))
}

impl Adapter for OpenAiAdapter {
    fn source(&self) -> SourceId {
        SourceId::OpenAi
    }

    fn fetch<'a>(
        &'a self,
        ctx: &'a AdapterContext<'a>,
        window: FetchWindow,
        _cursor: Option<&'a serde_json::Value>,
    ) -> Pin<Box<dyn Future<Output = Result<FetchedBatch, FetchError>> + Send + 'a>> {
        Box::pin(async move {
            let Some(token_path) = ctx.config.openai.token_file.as_deref() else {
                return Err(missing_credential_error(SourceId::OpenAi));
            };
            let token = read_token_file(Path::new(token_path))
                .map_err(|_| missing_credential_error(SourceId::OpenAi))?;
            let secrets = [token.as_str()];

            let mut cost_pages = Vec::new();
            let mut usage_pages = Vec::new();

            let eff_to = window.to.min(window.now_utc.date());
            let mut chunk_start = window.from;
            while chunk_start <= eff_to {
                let chunk_end = (chunk_start + Duration::days(MAX_CHUNK_DAYS - 1)).min(eff_to);
                let start_unix = start_of_utc_day(chunk_start).unix_timestamp();
                let end_unix =
                    start_of_utc_day(chunk_end.next_day().unwrap_or(chunk_end)).unix_timestamp();

                // 1. Costs (paginated)
                let mut page_token: Option<String> = None;
                loop {
                    let mut url = format!(
                        "{}/v1/organization/costs?start_time={start_unix}&end_time={end_unix}&bucket_width=1d&group_by[]=line_item",
                        ctx.endpoints.openai
                    );
                    if let Some(ref p) = page_token {
                        url.push_str(&format!("&page={p}"));
                    }
                    let resp =
                        send_with_retry(ctx.http, Method::GET, &url, ctx.retry, &secrets, |req| {
                            req.header("Authorization", format!("Bearer {token}"))
                        })
                        .await?;
                    let meta: CostsPage = serde_json::from_str(&resp.body).map_err(|e| {
                        FetchError::parse(format!("invalid openai costs JSON: {e}"))
                    })?;
                    cost_pages.push(resp.body);
                    if meta.has_more {
                        match meta.next_page {
                            Some(next) if !next.is_empty() => page_token = Some(next),
                            _ => break,
                        }
                    } else {
                        break;
                    }
                }

                // 2. Completions usage (paginated)
                let mut usage_page_token: Option<String> = None;
                loop {
                    let mut url = format!(
                        "{}/v1/organization/usage/completions?start_time={start_unix}&end_time={end_unix}&bucket_width=1d&group_by[]=model",
                        ctx.endpoints.openai
                    );
                    if let Some(ref p) = usage_page_token {
                        url.push_str(&format!("&page={p}"));
                    }
                    let resp =
                        send_with_retry(ctx.http, Method::GET, &url, ctx.retry, &secrets, |req| {
                            req.header("Authorization", format!("Bearer {token}"))
                        })
                        .await?;
                    let meta: UsagePage = serde_json::from_str(&resp.body).map_err(|e| {
                        FetchError::parse(format!("invalid openai usage JSON: {e}"))
                    })?;
                    usage_pages.push(resp.body);
                    if meta.has_more {
                        match meta.next_page {
                            Some(next) if !next.is_empty() => usage_page_token = Some(next),
                            _ => break,
                        }
                    } else {
                        break;
                    }
                }

                chunk_start = match chunk_end.next_day() {
                    Some(n) => n,
                    None => break,
                };
            }

            build_openai_batch(&cost_pages, &usage_pages, window)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::{parse_date, parse_rfc3339};

    #[test]
    fn preserves_unattributed_and_omits_missing_usage() {
        let now = parse_rfc3339("2026-12-28T01:02:00Z").unwrap();
        let day27 = start_of_utc_day(parse_date("2026-12-27").unwrap()).unix_timestamp();
        let day28 = start_of_utc_day(parse_date("2026-12-28").unwrap()).unix_timestamp();
        let window = FetchWindow {
            from: parse_date("2026-12-27").unwrap(),
            to: parse_date("2026-12-28").unwrap(),
            now_utc: now,
            local_offset_minutes: 480,
            is_backfill: false,
        };
        let costs = format!(
            r#"{{
                "data": [
                    {{"start_time": {day27}, "results": [
                        {{"amount": {{"value": 1.50, "currency": "usd"}}, "line_item": "gpt-5"}},
                        {{"amount": {{"value": 0.25, "currency": "usd"}}, "line_item": null}}
                    ]}},
                    {{"start_time": {day28}, "results": []}}
                ]
            }}"#
        );
        let usage = format!(r#"{{"data": [{{"start_time": {day27}, "results": []}}]}}"#);
        let batch = build_openai_batch(&[costs], &[usage], window).unwrap();
        match &batch.days[0] {
            (_, DayOutcome::Certified { observations, .. }) => {
                assert!(
                    observations
                        .iter()
                        .any(|o| o.entity == "gpt-5" && o.value == "1.50")
                );
                assert!(
                    observations
                        .iter()
                        .any(|o| o.entity == "Unattributed" && o.value == "0.25")
                );
                assert!(!observations.iter().any(|o| o.metric == "usage"));
            }
            _ => panic!("expected certified"),
        }
        // Open today with empty results stores an explicit 0.00 cost.
        match &batch.days[1] {
            (
                _,
                DayOutcome::Certified {
                    coverage,
                    observations,
                    ..
                },
            ) => {
                assert_eq!(*coverage, CoverageState::Partial(PartialReason::Open));
                assert_eq!(observations.len(), 1);
                assert_eq!(observations[0].value, "0.00");
            }
            _ => panic!("expected open"),
        }
    }
}
