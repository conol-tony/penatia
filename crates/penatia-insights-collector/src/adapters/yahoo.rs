//! Yahoo Finance closing-price adapter (Contract §3.3, §6.2, §8.2, §8.6, §11 P4).
//!
//! - Off by default unless `yahoo.enabled = true`.
//! - Local day basis (`day_basis = 'local'`).
//! - Stores prices under the exchange trading date via `wealth.put_price`.
//! - Never carries forward prices onto non-trading days.

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::pin::Pin;

use reqwest::Method;
use serde::Deserialize;
use serde_json::json;
use serde_json::value::RawValue;
use time::{Date, OffsetDateTime, UtcOffset};

use crate::adapters::{Adapter, AdapterContext};
use crate::clock::{
    date_range_inclusive, end_of_day_utc, format_date, local_date, start_of_utc_day, sub_days,
};
use crate::http::send_with_retry;
use crate::money::Decimal;
use crate::types::{
    CoverageState, DayOutcome, FetchError, FetchWindow, FetchedBatch, PartialReason, PriceRow,
    SourceId,
};

pub struct YahooAdapter;

#[derive(Debug, Deserialize)]
struct ChartResponse {
    chart: ChartBody,
}

#[derive(Debug, Deserialize)]
struct ChartBody {
    #[serde(default)]
    result: Option<Vec<ChartResult>>,
    #[serde(default)]
    error: Option<serde_json::Value>,
}

#[derive(Debug, Deserialize)]
struct ChartResult {
    meta: ChartMeta,
    #[serde(default)]
    timestamp: Vec<i64>,
    indicators: ChartIndicators,
}

#[derive(Debug, Deserialize)]
struct ChartMeta {
    currency: String,
    #[serde(default)]
    gmtoffset: Option<i32>,
}

#[derive(Debug, Deserialize)]
struct ChartIndicators {
    quote: Vec<ChartQuote>,
}

#[derive(Debug, Deserialize)]
struct ChartQuote {
    #[serde(default)]
    close: Vec<Option<Box<RawValue>>>,
}

/// Pure parser for a single Yahoo chart response for `(symbol, expected_ccy)`.
pub fn parse_yahoo_chart(
    body: &str,
    symbol: &str,
    expected_ccy: &str,
) -> Result<Vec<PriceRow>, FetchError> {
    let parsed: ChartResponse = serde_json::from_str(body)
        .map_err(|e| FetchError::parse(format!("invalid yahoo chart JSON for {symbol}: {e}")))?;

    if let Some(err) = parsed.chart.error
        && !err.is_null()
    {
        return Err(FetchError::upstream(
            None,
            format!("yahoo chart returned error for {symbol}"),
        ));
    }

    let results = parsed
        .chart
        .result
        .ok_or_else(|| FetchError::parse(format!("yahoo chart missing result for {symbol}")))?;
    let Some(res) = results.first() else {
        return Err(FetchError::parse(format!(
            "yahoo chart empty result for {symbol}"
        )));
    };

    if !res.meta.currency.eq_ignore_ascii_case(expected_ccy) {
        return Err(FetchError::parse(format!(
            "yahoo currency mismatch for {symbol}: expected {expected_ccy}, got {}",
            res.meta.currency
        )));
    }

    let offset = res
        .meta
        .gmtoffset
        .and_then(|s| UtcOffset::from_whole_seconds(s).ok())
        .unwrap_or(UtcOffset::UTC);

    let Some(quote) = res.indicators.quote.first() else {
        return Ok(Vec::new());
    };

    let mut by_day: BTreeMap<Date, String> = BTreeMap::new();
    for (ts, close_opt) in res.timestamp.iter().zip(quote.close.iter()) {
        let Some(raw) = close_opt.as_deref() else {
            continue;
        };
        let dt = OffsetDateTime::from_unix_timestamp(*ts)
            .map_err(|e| FetchError::parse(format!("invalid yahoo timestamp {ts}: {e}")))?;
        let trading_day = dt.to_offset(offset).date();
        let dec = Decimal::parse_raw_json(raw)
            .map_err(|e| FetchError::parse(format!("invalid yahoo close price for {symbol}: {e}")))?;
        if !dec.is_positive() {
            return Err(FetchError::parse(format!(
                "non-positive yahoo close price for {symbol}"
            )));
        }
        by_day.insert(trading_day, dec.to_string());
    }

    Ok(by_day
        .into_iter()
        .map(|(day, value)| PriceRow {
            symbol: symbol.to_owned(),
            day,
            source: "yahoo".to_owned(),
            value,
            ccy: expected_ccy.to_owned(),
        })
        .collect())
}

