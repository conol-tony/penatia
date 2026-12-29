//! Anthropic Admin API usage and cost adapter (Contract §3.3, §6.2, §8.2, §8.4).
//!
//! - Uses pinned API version and beta headers.
//! - Chunks requests to at most 31 days per call.
//! - Converts cost report cents decimal strings to USD exactly once (`div_by_100`).
//! - Marks today as `partial`/`settling`.

use std::collections::BTreeMap;
use std::future::Future;
use std::path::Path;
use std::pin::Pin;

use reqwest::Method;
use serde::Deserialize;
use serde_json::json;
use serde_json::value::RawValue;
use time::{Date, Duration};

use crate::adapters::{Adapter, AdapterContext};
use crate::clock::{date_range_inclusive, format_date, parse_date, parse_rfc3339, sub_days};
use crate::http::send_with_retry;
use crate::money::Decimal;
use crate::secrets::read_token_file;
use crate::store::missing_credential_error;
use crate::types::{
    CoverageState, DayOutcome, FetchError, FetchWindow, FetchedBatch, ObservationRow,
    PartialReason, SourceId,
};

const ANTHROPIC_VERSION: &str = "2023-06-01";
const ANTHROPIC_BETA: &str = "usage-and-cost-2025-03-01";
const MAX_CHUNK_DAYS: i64 = 31;

pub struct AnthropicAdapter;

#[derive(Debug, Deserialize)]
struct CostReportPage {
    data: Vec<CostBucket>,
    #[serde(default)]
    has_more: bool,
    #[serde(default)]
    next_page: Option<String>,
    #[serde(default)]
    data_as_of: Option<String>,
    #[serde(default)]
    incomplete: bool,
}

#[derive(Debug, Deserialize)]
struct CostBucket {
    starting_at: String,
    results: Vec<CostResult>,
    #[serde(default)]
    incomplete: bool,
}

#[derive(Debug, Deserialize)]
struct CostResult {
    amount: Box<RawValue>,
    #[serde(default)]
    currency: Option<String>,
    /// Optional explicit unit indicator; defaults to `"cents"` per Anthropic cost_report API.
    #[serde(default)]
    amount_unit: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    description: Option<String>,
}

#[derive(Debug, Deserialize)]
struct UsageReportPage {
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
    starting_at: String,
    results: Vec<UsageResult>,
    #[serde(default)]
    incomplete: bool,
}

#[derive(Debug, Deserialize)]
struct UsageResult {
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    uncached_input_tokens: Option<u64>,
    #[serde(default)]
    cache_creation_input_tokens: Option<u64>,
    #[serde(default)]
    cache_read_input_tokens: Option<u64>,
    #[serde(default)]
    input_tokens: Option<u64>,
    #[serde(default)]
    output_tokens: Option<u64>,
}

