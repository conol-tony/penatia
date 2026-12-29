//! FX adapter (Frankfurter `USD/SGD`, Contract §3.3, §6.2, §8.2, §8.6).
//!
//! - Local day basis (`day_basis = 'local'`).
//! - Stores ONLY real published rates under their own dates.
//! - Rejects any rate dated in the future (`> local_today`).
//! - NEVER carries forward a rate onto weekends or holidays: closed-market days
//!   receive `complete` coverage with no observation row.

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;

use reqwest::Method;
use serde::Deserialize;
use serde_json::json;
use serde_json::value::RawValue;
use time::Date;

use crate::adapters::{Adapter, AdapterContext};
use crate::clock::{
    date_range_inclusive, end_of_day_utc, format_date, local_date, parse_date, sub_days,
};
use crate::http::send_with_retry;
use crate::money::Decimal;
use crate::types::{
    CoverageState, DayOutcome, FetchError, FetchWindow, FetchedBatch, ObservationRow,
    PartialReason, SourceId,
};

pub struct FxAdapter;

#[derive(Debug, Deserialize)]
struct FrankfurterSeriesResponse {
    base: String,
    rates: BTreeMap<String, BTreeMap<String, Box<RawValue>>>,
}

/// Pure parser for Frankfurter `/v1/{from}..{to}?base=USD&symbols=SGD`.
pub fn parse_fx_response(body: &str, window: FetchWindow) -> Result<FetchedBatch, FetchError> {
    let parsed: FrankfurterSeriesResponse =
        serde_json::from_str(body).map_err(|_| FetchError::parse("invalid frankfurter FX JSON"))?;

    if !parsed.base.eq_ignore_ascii_case("USD") {
        return Err(FetchError::parse("unexpected frankfurter base currency"));
    }

    let local_today = local_date(window.now_utc, window.local_offset_minutes);
    let mut rates_by_day: BTreeMap<Date, String> = BTreeMap::new();
    let mut latest_rate_day: Option<Date> = None;

    for (day_str, map) in &parsed.rates {
        let day =
            parse_date(day_str).map_err(|_| FetchError::parse("invalid frankfurter rate date"))?;
        if day > local_today {
            return Err(FetchError::parse("frankfurter returned future rate date"));
        }
        // A published day without SGD is a broken answer, not a closed market.
        let raw_val = map
            .get("SGD")
            .ok_or_else(|| FetchError::parse("frankfurter published a day without SGD"))?;
        let dec = Decimal::parse_raw_json(raw_val)
            .map_err(|_| FetchError::parse("invalid frankfurter SGD rate"))?;
        if !dec.is_positive() {
            return Err(FetchError::parse("non-positive frankfurter SGD rate"));
        }
        rates_by_day.insert(day, dec.to_string());
        latest_rate_day = Some(latest_rate_day.map_or(day, |prev| prev.max(day)));
    }

    let mut batch = FetchedBatch::new();
    let eff_to = window.to.min(local_today);
    for day in date_range_inclusive(window.from, eff_to) {
        let mut obs = Vec::new();
        if let Some(rate_val) = rates_by_day.get(&day) {
            obs.push(ObservationRow {
                metric: "rate".to_owned(),
                entity: "USD/SGD".to_owned(),
                day,
                value: rate_val.clone(),
                unit: "SGD".to_owned(),
                estimated: false,
            });
        }
        let coverage = if day == local_today {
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

    // Store any rate returned just prior to `window.from` (e.g. Friday close when querying Mon)
    // without claiming coverage for days outside the window (never future).
    for (day, rate_val) in &rates_by_day {
        if *day < window.from {
            batch.extra_observations.push(ObservationRow {
                metric: "rate".to_owned(),
                entity: "USD/SGD".to_owned(),
                day: *day,
                value: rate_val.clone(),
                unit: "SGD".to_owned(),
                estimated: false,
            });
        }
    }

    batch.next_cursor = Some(json!({ "last_day": format_date(eff_to) }));
    batch.data_as_of =
        latest_rate_day.map(|d| end_of_day_utc(d, window.local_offset_minutes).min(window.now_utc));
    Ok(batch)
}

impl Adapter for FxAdapter {
    fn source(&self) -> SourceId {
        SourceId::Fx
    }

    fn fetch<'a>(
        &'a self,
        ctx: &'a AdapterContext<'a>,
        window: FetchWindow,
        _cursor: Option<&'a serde_json::Value>,
    ) -> Pin<Box<dyn Future<Output = Result<FetchedBatch, FetchError>> + Send + 'a>> {
        Box::pin(async move {
            let base = ctx.endpoints.url_for(SourceId::Fx)?;
            let local_today = local_date(window.now_utc, window.local_offset_minutes);
            let eff_to = window.to.min(local_today);
            let query_from = if window.is_backfill {
                window.from
            } else {
                sub_days(window.from, 5)
            };
            let url = format!(
                "{base}/v1/{}..{}?base=USD&symbols=SGD",
                format_date(query_from),
                format_date(eff_to)
            );
            let secrets = ctx.secret_refs(&[]);
            let resp = send_with_retry(
                ctx.http,
                Method::GET,
                &url,
                "fx/series",
                ctx.retry,
                &secrets,
                ctx.endpoints.loopback_only,
                &ctx.cancel,
                |_attempt, req| Ok(req),
            )
            .await?;
            parse_fx_response(&resp.body, window)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::parse_rfc3339;

    #[test]
    fn stores_only_published_rates_never_carries_forward_and_rejects_future_date() {
        // 27 Dec 22:30Z = 28 Dec 06:30 SGT (local_today = 2026-12-28).
        let now = parse_rfc3339("2026-12-27T22:30:00Z").unwrap();
        let window = FetchWindow {
            from: parse_date("2026-12-24").unwrap(),
            to: parse_date("2026-12-28").unwrap(),
            now_utc: now,
            local_offset_minutes: 480,
            is_backfill: false,
        };
        let body = r#"{
            "base": "USD",
            "start_date": "2026-12-24",
            "end_date": "2026-12-28",
            "rates": {
                "2026-12-24": {"SGD": 1.30025}
            }
        }"#;
        let batch = parse_fx_response(body, window).unwrap();
        assert_eq!(batch.days.len(), 5);

        // 24 Dec has the rate.
        match &batch.days[0] {
            (
                d,
                DayOutcome::Certified {
                    coverage,
                    observations,
                    ..
                },
            ) => {
                assert_eq!(format_date(*d), "2026-12-24");
                assert_eq!(*coverage, CoverageState::Complete);
                assert_eq!(observations.len(), 1);
                assert_eq!(observations[0].value, "1.30025");
            }
            _ => panic!("expected complete"),
        }
        // 25, 26, 27 Dec are complete with NO observation (market closed; no carry-forward).
        for day_entry in &batch.days[1..=3] {
            match day_entry {
                (
                    _,
                    DayOutcome::Certified {
                        coverage,
                        observations,
                        ..
                    },
                ) => {
                    assert_eq!(*coverage, CoverageState::Complete);
                    assert!(observations.is_empty());
                }
                _ => panic!("expected complete closed market day"),
            }
        }
        // 28 Dec is partial/open with no observation.
        match &batch.days[4] {
            (
                d,
                DayOutcome::Certified {
                    coverage,
                    observations,
                    ..
                },
            ) => {
                assert_eq!(format_date(*d), "2026-12-28");
                assert_eq!(*coverage, CoverageState::Partial(PartialReason::Open));
                assert!(observations.is_empty());
            }
            _ => panic!("expected open today"),
        }

        // Future rate date rejected so it cannot move data_as_of.
        let future = r#"{"base":"USD","rates":{"2026-12-29":{"SGD":1.31}}}"#;
        assert!(parse_fx_response(future, window).is_err());
    }
}