impl Adapter for YahooAdapter {
    fn source(&self) -> SourceId {
        SourceId::Yahoo
    }

    fn fetch<'a>(
        &'a self,
        ctx: &'a AdapterContext<'a>,
        window: FetchWindow,
        _cursor: Option<&'a serde_json::Value>,
    ) -> Pin<Box<dyn Future<Output = Result<FetchedBatch, FetchError>> + Send + 'a>> {
        Box::pin(async move {
            let local_today = local_date(window.now_utc, window.local_offset_minutes);
            let eff_to = window.to.min(local_today);
            let query_from = if window.is_backfill {
                window.from
            } else {
                sub_days(window.from, 5)
            };

            let mut symbols: BTreeSet<(String, String)> = BTreeSet::new();
            for h in &ctx.market_holdings {
                if h.price_source == "yahoo" {
                    symbols.insert((h.symbol.clone(), h.ccy.clone()));
                }
            }

            let period1 = start_of_utc_day(query_from).unix_timestamp();
            let period2 =
                start_of_utc_day(eff_to.next_day().unwrap_or(eff_to)).unix_timestamp();

            let mut prices_by_day: BTreeMap<Date, Vec<PriceRow>> = BTreeMap::new();
            let mut latest_market_day: Option<Date> = None;

            for (symbol, ccy) in &symbols {
                let url = format!(
                    "{}/v8/finance/chart/{symbol}?period1={period1}&period2={period2}&interval=1d",
                    ctx.endpoints.yahoo
                );
                let resp =
                    send_with_retry(ctx.http, Method::GET, &url, ctx.retry, &[], |req| req).await?;
                let rows = parse_yahoo_chart(&resp.body, symbol, ccy)?;
                for row in rows {
                    latest_market_day =
                        Some(latest_market_day.map_or(row.day, |prev| prev.max(row.day)));
                    prices_by_day.entry(row.day).or_default().push(row);
                }
            }

            let mut batch = FetchedBatch::new();
            for day in date_range_inclusive(window.from, eff_to) {
                let day_prices = prices_by_day.remove(&day).unwrap_or_default();
                let coverage = if day == local_today {
                    CoverageState::Partial(PartialReason::Open)
                } else {
                    CoverageState::Complete
                };
                batch.days.push((
                    day,
                    DayOutcome::Certified {
                        coverage,
                        observations: Vec::new(),
                        events: Vec::new(),
                        prices: day_prices,
                    },
                ));
            }
            for (_day, extra) in prices_by_day {
                batch.extra_prices.extend(extra);
            }

            batch.next_cursor = Some(json!({ "last_day": format_date(eff_to) }));
            batch.data_as_of =
                latest_market_day.map(|d| end_of_day_utc(d, window.local_offset_minutes));
            Ok(batch)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::parse_date;

    #[test]
    fn parses_chart_prices_exact_and_rejects_wrong_currency() {
        // 2026-12-24T09:00:00Z (SGX close = 17:00 SGT, gmtoffset 28800)
        let ts = start_of_utc_day(parse_date("2026-12-24").unwrap()).unix_timestamp() + 9 * 3600;
        let body = format!(
            r#"{{
                "chart": {{
                    "result": [{{
                        "meta": {{"currency": "SGD", "gmtoffset": 28800}},
                        "timestamp": [{ts}, {}],
                        "indicators": {{"quote": [{{"close": [60.84, null]}}]}}
                    }}],
                    "error": null
                }}
            }}"#,
            ts + 86400
        );
        let rows = parse_yahoo_chart(&body, "D05.SI", "SGD").unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(format_date(rows[0].day), "2026-12-24");
        assert_eq!(rows[0].value, "60.84");
        assert_eq!(rows[0].source, "yahoo");

        assert!(parse_yahoo_chart(&body, "D05.SI", "USD").is_err());
    }
}
