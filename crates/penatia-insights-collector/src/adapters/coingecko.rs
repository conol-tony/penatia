//! CoinGecko crypto price adapter (Contract §3.3, §6.2, §8.2, §8.6).
//!
//! - Local day basis (`day_basis = 'local'`).
//! - Writes no coverage if no `coingecko` market holdings are configured.
//! - Live runs fetch spot prices via `/api/v3/simple/price` for `local_today`, AND close
//!   any prior `partial`/`open` days via `/api/v3/coins/{id}/market_chart/range` without
//!   carrying prices forward.
//! - Requires every requested `(symbol, ccy)` to be present before certifying a day; missing
//!   symbols mark the day `Incomplete` while preserving verified sibling prices.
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

use crate::adapters::{Adapter, AdapterContext, percent_encode_component};
use crate::clock::{date_range_inclusive, format_date, local_date, start_of_utc_day, sub_days};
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
///
/// Returns `(verified_rows, all_requested_present)`.
pub fn parse_simple_price(
    body: &str,
    symbols: &[(String, String)],
    day: Date,
) -> Result<(Vec<PriceRow>, bool), FetchError> {
    let parsed: BTreeMap<String, BTreeMap<String, Box<RawValue>>> = serde_json::from_str(body)
        .map_err(|_| FetchError::parse("invalid coingecko simple/price JSON"))?;

    let mut out = Vec::new();
    let mut all_present = true;
    for (symbol, ccy) in symbols {
        let ccy_lower = ccy.to_ascii_lowercase();
        if let Some(coin_map) = parsed.get(symbol)
            && let Some(raw_price) = coin_map.get(&ccy_lower)
        {
            let dec = Decimal::parse_raw_json(raw_price)
                .map_err(|_| FetchError::parse("invalid coingecko price amount"))?;
            if !dec.is_positive() {
                return Err(FetchError::parse("non-positive coingecko price"));
            }
            out.push(PriceRow {
                symbol: symbol.clone(),
                day,
                source: "coingecko".to_owned(),
                value: dec.to_string(),
                ccy: ccy.clone(),
            });
        } else {
            all_present = false;
        }
    }
    Ok((out, all_present))
}

