//! OpenAI organization costs, completions usage, and embeddings usage adapter
//! (Contract §3.3, §6.2, §8.2, §8.4).
//!
//! - Fetches `/v1/organization/costs`, `/v1/organization/usage/completions`, and
//!   `/v1/organization/usage/embeddings` with strict cursor pagination.
//! - Keeps exact decimal text from JSON `RawValue` (never `f64`).
//! - Aligns cost entity names to identified model names; stores generic or undetailed
//!   line items under `"Unattributed"` without guessing across models.
//! - Requires a bucket from all three reports for every certified day (never turns missing
//!   buckets into synthetic measured zeros).
//! - `input_tokens` already includes `input_cached_tokens`, so cached tokens are not added again.

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::path::Path;
use std::pin::Pin;

use reqwest::Method;
use serde::Deserialize;
use serde_json::value::RawValue;
use time::{Date, Duration, OffsetDateTime};

use crate::adapters::{
    Adapter, AdapterContext, UsageReport, advance_page_token, build_daily_work_batch,
    percent_encode_component,
};
use crate::clock::start_of_utc_day;
use crate::http::send_with_retry;
use crate::money::Decimal;
use crate::redact::reject_credential_echo;
use crate::secrets::read_token_file;
use crate::store::missing_credential_error;
use crate::types::{FetchError, FetchWindow, FetchedBatch, PartialReason, SourceId};

const MAX_CHUNK_DAYS: i64 = 180;
const MAX_PAGES: usize = 50;

pub struct OpenAiAdapter;

#[derive(Debug, Deserialize)]
struct CostsPage {
    data: Vec<CostBucket>,
    #[serde(default)]
    has_more: bool,
    #[serde(default)]
    next_page: Option<String>,
}

#[derive(Debug, Deserialize)]
struct CostBucket {
    start_time: i64,
    results: Vec<CostItem>,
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
}

