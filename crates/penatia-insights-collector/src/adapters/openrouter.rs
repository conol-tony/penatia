//! OpenRouter management activity adapter (Contract §3.3, §6.2, §8.2, §8.4).
//!
//! - Uses a read-only management key from `openrouter.token_file`.
//! - History depth is limited to 30 completed UTC days; days earlier than 30 days
//!   ago are never fabricated as zero.
//! - The current UTC day is marked `partial`/`pending` with no observations.
//! - Fixed diagnostic errors never interpolate raw provider values or mounted secrets.

use std::collections::BTreeMap;
use std::future::Future;
use std::path::Path;
use std::pin::Pin;

use reqwest::Method;
use serde::Deserialize;
use serde_json::json;
use serde_json::value::RawValue;
use time::Date;

use crate::adapters::{Adapter, AdapterContext};
use crate::clock::{date_range_inclusive, format_date, parse_date, sub_days};
use crate::http::send_with_retry;
use crate::money::Decimal;
use crate::redact::reject_credential_echo;
use crate::secrets::read_token_file;
use crate::store::missing_credential_error;
use crate::types::{
    CoverageState, DayOutcome, FetchError, FetchWindow, FetchedBatch, ObservationRow,
    PartialReason, SourceId,
};

pub struct OpenRouterAdapter;

#[derive(Debug, Deserialize)]
struct ActivityResponse {
    data: Vec<ActivityRow>,
}

#[derive(Debug, Deserialize)]
struct ActivityRow {
    date: String,
    #[serde(default)]
    model: Option<String>,
    /// USD cost, read directly as raw JSON text (never f64).
    usage: Box<RawValue>,
    #[serde(default)]
    currency: Option<String>,
    #[serde(default)]
    prompt_tokens: Option<u64>,
    #[serde(default)]
    completion_tokens: Option<u64>,
    #[serde(default)]
    reasoning_tokens: Option<u64>,
}

