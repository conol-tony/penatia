//! Anthropic Admin API usage and cost adapter (Contract §3.3, §6.2, §8.2, §8.4).
//!
//! Matches the documented Anthropic Admin Usage and Cost API:
//! - Sends only `x-api-key` and `anthropic-version: 2023-06-01` (no undocumented beta header).
//! - Chunks requests to at most 31 days per call and validates strict cursor pagination.
//! - Converts cost report decimal cents strings to USD exactly once (`div_by_100`).
//! - Parses disjoint documented usage counters including nested `cache_creation`
//!   (`ephemeral_5m_input_tokens` and `ephemeral_1h_input_tokens`).
//! - The API does not say when it published a bucket, so `data_as_of` is set only when a bucket
//!   declares a cut-off before the end of its day; otherwise the stored value stays.
//! - A closed day is final [`SETTLE_HOURS`] after its cut-off (the declared one, or midnight) and
//!   `partial`/`settling` before that.
//! - Certifies a day only when both the cost and the usage report returned its bucket. Missing
//!   buckets inside `lag_s` (86400 s) are settling, older ones incomplete.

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
use crate::clock::{format_date, parse_date, parse_rfc3339, start_of_utc_day};
use crate::http::send_with_retry;
use crate::money::Decimal;
use crate::redact::reject_credential_echo;
use crate::secrets::read_token_file;
use crate::store::missing_credential_error;
use crate::types::{FetchError, FetchWindow, FetchedBatch, PartialReason, SourceId};

const ANTHROPIC_VERSION: &str = "2023-06-01";
const MAX_CHUNK_DAYS: i64 = 31;
const MAX_PAGES: usize = 50;
/// Cost and usage settle in about four hours (`activity.source.note`, §8.2).
const SETTLE_HOURS: i64 = 4;

pub struct AnthropicAdapter;

#[derive(Debug, Deserialize)]
struct CostReportPage {
    data: Vec<CostBucket>,
    #[serde(default)]
    has_more: bool,
    #[serde(default)]
    next_page: Option<String>,
}

#[derive(Debug, Deserialize)]
struct CostBucket {
    starting_at: String,
    #[serde(default)]
    ending_at: Option<String>,
    results: Vec<CostResult>,
}

#[derive(Debug, Deserialize)]
struct CostResult {
    /// Decimal string in lowest currency units (USD cents).
    amount: Box<RawValue>,
    #[serde(default)]
    currency: Option<String>,
    #[serde(default)]
    model: Option<String>,
}

#[derive(Debug, Deserialize)]
struct UsageReportPage {
    data: Vec<UsageBucket>,
    #[serde(default)]
    has_more: bool,
    #[serde(default)]
    next_page: Option<String>,
}

#[derive(Debug, Deserialize)]
struct UsageBucket {
    starting_at: String,
    #[serde(default)]
    ending_at: Option<String>,
    results: Vec<UsageResult>,
}

#[derive(Debug, Deserialize)]
struct UsageResult {
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    uncached_input_tokens: Option<u64>,
    #[serde(default)]
    cache_read_input_tokens: Option<u64>,
    #[serde(default)]
    output_tokens: Option<u64>,
    #[serde(default)]
    cache_creation: Option<CacheCreationTokens>,
}

#[derive(Debug, Deserialize)]
struct CacheCreationTokens {
    #[serde(default)]
    ephemeral_5m_input_tokens: Option<u64>,
    #[serde(default)]
    ephemeral_1h_input_tokens: Option<u64>,
}