/// Pure parser for CoinGecko `/api/v3/coins/{id}/market_chart/range`.
///
/// Rejects any price dated after `local_today`.
pub fn parse_market_chart_range(
    body: &str,
    symbol: &str,
    ccy: &str,
    local_offset_minutes: i32,
    local_today: Date,
) -> Result<Vec<PriceRow>, FetchError> {
    let parsed: MarketChartRange = serde_json::from_str(body)
        .map_err(|_| FetchError::parse("invalid coingecko market_chart JSON"))?;

    let mut by_day: BTreeMap<Date, String> = BTreeMap::new();
    for pair in &parsed.prices {
        let ts_ms_dec = Decimal::parse_raw_json(&pair[0])
            .map_err(|_| FetchError::parse("invalid coingecko timestamp"))?;
        let ts_ms_str = ts_ms_dec.format_fixed(0);
        let ts_ms: i64 = ts_ms_str
            .parse()
            .map_err(|_| FetchError::parse("invalid coingecko timestamp integer"))?;
        let dt = OffsetDateTime::from_unix_timestamp(ts_ms / 1000)
            .map_err(|_| FetchError::parse("invalid coingecko timestamp"))?;
        let day = local_date(dt, local_offset_minutes);
        if day > local_today {
            return Err(FetchError::parse("coingecko returned future price date"));
        }

        let dec = Decimal::parse_raw_json(&pair[1])
            .map_err(|_| FetchError::parse("invalid coingecko price amount"))?;
        if !dec.is_positive() {
            return Err(FetchError::parse("non-positive coingecko price"));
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

#[allow(clippy::too_many_arguments)]
async fn fetch_range_for_symbols(
    ctx: &AdapterContext<'_>,
    base: &str,
    symbols: &[(String, String)],
    from: Date,
    to: Date,
    local_offset_minutes: i32,
    local_today: Date,
    api_key: Option<&str>,
    secret_refs: &[&str],
) -> Result<BTreeMap<Date, Vec<PriceRow>>, FetchError> {
    let from_unix = start_of_utc_day(sub_days(from, 1)).unix_timestamp();
    let to_unix = start_of_utc_day(to.next_day().unwrap_or(to)).unix_timestamp();
    let mut prices_by_day: BTreeMap<Date, Vec<PriceRow>> = BTreeMap::new();

    for (symbol, ccy) in symbols {
        let encoded_sym = percent_encode_component(symbol);
        let ccy_lower = ccy.to_ascii_lowercase();
        let url = format!(
            "{base}/api/v3/coins/{encoded_sym}/market_chart/range?vs_currency={ccy_lower}&from={from_unix}&to={to_unix}"
        );
        let resp = send_with_retry(
            ctx.http,
            Method::GET,
            &url,
            "coingecko/market_chart_range",
            ctx.retry,
            secret_refs,
            ctx.endpoints.loopback_only,
            &ctx.cancel,
            |_attempt, mut req| {
                if let Some(k) = api_key {
                    req = req.header("x-cg-demo-api-key", k);
                }
                Ok(req)
            },
        )
        .await?;
        let rows =
            parse_market_chart_range(&resp.body, symbol, ccy, local_offset_minutes, local_today)?;
        for row in rows {
            prices_by_day.entry(row.day).or_default().push(row);
        }
    }
    Ok(prices_by_day)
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
            let base = ctx.endpoints.url_for(SourceId::CoinGecko)?;
            let api_key = match ctx.config.coingecko.token_file.as_deref() {
                Some(path) => Some(
                    read_token_file(Path::new(path))
                        .map_err(|_| missing_credential_error(SourceId::CoinGecko))?,
                ),
                None => None,
            };
            let extra_secrets: Vec<&str> = api_key.iter().map(String::as_str).collect();
            let secret_refs = ctx.secret_refs(&extra_secrets);

            let local_today = local_date(window.now_utc, window.local_offset_minutes);
            let eff_to = window.to.min(local_today);

            let mut symbols_set: BTreeSet<(String, String)> = BTreeSet::new();
            for h in &ctx.market_holdings {
                if h.price_source == "coingecko" {
                    symbols_set.insert((h.symbol.clone(), h.ccy.clone()));
                }
            }
            let symbols: Vec<(String, String)> = symbols_set.into_iter().collect();

            // Do not falsely stamp coverage when no CoinGecko holdings are configured.
            if symbols.is_empty() {
                return Ok(FetchedBatch::new());
            }

            let expected_count = symbols.len();
            let mut batch = FetchedBatch::new();

            if window.is_backfill && window.from < local_today {
                let mut prices_by_day = fetch_range_for_symbols(
                    ctx,
                    base,
                    &symbols,
                    window.from,
                    eff_to,
                    window.local_offset_minutes,
                    local_today,
                    api_key.as_deref(),
                    &secret_refs,
                )
                .await?;

                for day in date_range_inclusive(window.from, eff_to) {
                    let day_prices = prices_by_day.remove(&day).unwrap_or_default();
                    let present: BTreeSet<(&str, &str)> = day_prices
                        .iter()
                        .map(|p| (p.symbol.as_str(), p.ccy.as_str()))
                        .collect();
                    if present.len() < expected_count {
                        batch.incomplete = true;
                        if batch.first_uncertified_day.is_none() {
                            batch.first_uncertified_day = Some(day);
                        }
                        batch.days.push((
                            day,
                            DayOutcome::Incomplete {
                                certified_observations: Vec::new(),
                                certified_events: Vec::new(),
                                certified_prices: day_prices,
                            },
                        ));
                    } else {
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
                }
            } else {
                // Live run: first close any prior `partial`/`open` days via market_chart/range
                // so yesterday closes cleanly to `complete` on day rollover (Astra #11).
                let prior_days: Vec<Date> = ctx
                    .open_prior_days
                    .iter()
                    .copied()
                    .filter(|&d| d < local_today)
                    .collect();
                if let (Some(&first_prior), Some(&last_prior)) =
                    (prior_days.first(), prior_days.last())
                {
                    let mut prior_prices = fetch_range_for_symbols(
                        ctx,
                        base,
                        &symbols,
                        first_prior,
                        last_prior,
                        window.local_offset_minutes,
                        local_today,
                        api_key.as_deref(),
                        &secret_refs,
                    )
                    .await?;
                    for day in prior_days {
                        let day_prices = prior_prices.remove(&day).unwrap_or_default();
                        let present: BTreeSet<(&str, &str)> = day_prices
                            .iter()
                            .map(|p| (p.symbol.as_str(), p.ccy.as_str()))
                            .collect();
                        if present.len() < expected_count {
                            batch.incomplete = true;
                            if batch.first_uncertified_day.is_none() {
                                batch.first_uncertified_day = Some(day);
                            }
                            batch.days.push((
                                day,
                                DayOutcome::Incomplete {
                                    certified_observations: Vec::new(),
                                    certified_events: Vec::new(),
                                    certified_prices: day_prices,
                                },
                            ));
                        } else {
                            batch.days.push((
                                day,
                                DayOutcome::Certified {
                                    coverage: CoverageState::Complete,
                                    observations: Vec::new(),
                                    events: Vec::new(),
                                    prices: day_prices,
                                },
                            ));
                        }
                    }
                }

                // Then fetch today's spot prices via simple/price.
                let ids: String = symbols
                    .iter()
                    .map(|(s, _)| percent_encode_component(s))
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
                let url = format!("{base}/api/v3/simple/price?ids={ids}&vs_currencies={ccys}");
                let resp = send_with_retry(
                    ctx.http,
                    Method::GET,
                    &url,
                    "coingecko/simple_price",
                    ctx.retry,
                    &secret_refs,
                    ctx.endpoints.loopback_only,
                    &ctx.cancel,
                    |_attempt, mut req| {
                        if let Some(ref k) = api_key {
                            req = req.header("x-cg-demo-api-key", k);
                        }
                        Ok(req)
                    },
                )
                .await?;
                let (rows, all_present) = parse_simple_price(&resp.body, &symbols, local_today)?;
                if all_present {
                    batch.days.push((
                        local_today,
                        DayOutcome::Certified {
                            coverage: CoverageState::Partial(PartialReason::Open),
                            observations: Vec::new(),
                            events: Vec::new(),
                            prices: rows,
                        },
                    ));
                } else {
                    batch.incomplete = true;
                    if batch.first_uncertified_day.is_none() {
                        batch.first_uncertified_day = Some(local_today);
                    }
                    batch.days.push((
                        local_today,
                        DayOutcome::Incomplete {
                            certified_observations: Vec::new(),
                            certified_events: Vec::new(),
                            certified_prices: rows,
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
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::parse_date;

    #[test]
    fn parses_simple_price_exact_and_detects_missing_symbol() {
        let body = r#"{"ethereum":{"usd":1522.92}}"#;
        let day = parse_date("2026-12-28").unwrap();
        let (rows, all_ok) =
            parse_simple_price(body, &[("ethereum".to_owned(), "USD".to_owned())], day).unwrap();
        assert!(all_ok);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].symbol, "ethereum");
        assert_eq!(rows[0].value, "1522.92");
        assert_eq!(rows[0].ccy, "USD");
        assert_eq!(rows[0].source, "coingecko");

        // Missing second requested symbol flags all_present = false.
        let (partial_rows, all_ok_2) = parse_simple_price(
            body,
            &[
                ("ethereum".to_owned(), "USD".to_owned()),
                ("bitcoin".to_owned(), "USD".to_owned()),
            ],
            day,
        )
        .unwrap();
        assert!(!all_ok_2);
        assert_eq!(partial_rows.len(), 1);
    }

    #[test]
    fn market_chart_range_rejects_future_date() {
        let local_today = parse_date("2026-12-28").unwrap();
        let future_ms = start_of_utc_day(parse_date("2026-12-29").unwrap()).unix_timestamp() * 1000;
        let body = format!(r#"{{"prices":[[{future_ms}, 1600.0]]}}"#);
        assert!(parse_market_chart_range(&body, "ethereum", "USD", 480, local_today).is_err());
    }
}