/// Pure parser for OpenRouter `/api/v1/activity` responses.
pub fn parse_activity_response(
    body: &str,
    window: FetchWindow,
    secrets: &[&str],
) -> Result<FetchedBatch, FetchError> {
    let parsed: ActivityResponse = serde_json::from_str(body)
        .map_err(|_| FetchError::parse("invalid openrouter activity JSON"))?;

    let utc_today = window.now_utc.date();
    let oldest_available = sub_days(utc_today, 30);

    // Aggregate signed exact USD cost and optional tokens per (day, entity).
    let mut costs: BTreeMap<(Date, String), Decimal> = BTreeMap::new();
    let mut tokens: BTreeMap<(Date, String), u128> = BTreeMap::new();

    for row in &parsed.data {
        if let Some(ccy) = row.currency.as_deref()
            && !ccy.eq_ignore_ascii_case("USD")
        {
            return Err(FetchError::parse("openrouter returned non-USD currency"));
        }
        // OpenRouter emits "YYYY-MM-DD HH:MM:SS" or "YYYY-MM-DD".
        let date_prefix = row.date.split(['T', ' ']).next().unwrap_or(&row.date);
        let day = parse_date(date_prefix)
            .map_err(|_| FetchError::parse("invalid openrouter activity date"))?;
        if day > utc_today {
            return Err(FetchError::parse(
                "openrouter returned future activity date",
            ));
        }
        let entity = match row.model.as_deref().map(str::trim) {
            Some(m) if !m.is_empty() => {
                reject_credential_echo(m, secrets, "openrouter model")?;
                m.to_owned()
            }
            _ => "Unattributed".to_owned(),
        };
        let amount = Decimal::parse_raw_json(&row.usage)
            .map_err(|_| FetchError::parse("invalid openrouter usage amount"))?;
        let entry = costs.entry((day, entity.clone())).or_insert(Decimal::ZERO);
        *entry = entry
            .checked_add(amount)
            .map_err(|_| FetchError::parse("openrouter amount arithmetic overflow"))?;

        if row.prompt_tokens.is_some()
            || row.completion_tokens.is_some()
            || row.reasoning_tokens.is_some()
        {
            let sum_tok = u128::from(row.prompt_tokens.unwrap_or(0))
                + u128::from(row.completion_tokens.unwrap_or(0))
                + u128::from(row.reasoning_tokens.unwrap_or(0));
            *tokens.entry((day, entity)).or_insert(0) += sum_tok;
        }
    }

    let mut batch = FetchedBatch::new();
    let eff_from = window.from.max(oldest_available);
    let eff_to = window.to.min(utc_today);

    if eff_from <= eff_to {
        for day in date_range_inclusive(eff_from, eff_to) {
            if day == utc_today {
                // Current UTC day is pending until UTC close with no observation (§6.2, §8.2).
                batch.days.push((
                    day,
                    DayOutcome::Certified {
                        coverage: CoverageState::Partial(PartialReason::Pending),
                        observations: Vec::new(),
                        events: Vec::new(),
                        prices: Vec::new(),
                    },
                ));
                continue;
            }

            let mut obs = Vec::new();
            for ((d, entity), dec) in &costs {
                if *d == day {
                    let rounded = dec
                        .to_cents_string()
                        .map_err(|_| FetchError::parse("openrouter cost rounding error"))?;
                    obs.push(ObservationRow {
                        metric: "cost".to_owned(),
                        entity: entity.clone(),
                        day,
                        value: rounded,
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

            batch.days.push((
                day,
                DayOutcome::Certified {
                    coverage: CoverageState::Complete,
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

impl Adapter for OpenRouterAdapter {
    fn source(&self) -> SourceId {
        SourceId::OpenRouter
    }

    fn fetch<'a>(
        &'a self,
        ctx: &'a AdapterContext<'a>,
        window: FetchWindow,
        _cursor: Option<&'a serde_json::Value>,
    ) -> Pin<Box<dyn Future<Output = Result<FetchedBatch, FetchError>> + Send + 'a>> {
        Box::pin(async move {
            let base = ctx.endpoints.url_for(SourceId::OpenRouter)?;
            let Some(token_path) = ctx.config.openrouter.token_file.as_deref() else {
                return Err(missing_credential_error(SourceId::OpenRouter));
            };
            let token = read_token_file(Path::new(token_path))
                .map_err(|_| missing_credential_error(SourceId::OpenRouter))?;

            let url = format!("{base}/api/v1/activity");
            let secrets = ctx.secret_refs(&[token.as_str()]);
            let resp = send_with_retry(
                ctx.http,
                Method::GET,
                &url,
                "openrouter/activity",
                ctx.retry,
                &secrets,
                ctx.endpoints.loopback_only,
                &ctx.cancel,
                |_attempt, req| Ok(req.header("Authorization", format!("Bearer {token}"))),
            )
            .await?;

            parse_activity_response(&resp.body, window, &secrets)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::parse_rfc3339;

    #[test]
    fn parses_activity_with_pending_today_credits_and_never_leaks_opaque_token() {
        let now = parse_rfc3339("2026-12-28T01:00:00Z").unwrap();
        let window = FetchWindow {
            from: parse_date("2026-12-26").unwrap(),
            to: parse_date("2026-12-28").unwrap(),
            now_utc: now,
            local_offset_minutes: 480,
            is_backfill: false,
        };
        let body = r#"{
            "data": [
                {"date": "2026-12-27", "model": "deepseek-chat", "usage": 0.1, "prompt_tokens": 1000, "completion_tokens": 500},
                {"date": "2026-12-27", "model": "deepseek-chat", "usage": 0.2, "prompt_tokens": 500, "completion_tokens": 0},
                {"date": "2026-12-27", "model": null, "usage": "-0.05"},
                {"date": "2026-12-26", "model": "qwen-coder", "usage": 0.004}
            ]
        }"#;
        let batch = parse_activity_response(body, window, &[]).unwrap();
        assert!(!batch.incomplete);
        assert_eq!(batch.days.len(), 3);

        // 26 Dec: sub-cent 0.004 rounds to 0.00, no tokens emitted.
        match &batch.days[0] {
            (
                d,
                DayOutcome::Certified {
                    coverage,
                    observations,
                    ..
                },
            ) => {
                assert_eq!(format_date(*d), "2026-12-26");
                assert_eq!(*coverage, CoverageState::Complete);
                assert_eq!(observations.len(), 1);
                assert_eq!(observations[0].value, "0.00");
            }
            _ => panic!("expected certified"),
        }
        // 27 Dec: 0.1 + 0.2 = 0.30 exact, plus -0.05 Unattributed credit.
        match &batch.days[1] {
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
                let ds_cost = observations
                    .iter()
                    .find(|o| o.entity == "deepseek-chat" && o.metric == "cost")
                    .unwrap();
                assert_eq!(ds_cost.value, "0.30");
                let ds_tok = observations
                    .iter()
                    .find(|o| o.entity == "deepseek-chat" && o.metric == "usage")
                    .unwrap();
                assert_eq!(ds_tok.value, "2000");
                let unattr = observations
                    .iter()
                    .find(|o| o.entity == "Unattributed" && o.metric == "cost")
                    .unwrap();
                assert_eq!(unattr.value, "-0.05");
            }
            _ => panic!("expected certified"),
        }
        // 28 Dec: partial/pending, zero observations.
        match &batch.days[2] {
            (
                d,
                DayOutcome::Certified {
                    coverage,
                    observations,
                    ..
                },
            ) => {
                assert_eq!(format_date(*d), "2026-12-28");
                assert_eq!(*coverage, CoverageState::Partial(PartialReason::Pending));
                assert!(observations.is_empty());
            }
            _ => panic!("expected certified pending"),
        }

        // Opaque mounted secret in malformed amount must NEVER appear in the error message.
        let opaque = "opaque_dummy_sentinel_88219";
        let poisoned =
            format!(r#"{{"data":[{{"date":"2026-12-27","model":"m","usage":"{opaque}"}}]}}"#);
        let err = parse_activity_response(&poisoned, window, &[opaque]).unwrap_err();
        assert!(!err.message.contains(opaque));

        // Opaque secret echoed in model name must be rejected.
        let echoed =
            format!(r#"{{"data":[{{"date":"2026-12-27","model":"m-{opaque}","usage":1.0}}]}}"#);
        let err2 = parse_activity_response(&echoed, window, &[opaque]).unwrap_err();
        assert!(!err2.message.contains(opaque));
    }

    #[test]
    fn rejects_non_usd_currency_and_future_date() {
        let now = parse_rfc3339("2026-12-28T01:00:00Z").unwrap();
        let window = FetchWindow {
            from: parse_date("2026-12-27").unwrap(),
            to: parse_date("2026-12-28").unwrap(),
            now_utc: now,
            local_offset_minutes: 480,
            is_backfill: false,
        };
        let body = r#"{"data":[{"date":"2026-12-27","model":"m","usage":1.0,"currency":"EUR"}]}"#;
        let err = parse_activity_response(body, window, &[]).unwrap_err();
        assert_eq!(err.kind, crate::types::ErrorKind::Parse);

        let future = r#"{"data":[{"date":"2026-12-29","model":"m","usage":1.0}]}"#;
        let err2 = parse_activity_response(future, window, &[]).unwrap_err();
        assert_eq!(err2.kind, crate::types::ErrorKind::Parse);
    }
}