#[derive(Debug, Deserialize)]
struct UsageBucket {
    start_time: i64,
    results: Vec<UsageItem>,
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

/// Extract an identified OpenAI model name from a cost item's `model` or `line_item`.
///
/// OpenAI `costs?group_by[]=line_item` returns strings like `"gpt-5, input"`,
/// `"text-embedding-3-small, input"`, `"gpt-5-mini"`, or generic items like
/// `"Storage"` / `"Vector Store"` / `"Support"`. Only identified models map to a
/// model entity; generic descriptions map to `"Unattributed"`.
fn attribute_cost_entity(
    model: Option<&str>,
    line_item: Option<&str>,
    known_usage_models: &BTreeSet<String>,
) -> String {
    if let Some(m) = model.map(str::trim).filter(|s| !s.is_empty()) {
        return m.to_owned();
    }
    let Some(raw) = line_item.map(str::trim).filter(|s| !s.is_empty()) else {
        return "Unattributed".to_owned();
    };
    // Strip billing sub-dimension suffix (e.g. "gpt-5, input" -> "gpt-5").
    let candidate = raw.split(',').next().unwrap_or(raw).trim();
    if candidate.is_empty() {
        return "Unattributed".to_owned();
    }
    if known_usage_models.contains(candidate) || looks_like_openai_model(candidate) {
        candidate.to_owned()
    } else {
        "Unattributed".to_owned()
    }
}

fn looks_like_openai_model(s: &str) -> bool {
    if s.contains(char::is_whitespace) {
        return false;
    }
    let lower = s.to_ascii_lowercase();
    const PREFIXES: &[&str] = &[
        "gpt-",
        "chatgpt-",
        "o1",
        "o3",
        "o4",
        "text-embedding-",
        "whisper-",
        "tts-",
        "dall-e-",
        "codex-",
        "omni-moderation-",
        "ft:",
    ];
    PREFIXES.iter().any(|p| lower.starts_with(p))
}

/// Pure combiner for OpenAI costs, completions usage, and embeddings usage pages.
pub fn build_openai_batch(
    cost_pages: &[String],
    completions_pages: &[String],
    embeddings_pages: &[String],
    window: FetchWindow,
    secrets: &[&str],
) -> Result<FetchedBatch, FetchError> {
    let utc_today = window.now_utc.date();
    let mut costs: BTreeMap<(Date, String), Decimal> = BTreeMap::new();
    let mut tokens: BTreeMap<(Date, String), u128> = BTreeMap::new();
    let mut malformed: BTreeSet<Date> = BTreeSet::new();
    let mut seen_cost_days: BTreeSet<Date> = BTreeSet::new();
    let mut seen_completions_days: BTreeSet<Date> = BTreeSet::new();
    let mut seen_embeddings_days: BTreeSet<Date> = BTreeSet::new();
    let mut known_usage_models: BTreeSet<String> = BTreeSet::new();

    // Parse usage pages first so known usage model identifiers inform line_item attribution.
    for (pages, is_completions, seen_days) in [
        (completions_pages, true, &mut seen_completions_days),
        (embeddings_pages, false, &mut seen_embeddings_days),
    ] {
        let mut report = UsageReport::default();
        for body in pages {
            let page: UsagePage = serde_json::from_str(body)
                .map_err(|_| FetchError::parse("invalid openai usage JSON"))?;
            for bucket in &page.data {
                let day = unix_to_utc_date(bucket.start_time)?;
                if day > utc_today {
                    return Err(FetchError::parse(
                        "openai usage response returned future bucket date",
                    ));
                }
                report.seen.insert(day);
                for item in &bucket.results {
                    // The reference documents both totals for completions and only the input total for
                    // embeddings. A result without them is no measurement.
                    let output = item.output_tokens.or((!is_completions).then_some(0));
                    let total = match (item.input_tokens, output) {
                        (Some(input), Some(output)) => Some(u128::from(input) + u128::from(output)),
                        _ => None,
                    };
                    let entity = item
                        .model
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or("Unattributed")
                        .to_owned();
                    reject_credential_echo(&entity, secrets, "openai usage model")?;
                    if entity != "Unattributed" {
                        known_usage_models.insert(entity.clone());
                    }
                    report.add(day, entity, total);
                }
            }
        }
        *seen_days = report.finish(&mut tokens, &mut malformed);
    }

    for body in cost_pages {
        let page: CostsPage = serde_json::from_str(body)
            .map_err(|_| FetchError::parse("invalid openai costs JSON"))?;
        for bucket in &page.data {
            let day = unix_to_utc_date(bucket.start_time)?;
            if day > utc_today {
                return Err(FetchError::parse(
                    "openai costs response returned future bucket date",
                ));
            }
            seen_cost_days.insert(day);
            for item in &bucket.results {
                if !item.amount.currency.eq_ignore_ascii_case("USD") {
                    return Err(FetchError::parse("openai returned non-USD currency"));
                }
                let dec = Decimal::parse_raw_json(&item.amount.value)
                    .map_err(|_| FetchError::parse("invalid openai cost amount"))?;
                if let Some(ref raw_li) = item.line_item {
                    reject_credential_echo(raw_li, secrets, "openai cost line_item")?;
                }
                if let Some(ref raw_m) = item.model {
                    reject_credential_echo(raw_m, secrets, "openai cost model")?;
                }
                let entity = attribute_cost_entity(
                    item.model.as_deref(),
                    item.line_item.as_deref(),
                    &known_usage_models,
                );
                let entry = costs.entry((day, entity)).or_insert(Decimal::ZERO);
                *entry = entry
                    .checked_add(dec)
                    .map_err(|_| FetchError::parse("openai cost arithmetic overflow"))?;
            }
        }
    }

    build_daily_work_batch(
        window,
        &costs,
        &tokens,
        &[seen_cost_days, seen_completions_days, seen_embeddings_days],
        &malformed,
        &BTreeSet::new(),
        PartialReason::Open,
        SourceId::OpenAi.default_lag_s(),
        true,
        Some(window.now_utc),
        "openai",
    )
}

/// Check that `body` is a costs page with well-formed buckets (live smoke probe).
pub fn validate_costs_page(body: &str) -> Result<(), FetchError> {
    let page: CostsPage =
        serde_json::from_str(body).map_err(|_| FetchError::parse("invalid openai costs JSON"))?;
    for bucket in &page.data {
        unix_to_utc_date(bucket.start_time)?;
        for item in &bucket.results {
            Decimal::parse_raw_json(&item.amount.value)
                .map_err(|_| FetchError::parse("invalid openai cost amount"))?;
        }
    }
    Ok(())
}

fn unix_to_utc_date(ts: i64) -> Result<Date, FetchError> {
    OffsetDateTime::from_unix_timestamp(ts)
        .map(|dt| dt.date())
        .map_err(|_| FetchError::parse("invalid openai unix timestamp"))
}

#[allow(clippy::too_many_arguments)]
async fn fetch_paginated_usage(
    ctx: &AdapterContext<'_>,
    base: &str,
    path: &str,
    endpoint_label: &str,
    start_unix: i64,
    end_unix: i64,
    token: &str,
    secrets: &[&str],
    out_pages: &mut Vec<String>,
) -> Result<(), FetchError> {
    let mut page_token: Option<String> = None;
    let mut seen_tokens = BTreeSet::new();
    let mut pages_fetched = 0usize;
    loop {
        let mut url = format!(
            "{base}{path}?start_time={start_unix}&end_time={end_unix}&bucket_width=1d&group_by[]=model"
        );
        if let Some(ref p) = page_token {
            url.push_str(&format!("&page={}", percent_encode_component(p)));
        }
        let resp = send_with_retry(
            ctx.http,
            Method::GET,
            &url,
            endpoint_label,
            ctx.retry,
            secrets,
            ctx.endpoints.loopback_only,
            &ctx.cancel,
            |_attempt, req| Ok(req.header("Authorization", format!("Bearer {token}"))),
        )
        .await?;
        pages_fetched += 1;
        let meta: UsagePage = serde_json::from_str(&resp.body)
            .map_err(|_| FetchError::parse("invalid openai usage JSON"))?;
        out_pages.push(resp.body);
        page_token = advance_page_token(
            meta.has_more,
            meta.next_page,
            &mut seen_tokens,
            MAX_PAGES,
            pages_fetched,
            endpoint_label,
        )?;
        if page_token.is_none() {
            break;
        }
    }
    Ok(())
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
            let base = ctx.endpoints.url_for(SourceId::OpenAi)?;
            let Some(token_path) = ctx.config.openai.token_file.as_deref() else {
                return Err(missing_credential_error(SourceId::OpenAi));
            };
            let token = read_token_file(Path::new(token_path))
                .map_err(|_| missing_credential_error(SourceId::OpenAi))?;
            let secrets = ctx.secret_refs(&[token.as_str()]);

            let mut cost_pages = Vec::new();
            let mut completions_pages = Vec::new();
            let mut embeddings_pages = Vec::new();

            let eff_to = window.to.min(window.now_utc.date());
            let mut chunk_start = window.from;
            while chunk_start <= eff_to {
                let chunk_end = (chunk_start + Duration::days(MAX_CHUNK_DAYS - 1)).min(eff_to);
                let start_unix = start_of_utc_day(chunk_start).unix_timestamp();
                let end_unix =
                    start_of_utc_day(chunk_end.next_day().unwrap_or(chunk_end)).unix_timestamp();

                // 1. Organization costs (strictly paginated)
                let mut page_token: Option<String> = None;
                let mut seen_cost_tokens = BTreeSet::new();
                let mut pages_fetched = 0usize;
                loop {
                    let mut url = format!(
                        "{base}/v1/organization/costs?start_time={start_unix}&end_time={end_unix}&bucket_width=1d&group_by[]=line_item"
                    );
                    if let Some(ref p) = page_token {
                        url.push_str(&format!("&page={}", percent_encode_component(p)));
                    }
                    let resp = send_with_retry(
                        ctx.http,
                        Method::GET,
                        &url,
                        "openai/costs",
                        ctx.retry,
                        &secrets,
                        ctx.endpoints.loopback_only,
                        &ctx.cancel,
                        |_attempt, req| Ok(req.header("Authorization", format!("Bearer {token}"))),
                    )
                    .await?;
                    pages_fetched += 1;
                    let meta: CostsPage = serde_json::from_str(&resp.body)
                        .map_err(|_| FetchError::parse("invalid openai costs JSON"))?;
                    cost_pages.push(resp.body);
                    page_token = advance_page_token(
                        meta.has_more,
                        meta.next_page,
                        &mut seen_cost_tokens,
                        MAX_PAGES,
                        pages_fetched,
                        "openai/costs",
                    )?;
                    if page_token.is_none() {
                        break;
                    }
                }

                // 2. Completions usage (strictly paginated)
                fetch_paginated_usage(
                    ctx,
                    base,
                    "/v1/organization/usage/completions",
                    "openai/usage_completions",
                    start_unix,
                    end_unix,
                    &token,
                    &secrets,
                    &mut completions_pages,
                )
                .await?;

                // 3. Embeddings usage (strictly paginated, Astra #9)
                fetch_paginated_usage(
                    ctx,
                    base,
                    "/v1/organization/usage/embeddings",
                    "openai/usage_embeddings",
                    start_unix,
                    end_unix,
                    &token,
                    &secrets,
                    &mut embeddings_pages,
                )
                .await?;

                chunk_start = match chunk_end.next_day() {
                    Some(n) => n,
                    None => break,
                };
            }

            build_openai_batch(
                &cost_pages,
                &completions_pages,
                &embeddings_pages,
                window,
                &secrets,
            )
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::{parse_date, parse_rfc3339};
    use crate::types::{CoverageState, DayOutcome};

    #[test]
    fn attributes_models_and_generic_line_items_and_requires_buckets() {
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
                        {{"amount": {{"value": 1.50, "currency": "usd"}}, "line_item": "gpt-5, input"}},
                        {{"amount": {{"value": 0.40, "currency": "usd"}}, "line_item": "text-embedding-3, input"}},
                        {{"amount": {{"value": 0.25, "currency": "usd"}}, "line_item": "Vector Store Storage"}}
                    ]}},
                    {{"start_time": {day28}, "results": []}}
                ],
                "has_more": false
            }}"#
        );
        let completions = format!(
            r#"{{"data": [
                {{"start_time": {day27}, "results": [{{"model": "gpt-5", "input_tokens": 100, "input_cached_tokens": 20, "output_tokens": 3}}]}},
                {{"start_time": {day28}, "results": []}}
            ], "has_more": false}}"#
        );
        let embeddings = format!(
            r#"{{"data": [
                {{"start_time": {day27}, "results": [{{"model": "text-embedding-3", "input_tokens": 25000}}]}},
                {{"start_time": {day28}, "results": []}}
            ], "has_more": false}}"#
        );
        let batch =
            build_openai_batch(&[costs], &[completions], &[embeddings], window, &[]).unwrap();
        match &batch.days[0] {
            (_, DayOutcome::Certified { observations, .. }) => {
                assert!(
                    observations
                        .iter()
                        .any(|o| o.entity == "gpt-5" && o.metric == "cost" && o.value == "1.50")
                );
                assert!(observations.iter().any(|o| o.entity == "text-embedding-3"
                    && o.metric == "cost"
                    && o.value == "0.40"));
                // `input_tokens` includes the cached ones: 100 + 3, not 100 + 20 + 3.
                assert!(
                    observations
                        .iter()
                        .any(|o| o.entity == "gpt-5" && o.metric == "usage" && o.value == "103")
                );
                assert!(observations.iter().any(|o| o.entity == "text-embedding-3"
                    && o.metric == "usage"
                    && o.value == "25000"));
                assert!(observations.iter().any(|o| o.entity == "Unattributed"
                    && o.metric == "cost"
                    && o.value == "0.25"));
            }
            _ => panic!("expected certified"),
        }
        // Open today with explicit empty bucket stores 0.00.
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

    #[test]
    fn missing_bucket_never_becomes_complete_or_open_zero() {
        let now = parse_rfc3339("2026-12-28T01:02:00Z").unwrap();
        let day27 = start_of_utc_day(parse_date("2026-12-27").unwrap()).unix_timestamp();
        let window = FetchWindow {
            from: parse_date("2026-12-26").unwrap(),
            to: parse_date("2026-12-28").unwrap(),
            now_utc: now,
            local_offset_minutes: 480,
            is_backfill: false,
        };
        // Only 27 Dec present; 26 Dec and 28 Dec missing!
        let costs =
            format!(r#"{{"data": [{{"start_time": {day27}, "results": []}}], "has_more": false}}"#);
        // Costs and both usage reports answer 27 Dec with a verified empty bucket.
        let usage = costs.clone();
        let batch = build_openai_batch(
            std::slice::from_ref(&costs),
            std::slice::from_ref(&usage),
            std::slice::from_ref(&usage),
            window,
            &[],
        )
        .unwrap();
        assert!(batch.incomplete);
        assert!(matches!(batch.days[0].1, DayOutcome::Incomplete { .. }));
        assert!(matches!(
            batch.days[1].1,
            DayOutcome::Certified {
                coverage: CoverageState::Complete,
                ..
            }
        ));
        assert!(matches!(batch.days[2].1, DayOutcome::Incomplete { .. }));

        // Costs alone do not certify 27 Dec: either usage report without its bucket leaves it open.
        let none = r#"{"data": [], "has_more": false}"#.to_owned();
        for (completions, embeddings) in [(&none, &usage), (&usage, &none)] {
            let batch = build_openai_batch(
                std::slice::from_ref(&costs),
                std::slice::from_ref(completions),
                std::slice::from_ref(embeddings),
                window,
                &[],
            )
            .unwrap();
            assert!(matches!(batch.days[1].1, DayOutcome::Incomplete { .. }));
        }

        // Completely empty costs response for closed window is a parse error.
        let empty = r#"{"data": [], "has_more": false}"#.to_owned();
        assert!(
            build_openai_batch(
                std::slice::from_ref(&empty),
                std::slice::from_ref(&empty),
                std::slice::from_ref(&empty),
                window,
                &[]
            )
            .is_err()
        );
    }
}