/// Pure combiner for collected Anthropic cost and usage pages over `window`.
pub fn build_anthropic_batch(
    cost_pages: &[String],
    usage_pages: &[String],
    window: FetchWindow,
    secrets: &[&str],
) -> Result<FetchedBatch, FetchError> {
    let utc_today = window.now_utc.date();
    let mut costs: BTreeMap<(Date, String), Decimal> = BTreeMap::new();
    let mut tokens: BTreeMap<(Date, String), u128> = BTreeMap::new();
    let mut seen_cost_days: BTreeSet<Date> = BTreeSet::new();
    let mut usage = UsageReport::default();
    let mut malformed: BTreeSet<Date> = BTreeSet::new();
    // Cut-offs that buckets declare before the end of their day.
    let mut cutoffs: BTreeMap<Date, OffsetDateTime> = BTreeMap::new();

    for body in cost_pages {
        let page: CostReportPage = serde_json::from_str(body)
            .map_err(|_| FetchError::parse("invalid anthropic cost_report JSON"))?;
        for bucket in &page.data {
            let day = parse_bucket_date(&bucket.starting_at)?;
            if day > utc_today {
                return Err(FetchError::parse(
                    "anthropic cost_report returned future bucket date",
                ));
            }
            seen_cost_days.insert(day);
            note_cutoff(
                &mut cutoffs,
                day,
                bucket.ending_at.as_deref(),
                window.now_utc,
            )?;

            for item in &bucket.results {
                let ccy = item.currency.as_deref().unwrap_or("USD");
                if !ccy.eq_ignore_ascii_case("USD") {
                    return Err(FetchError::parse("anthropic returned non-USD currency"));
                }
                let raw_dec = Decimal::parse_raw_json(&item.amount)
                    .map_err(|_| FetchError::parse("invalid anthropic cost amount"))?;
                let usd = raw_dec.div_by_100();
                // Map only explicit `model` values; arbitrary descriptions without `model`
                // belong under "Unattributed".
                let entity = item
                    .model
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("Unattributed")
                    .to_owned();
                reject_credential_echo(&entity, secrets, "anthropic cost model")?;
                let entry = costs.entry((day, entity)).or_insert(Decimal::ZERO);
                *entry = entry
                    .checked_add(usd)
                    .map_err(|_| FetchError::parse("anthropic cost arithmetic overflow"))?;
            }
        }
    }

    for body in usage_pages {
        let page: UsageReportPage = serde_json::from_str(body)
            .map_err(|_| FetchError::parse("invalid anthropic usage_report JSON"))?;
        for bucket in &page.data {
            let day = parse_bucket_date(&bucket.starting_at)?;
            if day > utc_today {
                return Err(FetchError::parse(
                    "anthropic usage_report returned future bucket date",
                ));
            }
            usage.seen.insert(day);
            note_cutoff(
                &mut cutoffs,
                day,
                bucket.ending_at.as_deref(),
                window.now_utc,
            )?;
            for item in &bucket.results {
                // The reference documents all of these for every result; the two parts of
                // `cache_creation` default to 0. A result without them is no measurement.
                let total = match (
                    item.uncached_input_tokens,
                    item.cache_read_input_tokens,
                    item.output_tokens,
                    item.cache_creation.as_ref(),
                ) {
                    (Some(uncached), Some(read), Some(output), Some(created)) => Some(
                        u128::from(uncached)
                            + u128::from(read)
                            + u128::from(output)
                            + u128::from(created.ephemeral_5m_input_tokens.unwrap_or(0))
                            + u128::from(created.ephemeral_1h_input_tokens.unwrap_or(0)),
                    ),
                    _ => None,
                };
                let entity = item
                    .model
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("Unattributed")
                    .to_owned();
                reject_credential_echo(&entity, secrets, "anthropic usage model")?;
                usage.add(day, entity, total);
            }
        }
    }

    let seen_usage_days = usage.finish(&mut tokens, &mut malformed);

    let unsettled: BTreeSet<Date> = seen_cost_days
        .iter()
        .copied()
        .filter(|day| {
            let cutoff = cutoffs.get(day).copied().unwrap_or_else(|| day_end(*day));
            window.now_utc < cutoff + Duration::hours(SETTLE_HOURS)
        })
        .collect();

    build_daily_work_batch(
        window,
        &costs,
        &tokens,
        &[seen_cost_days, seen_usage_days],
        &malformed,
        &unsettled,
        PartialReason::Settling,
        SourceId::Anthropic.default_lag_s(),
        false,
        cutoffs.values().max().copied(),
        "anthropic",
    )
}

fn parse_bucket_date(s: &str) -> Result<Date, FetchError> {
    let prefix = s.split('T').next().unwrap_or(s);
    parse_date(prefix).map_err(|_| FetchError::parse("invalid anthropic bucket starting_at date"))
}

fn day_end(day: Date) -> OffsetDateTime {
    start_of_utc_day(day.next_day().unwrap_or(day))
}

