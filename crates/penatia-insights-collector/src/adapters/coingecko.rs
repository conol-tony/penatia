//! CoinGecko crypto price adapter (Contract §3.3, §6.2, §8.2, §8.6).
//!
//! - Local day basis (`day_basis = 'local'`).
//! - Live runs fetch spot prices via `/api/v3/simple/price` and store them under `local_today`.
//! - Prices are written through `wealth.put_price` with `source = 'coingecko'`.
//! - Attribution line ("Crypto prices by CoinGecko") is documented and shown on Wealth.

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::path::Path;
use std::pin::Pin;

use reqwest::Method;
use serde::Deserialize;
use serde_json::json;
use serde_json::value::RawValue;
use time::{Date, OffsetDateTime};

use crate::adapters::{Adapter, AdapterContext};
use crate::clock::{
    date_range_inclusive, format_date, local_date, start_of_utc_day,
};
use crate::http::send_with_retry;
use crate::money::Decimal;
use crate::secrets::read_token_file;
use crate::store::missing_credential_error;
use crate::types::{
    CoverageState, DayOutcome, FetchError, FetchWindow, FetchedBatch, PartialReason, PriceRow,
    SourceId,
};

pub struct CoinGeckoAdapter;

#[derive(Debug, Deserialize)]
struct MarketChartRange {
    prices: Vec<[Box<RawValue>; 2]>,
}

/// Pure parser for CoinGecko `/api/v3/simple/price`.
pub fn parse_simple_price(
    body: &str,
    symbols: &[(String, String)],
    day: Date,
) -> Result<Vec<PriceRow>, FetchError> {
    let parsed: BTreeMap<String, BTreeMap<String, Box<RawValue>>> = serde_json::from_str(body)
        .map_err(|e| FetchError::parse(format!("invalid coingecko simple/price JSON: {e}")))?;

    let mut out = Vec::new();
    for (symbol, ccy) in symbols {
        let ccy_lower = ccy.to_ascii_lowercase();
        if let Some(coin_map) = parsed.get(symbol)
            && let Some(raw_price) = coin_map.get(&ccy_lower)
        {
            let dec = Decimal::parse_raw_json(raw_price).map_err(|e| {
                FetchError::parse(format!("invalid coingecko price for {symbol}: {e}"))
            })?;
            if !dec.is_positive() {
                return Err(FetchError::parse(format!(
                    "non-positive coingecko price for {symbol}"
                )));
            }
            out.push(PriceRow {
                symbol: symbol.clone(),
                day,
                source: "coingecko".to_owned(),
                value: dec.to_string(),
                ccy: ccy.clone(),
            });
        }
    }
    Ok(out)
}

/// Pure parser for CoinGecko `/api/v3/coins/{id}/market_chart/range` (used only for backfill).
pub fn parse_market_chart_range(
    body: &str,
    symbol: &str,
    ccy: &str,
    local_offset_minutes: i32,
) -> Result<Vec<PriceRow>, FetchError> {
    let parsed: MarketChartRange = serde_json::from_str(body)
        .map_err(|e| FetchError::parse(format!("invalid coingecko market_chart JSON: {e}")))?;

    let mut by_day: BTreeMap<Date, String> = BTreeMap::new();
    for pair in &parsed.prices {
        let ts_ms_dec = Decimal::parse_raw_json(&pair[0])
            .map_err(|e| FetchError::parse(format!("invalid coingecko timestamp: {e}")))?;
        let ts_ms_str = ts_ms_dec.format_fixed(0);
        let ts_ms: i64 = ts_ms_str
            .parse()
            .map_err(|_| FetchError::parse("invalid coingecko timestamp integer"))?;
        let dt = OffsetDateTime::from_unix_timestamp(ts_ms / 1000)
            .map_err(|e| FetchError::parse(format!("invalid coingecko timestamp: {e}")))?;
        let day = local_date(dt, local_offset_minutes);

        let dec = Decimal::parse_raw_json(&pair[1])
            .map_err(|e| FetchError::parse(format!("invalid coingecko price for {symbol}: {e}")))?;
        if !dec.is_positive() {
            return Err(FetchError::parse(format!(
                "non-positive coingecko price for {symbol}"
            )));
        }
        by_day.insert(day, dec.to_string());
    }

    Ok(by_day
        .into_iter()
        .map(|(day, value)| PriceRow {
            symbol: symbol.to_owned(),
            day,
            source: "coingecko".to_owned(),
            value,
            ccy: ccy.to_owned(),
        })
        .collect())
}

impl Adapter for CoinGeckoAdapter {
    fn source(&self) -> SourceId {
        SourceId::CoinGecko
    }