/// Pure combiner for collected Anthropic cost and usage pages over `window`.
pub fn build_anthropic_batch(
    cost_pages: &[String],
    usage_pages: &[String],
    window: FetchWindow,
) -> Result<FetchedBatch, FetchError> {
    let utc_today = window.now_utc.date();
    let mut costs: BTreeMap<(Date, String), Decimal> = BTreeMap::new();
    let mut tokens: BTreeMap<(Date, String), u128> = BTreeMap::new();
    let mut incomplete_days: std::collections::BTreeSet<Date> = std::collections::BTreeSet::new();
    let mut report_incomplete = false;
    let mut latest_data_as_of: Option<time::OffsetDateTime> = None;

    for body in cost_pages {
        let page: CostReportPage = serde_json::from_str(body)
            .map_err(|e| FetchError::parse(format!("invalid anthropic cost_report JSON: {e}")))?;
        if page.incomplete {
            report_incomplete = true;
        }
        if let Some(ts) = page.data_as_of.as_deref() {
            let parsed_ts = parse_rfc3339(ts)
                .map_err(|e| FetchError::parse(format!("invalid anthropic data_as_of: {e}")))?;
            latest_data_as_of = Some(match latest_data_as_of {
                Some(prev) => prev.max(parsed_ts),
                None => parsed_ts,
            });
        }
        for bucket in &page.data {
            let day = parse_bucket_date(&bucket.starting_at)?;
            if bucket.incomplete {
                incomplete_days.insert(day);
            }
            for item in &bucket.results {
                let ccy = item.currency.as_deref().unwrap_or("USD");
                if !ccy.eq_ignore_ascii_case("USD") {
                    return Err(FetchError::parse(format!(
                        "anthropic returned non-USD currency '{ccy}'"
                    )));
                }
                let raw_dec = Decimal::parse_raw_json(&item.amount)
                    .map_err(|e| FetchError::parse(format!("invalid anthropic amount: {e}")))?;
                let usd = match item.amount_unit.as_deref() {
                    Some(u)
                        if u.eq_ignore_ascii_case("usd") || u.eq_ignore_ascii_case("dollars") =>
                    {
                        raw_dec
                    }
                    Some(u) if u.eq_ignore_ascii_case("cents") => raw_dec.div_by_100(),
                    None => raw_dec.div_by_100(), // Anthropic cost_report returns decimal cents.
                    Some(other) => {
                        return Err(FetchError::parse(format!(
                            "unexpected anthropic amount unit '{other}'"
                        )));
                    }
                };
                let entity = item
                    .model
                    .as_deref()
                    .or(item.description.as_deref())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("Unattributed")
                    .to_owned();
                let entry = costs.entry((day, entity)).or_insert(Decimal::ZERO);
                *entry = entry
                    .checked_add(usd)
                    .map_err(|e| FetchError::parse(format!("anthropic cost overflow: {e}")))?;
            }
        }
    }

    for body in usage_pages {
        let page: UsageReportPage = serde_json::from_str(body)
            .map_err(|e| FetchError::parse(format!("invalid anthropic usage_report JSON: {e}")))?;
        if page.incomplete {
            report_incomplete = true;
        }
        for bucket in &page.data {
            let day = parse_bucket_date(&bucket.starting_at)?;
            if bucket.incomplete {
                incomplete_days.insert(day);
            }
            for item in &bucket.results {
                let has_any = item.uncached_input_tokens.is_some()
                    || item.cache_creation_input_tokens.is_some()
                    || item.cache_read_input_tokens.is_some()
                    || item.input_tokens.is_some()
                    || item.output_tokens.is_some();
                if !has_any {
                    continue;
                }
                let entity = item
                    .model
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("Unattributed")
                    .to_owned();
                let total_tok = u128::from(item.uncached_input_tokens.unwrap_or(0))
                    + u128::from(item.cache_creation_input_tokens.unwrap_or(0))
                    + u128::from(item.cache_read_input_tokens.unwrap_or(0))
                    + u128::from(item.input_tokens.unwrap_or(0))
                    + u128::from(item.output_tokens.unwrap_or(0));
                *tokens.entry((day, entity)).or_insert(0) += total_tok;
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
                CoverageState::Partial(PartialReason::Settling)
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
    batch.data_as_of =
        Some(latest_data_as_of.unwrap_or_else(|| window.now_utc - Duration::hours(4)));
    Ok(batch)
}

fn parse_bucket_date(s: &str) -> Result<Date, FetchError> {
    let prefix = s.split('T').next().unwrap_or(s);
    parse_date(prefix).map_err(|e| FetchError::parse(format!("invalid anthropic bucket date: {e}")))
}

impl Adapter for AnthropicAdapter {
    fn source(&self) -> SourceId {
        SourceId::Anthropic
    }

    fn fetch<'a>(
        &'a self,
        ctx: &'a AdapterContext<'a>,
        window: FetchWindow,
        _cursor: Option<&'a serde_json::Value>,
    ) -> Pin<Box<dyn Future<Output = Result<FetchedBatch, FetchError>> + Send + 'a>> {
        Box::pin(async move {
            let Some(token_path) = ctx.config.anthropic.token_file.as_deref() else {
                return Err(missing_credential_error(SourceId::Anthropic));
            };
            let token = read_token_file(Path::new(token_path))
                .map_err(|_| missing_credential_error(SourceId::Anthropic))?;
            let secrets = [token.as_str()];

            let mut cost_pages = Vec::new();
            let mut usage_pages = Vec::new();

            let eff_to = window.to.min(window.now_utc.date());
            let mut chunk_start = window.from;
            while chunk_start <= eff_to {
                let chunk_end = (chunk_start + Duration::days(MAX_CHUNK_DAYS - 1)).min(eff_to);
                let end_exclusive = chunk_end.next_day().unwrap_or(chunk_end);
                let start_iso = format!("{}T00:00:00Z", format_date(chunk_start));
                let end_iso = format!("{}T00:00:00Z", format_date(end_exclusive));

                // 1. Cost report (paginated)
                let mut page_token: Option<String> = None;
                loop {
                    let mut url = format!(
                        "{}/v1/organizations/cost_report?starting_at={start_iso}&ending_at={end_iso}&bucket_width=1d&group_by[]=description",
                        ctx.endpoints.anthropic
                    );
                    if let Some(ref p) = page_token {
                        url.push_str(&format!("&page={p}"));
                    }
                    let resp =
                        send_with_retry(ctx.http, Method::GET, &url, ctx.retry, &secrets, |req| {
                            req.header("x-api-key", &token)
                                .header("anthropic-version", ANTHROPIC_VERSION)
                                .header("anthropic-beta", ANTHROPIC_BETA)
                        })
                        .await?;
                    let meta: CostReportPage = serde_json::from_str(&resp.body).map_err(|e| {
                        FetchError::parse(format!("invalid anthropic cost_report JSON: {e}"))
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

                // 2. Usage report (paginated)
                let mut usage_page_token: Option<String> = None;
                loop {
                    let mut url = format!(
                        "{}/v1/organizations/usage_report/messages?starting_at={start_iso}&ending_at={end_iso}&bucket_width=1d&group_by[]=model",
                        ctx.endpoints.anthropic
                    );
                    if let Some(ref p) = usage_page_token {
                        url.push_str(&format!("&page={p}"));
                    }
                    let resp =
                        send_with_retry(ctx.http, Method::GET, &url, ctx.retry, &secrets, |req| {
                            req.header("x-api-key", &token)
                                .header("anthropic-version", ANTHROPIC_VERSION)
                                .header("anthropic-beta", ANTHROPIC_BETA)
                        })
                        .await?;
                    let meta: UsageReportPage = serde_json::from_str(&resp.body).map_err(|e| {
                        FetchError::parse(format!("invalid anthropic usage_report JSON: {e}"))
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

            build_anthropic_batch(&cost_pages, &usage_pages, window)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_cents_once_and_marks_today_settling() {
        let now = parse_rfc3339("2026-12-28T01:02:00Z").unwrap();
        let window = FetchWindow {
            from: parse_date("2026-12-27").unwrap(),
            to: parse_date("2026-12-28").unwrap(),
            now_utc: now,
            local_offset_minutes: 480,
            is_backfill: false,
        };
        let cost = r#"{
            "data_as_of": "2026-12-27T21:00:00Z",
            "data": [
                {"starting_at": "2026-12-27T00:00:00Z", "results": [
                    {"amount": "520.5", "currency": "USD", "model": "claude-opus"},
                    {"amount": "-100", "currency": "USD", "model": "claude-opus"}
                ]},
                {"starting_at": "2026-12-28T00:00:00Z", "results": [
                    {"amount": "182", "currency": "USD", "model": "claude-opus"}
                ]}
            ]
        }"#
        .to_owned();
        let usage = r#"{
            "data": [
                {"starting_at": "2026-12-27T00:00:00Z", "results": [
                    {"model": "claude-opus", "uncached_input_tokens": 100000, "output_tokens": 25000}
                ]}
            ]
        }"#
        .to_owned();
        let batch = build_anthropic_batch(&[cost], &[usage], window).unwrap();
        assert_eq!(
            batch.data_as_of,
            Some(parse_rfc3339("2026-12-27T21:00:00Z").unwrap())
        );

        // 27 Dec: (520.5 - 100) cents = 420.5 cents = $4.205 -> rounds half-up to 4.21
        match &batch.days[0] {
            (
                d,
                DayOutcome::Certified {
                    coverage,
                    observations,
                    ..
                },
            ) => {
                assert_eq!(format_date(*d), "2026-12-27");
                assert_eq!(*coverage, CoverageState::Complete);
                let c = observations.iter().find(|o| o.metric == "cost").unwrap();
                assert_eq!(c.value, "4.21");
                let u = observations.iter().find(|o| o.metric == "usage").unwrap();
                assert_eq!(u.value, "125000");
            }
            _ => panic!("expected complete"),
        }
        // 28 Dec: partial/settling, $1.82
        match &batch.days[1] {
            (
                d,
                DayOutcome::Certified {
                    coverage,
                    observations,
                    ..
                },
            ) => {
                assert_eq!(format_date(*d), "2026-12-28");
                assert_eq!(*coverage, CoverageState::Partial(PartialReason::Settling));
                assert_eq!(observations[0].value, "1.82");
            }
            _ => panic!("expected settling"),
        }
    }
}