/// Remember the earliest cut-off a bucket declares inside its own day and not in the future.
fn note_cutoff(
    cutoffs: &mut BTreeMap<Date, OffsetDateTime>,
    day: Date,
    ending_at: Option<&str>,
    now_utc: OffsetDateTime,
) -> Result<(), FetchError> {
    let Some(text) = ending_at else {
        return Ok(());
    };
    let end =
        parse_rfc3339(text).map_err(|_| FetchError::parse("invalid anthropic bucket ending_at"))?;
    if end > start_of_utc_day(day) && end < day_end(day) && end <= now_utc {
        cutoffs
            .entry(day)
            .and_modify(|known| *known = (*known).min(end))
            .or_insert(end);
    }
    Ok(())
}

/// Check that `body` is a cost report page with well-formed buckets (live smoke probe).
pub fn validate_cost_page(body: &str) -> Result<(), FetchError> {
    let page: CostReportPage = serde_json::from_str(body)
        .map_err(|_| FetchError::parse("invalid anthropic cost_report JSON"))?;
    for bucket in &page.data {
        parse_bucket_date(&bucket.starting_at)?;
        for item in &bucket.results {
            Decimal::parse_raw_json(&item.amount)
                .map_err(|_| FetchError::parse("invalid anthropic cost amount"))?;
        }
    }
    Ok(())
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
            let base = ctx.endpoints.url_for(SourceId::Anthropic)?;
            let Some(token_path) = ctx.config.anthropic.token_file.as_deref() else {
                return Err(missing_credential_error(SourceId::Anthropic));
            };
            let token = read_token_file(Path::new(token_path))
                .map_err(|_| missing_credential_error(SourceId::Anthropic))?;
            let secrets = ctx.secret_refs(&[token.as_str()]);

            let mut cost_pages = Vec::new();
            let mut usage_pages = Vec::new();

            let eff_to = window.to.min(window.now_utc.date());
            let mut chunk_start = window.from;
            while chunk_start <= eff_to {
                let chunk_end = (chunk_start + Duration::days(MAX_CHUNK_DAYS - 1)).min(eff_to);
                let end_exclusive = chunk_end.next_day().unwrap_or(chunk_end);
                let start_iso = format!("{}T00:00:00Z", format_date(chunk_start));
                let end_iso = format!("{}T00:00:00Z", format_date(end_exclusive));

                // 1. Cost report (strictly paginated)
                let mut page_token: Option<String> = None;
                let mut seen_cost_tokens = BTreeSet::new();
                let mut pages_fetched = 0usize;
                loop {
                    let mut url = format!(
                        "{base}/v1/organizations/cost_report?starting_at={start_iso}&ending_at={end_iso}&bucket_width=1d&group_by[]=description"
                    );
                    if let Some(ref p) = page_token {
                        url.push_str(&format!("&page={}", percent_encode_component(p)));
                    }
                    let resp = send_with_retry(
                        ctx.http,
                        Method::GET,
                        &url,
                        "anthropic/cost_report",
                        ctx.retry,
                        &secrets,
                        ctx.endpoints.loopback_only,
                        &ctx.cancel,
                        |_attempt, req| {
                            Ok(req
                                .header("x-api-key", &token)
                                .header("anthropic-version", ANTHROPIC_VERSION))
                        },
                    )
                    .await?;
                    pages_fetched += 1;
                    let meta: CostReportPage = serde_json::from_str(&resp.body)
                        .map_err(|_| FetchError::parse("invalid anthropic cost_report JSON"))?;
                    cost_pages.push(resp.body);
                    page_token = advance_page_token(
                        meta.has_more,
                        meta.next_page,
                        &mut seen_cost_tokens,
                        MAX_PAGES,
                        pages_fetched,
                        "anthropic/cost_report",
                    )?;
                    if page_token.is_none() {
                        break;
                    }
                }

                // 2. Usage report (strictly paginated)
                let mut usage_page_token: Option<String> = None;
                let mut seen_usage_tokens = BTreeSet::new();
                let mut usage_pages_fetched = 0usize;
                loop {
                    let mut url = format!(
                        "{base}/v1/organizations/usage_report/messages?starting_at={start_iso}&ending_at={end_iso}&bucket_width=1d&group_by[]=model"
                    );
                    if let Some(ref p) = usage_page_token {
                        url.push_str(&format!("&page={}", percent_encode_component(p)));
                    }
                    let resp = send_with_retry(
                        ctx.http,
                        Method::GET,
                        &url,
                        "anthropic/usage_report",
                        ctx.retry,
                        &secrets,
                        ctx.endpoints.loopback_only,
                        &ctx.cancel,
                        |_attempt, req| {
                            Ok(req
                                .header("x-api-key", &token)
                                .header("anthropic-version", ANTHROPIC_VERSION))
                        },
                    )
                    .await?;
                    usage_pages_fetched += 1;
                    let meta: UsageReportPage = serde_json::from_str(&resp.body)
                        .map_err(|_| FetchError::parse("invalid anthropic usage_report JSON"))?;
                    usage_pages.push(resp.body);
                    usage_page_token = advance_page_token(
                        meta.has_more,
                        meta.next_page,
                        &mut seen_usage_tokens,
                        MAX_PAGES,
                        usage_pages_fetched,
                        "anthropic/usage_report",
                    )?;
                    if usage_page_token.is_none() {
                        break;
                    }
                }

                chunk_start = match chunk_end.next_day() {
                    Some(n) => n,
                    None => break,
                };
            }

            build_anthropic_batch(&cost_pages, &usage_pages, window, &secrets)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{CoverageState, DayOutcome};

    #[test]
    fn converts_cents_sums_nested_cache_creation_and_takes_data_as_of_from_a_declared_cutoff() {
        let now = parse_rfc3339("2026-12-28T01:02:00Z").unwrap();
        let window = FetchWindow {
            from: parse_date("2026-12-27").unwrap(),
            to: parse_date("2026-12-28").unwrap(),
            now_utc: now,
            local_offset_minutes: 480,
            is_backfill: false,
        };
        let cost = r#"{
            "data": [
                {
                    "starting_at": "2026-12-27T00:00:00Z",
                    "ending_at": "2026-12-27T21:00:00Z",
                    "results": [
                        {"amount": "520.5", "currency": "USD", "model": "claude-opus"},
                        {"amount": "-100", "currency": "USD", "model": "claude-opus"},
                        {"amount": "50", "currency": "USD", "description": "Workspace support fee"}
                    ]
                }
            ],
            "has_more": false,
            "next_page": null
        }"#
        .to_owned();
        let usage = r#"{
            "data": [
                {
                    "starting_at": "2026-12-27T00:00:00Z",
                    "ending_at": "2026-12-27T21:00:00Z",
                    "results": [
                        {
                            "model": "claude-opus",
                            "uncached_input_tokens": 100000,
                            "cache_read_input_tokens": 10000,
                            "output_tokens": 25000,
                            "cache_creation": {
                                "ephemeral_5m_input_tokens": 3000,
                                "ephemeral_1h_input_tokens": 2000
                            }
                        }
                    ]
                }
            ],
            "has_more": false,
            "next_page": null
        }"#
        .to_owned();
        let batch = build_anthropic_batch(&[cost], &[usage], window, &[]).unwrap();
        // The §8.2 value: the declared cut-off, never the end of the day or a guess.
        assert_eq!(
            batch.data_as_of,
            Some(parse_rfc3339("2026-12-27T21:00:00Z").unwrap())
        );

        // 27 Dec: claude-opus = (520.5 - 100) cents = $4.21; description-only row = Unattributed $0.50;
        // tokens = 100000 + 10000 + 25000 + 3000 + 2000 = 140000.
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
                let c = observations
                    .iter()
                    .find(|o| o.metric == "cost" && o.entity == "claude-opus")
                    .unwrap();
                assert_eq!(c.value, "4.21");
                let unattr = observations
                    .iter()
                    .find(|o| o.metric == "cost" && o.entity == "Unattributed")
                    .unwrap();
                assert_eq!(unattr.value, "0.50");
                let u = observations.iter().find(|o| o.metric == "usage").unwrap();
                assert_eq!(u.value, "140000");
            }
            _ => panic!("expected complete"),
        }
        // 28 Dec (today) has no bucket yet: settling, and nothing stored before is removed.
        assert_eq!(format_date(batch.days[1].0), "2026-12-28");
        assert!(matches!(batch.days[1].1, DayOutcome::SettlingIfNotComplete));
    }

    #[test]
    fn closed_day_settles_four_hours_after_its_end_and_reports_no_invented_publication_time() {
        let page = |end: &str| {
            format!(
                r#"{{"data": [{{"starting_at": "2026-12-27T00:00:00Z", "ending_at": "{end}", "results": []}}], "has_more": false}}"#
            )
        };
        let state = |now: &str, end: &str| {
            let window = FetchWindow {
                from: parse_date("2026-12-27").unwrap(),
                to: parse_date("2026-12-27").unwrap(),
                now_utc: parse_rfc3339(now).unwrap(),
                local_offset_minutes: 480,
                is_backfill: false,
            };
            let batch = build_anthropic_batch(&[page(end)], &[page(end)], window, &[]).unwrap();
            let DayOutcome::Certified { coverage, .. } = batch.days[0].1 else {
                panic!("expected a certified day");
            };
            (coverage, batch.data_as_of)
        };
        let settling = CoverageState::Partial(PartialReason::Settling);
        let midnight = "2026-12-28T00:00:00Z";
        assert_eq!(state("2026-12-28T01:02:00Z", midnight), (settling, None));
        assert_eq!(
            state("2026-12-28T04:02:00Z", midnight),
            (CoverageState::Complete, None)
        );
        // An end that lies in the future is no publication time either.
        assert_eq!(
            state("2026-12-27T20:00:00Z", "2026-12-27T22:00:00Z"),
            (settling, None)
        );
    }

    #[test]
    fn cost_without_a_usage_bucket_does_not_certify_the_day() {
        let window = FetchWindow {
            from: parse_date("2026-12-25").unwrap(),
            to: parse_date("2026-12-25").unwrap(),
            now_utc: parse_rfc3339("2026-12-28T01:02:00Z").unwrap(),
            local_offset_minutes: 480,
            is_backfill: false,
        };
        let cost = r#"{"data": [{"starting_at": "2026-12-25T00:00:00Z", "results": []}]}"#;
        let usage = r#"{"data": []}"#;
        let batch =
            build_anthropic_batch(&[cost.to_owned()], &[usage.to_owned()], window, &[]).unwrap();
        assert!(matches!(batch.days[0].1, DayOutcome::Incomplete { .. }));
    }

    #[test]
    fn missing_closed_bucket_inside_lag_is_settling_and_outside_lag_is_incomplete() {
        let now = parse_rfc3339("2026-12-28T01:02:00Z").unwrap();
        let window = FetchWindow {
            from: parse_date("2026-12-25").unwrap(),
            to: parse_date("2026-12-28").unwrap(),
            now_utc: now,
            local_offset_minutes: 480,
            is_backfill: false,
        };
        // Only 26 Dec has a bucket; 25 Dec (outside lag) and 27 Dec (inside lag) are missing!
        let cost = r#"{
            "data": [
                {"starting_at": "2026-12-26T00:00:00Z", "ending_at": "2026-12-27T00:00:00Z", "results": []}
            ],
            "has_more": false
        }"#
        .to_owned();
        let usage = cost.clone();
        let batch = build_anthropic_batch(&[cost], &[usage], window, &[]).unwrap();
        assert!(batch.incomplete);
        // 25 Dec: outside lag -> Incomplete
        assert!(matches!(batch.days[0].1, DayOutcome::Incomplete { .. }));
        // 26 Dec: present -> Complete
        assert!(matches!(
            batch.days[1].1,
            DayOutcome::Certified {
                coverage: CoverageState::Complete,
                ..
            }
        ));
        // 27 Dec: inside lag -> SettlingIfNotComplete (never complete/zero, protects complete!)
        assert!(matches!(batch.days[2].1, DayOutcome::SettlingIfNotComplete));
        // 28 Dec: today, no bucket yet -> settling as well
        assert!(matches!(batch.days[3].1, DayOutcome::SettlingIfNotComplete));
    }

    #[test]
    fn empty_data_when_no_buckets_returned_keeps_data_as_of_none() {
        let now = parse_rfc3339("2026-12-28T01:02:00Z").unwrap();
        let window = FetchWindow {
            from: parse_date("2026-12-27").unwrap(),
            to: parse_date("2026-12-28").unwrap(),
            now_utc: now,
            local_offset_minutes: 480,
            is_backfill: false,
        };
        let empty = r#"{"data": [], "has_more": false}"#.to_owned();
        let batch = build_anthropic_batch(
            std::slice::from_ref(&empty),
            std::slice::from_ref(&empty),
            window,
            &[],
        )
        .unwrap();
        assert_eq!(batch.data_as_of, None);
        assert!(matches!(batch.days[0].1, DayOutcome::SettlingIfNotComplete));
    }
}