    fn fetch<'a>(
        &'a self,
        ctx: &'a AdapterContext<'a>,
        window: FetchWindow,
        _cursor: Option<&'a serde_json::Value>,
    ) -> Pin<Box<dyn Future<Output = Result<FetchedBatch, FetchError>> + Send + 'a>> {
        Box::pin(async move {
            // Optional API key: if configured in insights.toml, must be readable (§3.3).
            let api_key = match ctx.config.coingecko.token_file.as_deref() {
                Some(path) => Some(
                    read_token_file(Path::new(path))
                        .map_err(|_| missing_credential_error(SourceId::CoinGecko))?,
                ),
                None => None,
            };
            let secret_refs: Vec<&str> = api_key.iter().map(String::as_str).collect();

            let local_today = local_date(window.now_utc, window.local_offset_minutes);
            let eff_to = window.to.min(local_today);

            let mut symbols_set: BTreeSet<(String, String)> = BTreeSet::new();
            for h in &ctx.market_holdings {
                if h.price_source == "coingecko" {
                    symbols_set.insert((h.symbol.clone(), h.ccy.clone()));
                }
            }
            let symbols: Vec<(String, String)> = symbols_set.into_iter().collect();

            let mut prices_by_day: BTreeMap<Date, Vec<PriceRow>> = BTreeMap::new();

            if !symbols.is_empty() {
                if window.is_backfill && window.from < local_today {
                    let from_unix = start_of_utc_day(window.from).unix_timestamp();
                    let to_unix =
                        start_of_utc_day(eff_to.next_day().unwrap_or(eff_to)).unix_timestamp();
                    for (symbol, ccy) in &symbols {
                        let ccy_lower = ccy.to_ascii_lowercase();
                        let url = format!(
                            "{}/api/v3/coins/{symbol}/market_chart/range?vs_currency={ccy_lower}&from={from_unix}&to={to_unix}",
                            ctx.endpoints.coingecko
                        );
                        let resp = send_with_retry(
                            ctx.http,
                            Method::GET,
                            &url,
                            ctx.retry,
                            &secret_refs,
                            |mut req| {
                                if let Some(ref k) = api_key {
                                    req = req.header("x-cg-demo-api-key", k);
                                }
                                req
                            },
                        )
                        .await?;
                        let rows = parse_market_chart_range(
                            &resp.body,
                            symbol,
                            ccy,
                            window.local_offset_minutes,
                        )?;
                        for row in rows {
                            prices_by_day.entry(row.day).or_default().push(row);
                        }
                    }
                } else {
                    let ids: String = symbols
                        .iter()
                        .map(|(s, _)| s.as_str())
                        .collect::<BTreeSet<_>>()
                        .into_iter()
                        .collect::<Vec<_>>()
                        .join(",");
                    let ccys: String = symbols
                        .iter()
                        .map(|(_, c)| c.to_ascii_lowercase())
                        .collect::<BTreeSet<_>>()
                        .into_iter()
                        .collect::<Vec<_>>()
                        .join(",");
                    let url = format!(
                        "{}/api/v3/simple/price?ids={ids}&vs_currencies={ccys}",
                        ctx.endpoints.coingecko
                    );
                    let resp = send_with_retry(
                        ctx.http,
                        Method::GET,
                        &url,
                        ctx.retry,
                        &secret_refs,
                        |mut req| {
                            if let Some(ref k) = api_key {
                                req = req.header("x-cg-demo-api-key", k);
                            }
                            req
                        },
                    )
                    .await?;
                    let rows = parse_simple_price(&resp.body, &symbols, local_today)?;
                    for row in rows {
                        prices_by_day.entry(row.day).or_default().push(row);
                    }
                }
            }

            let mut batch = FetchedBatch::new();
            let eff_from = if window.is_backfill {
                window.from
            } else {
                local_today
            };
            for day in date_range_inclusive(eff_from, eff_to) {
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

            batch.next_cursor = Some(json!({ "last_day": format_date(eff_to) }));
            batch.data_as_of = Some(window.now_utc);
            Ok(batch)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::parse_date;

    #[test]
    fn parses_simple_price_exact() {
        let body = r#"{"ethereum":{"usd":1522.92}}"#;
        let day = parse_date("2026-12-28").unwrap();
        let rows = parse_simple_price(
            body,
            &[("ethereum".to_owned(), "USD".to_owned())],
            day,
        )
        .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].symbol, "ethereum");
        assert_eq!(rows[0].value, "1522.92");
        assert_eq!(rows[0].ccy, "USD");
        assert_eq!(rows[0].source, "coingecko");
    }
}
