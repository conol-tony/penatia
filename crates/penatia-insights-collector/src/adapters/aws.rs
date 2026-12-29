//! AWS Cost Explorer adapter with hand-rolled SigV4 signing (Contract §3.3, §6.2, §8.2, §8.4).
//!
//! - Uses only the workspace `hmac` and `sha2` crates (no AWS SDK).
//! - Supports optional AWS session token (`x-amz-security-token`) and redacts credentials in `Debug`.
//! - Refreshes SigV4 signing timestamps on retries.
//! - Honors each period's `Estimated` flag (defaulting to `true` when omitted).
//! - Issues at most ONE billable Cost Explorer request on scheduled live runs: no inline retries,
//!   and an unexpected `NextPageToken` means incomplete rather than another billed request.
//! - Preserves unit semantics, omits mixed-unit / `N/A` usage, propagates arithmetic overflows,
//!   and never fabricates missing days as measured zeros.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::future::Future;
use std::path::Path;
use std::pin::Pin;

use hmac::{Hmac, KeyInit, Mac};
use reqwest::Method;
use serde::Deserialize;
use serde_json::json;
use serde_json::value::RawValue;
use sha2::{Digest, Sha256};
use time::{Date, OffsetDateTime};
use url::Url;

use crate::adapters::{Adapter, AdapterContext};
use crate::clock::{date_range_inclusive, format_date, parse_date, sub_days};
use crate::http::{RetryPolicy, send_with_retry};
use crate::money::Decimal;
use crate::redact::reject_credential_echo;
use crate::secrets::{AwsCredentials, read_aws_credentials_file};
use crate::store::missing_credential_error;
use crate::types::{
    CoverageState, DayOutcome, FetchError, FetchWindow, FetchedBatch, ObservationRow,
    PartialReason, SourceId,
};

type HmacSha256 = Hmac<Sha256>;

const MAX_BACKFILL_PAGES: usize = 20;

pub struct AwsAdapter;

/// Headers produced by SigV4 signing. Never reveals credentials or signatures in `Debug`.
#[derive(Clone)]
pub struct SignedHeaders {
    pub authorization: String,
    pub amz_date: String,
    pub payload_hash: String,
    pub security_token: Option<String>,
}

impl fmt::Debug for SignedHeaders {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SignedHeaders")
            .field("authorization", &"[REDACTED]")
            .field("amz_date", &self.amz_date)
            .field("payload_hash", &self.payload_hash)
            .field(
                "security_token",
                &self.security_token.as_ref().map(|_| "[REDACTED]"),
            )
            .finish()
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

fn hmac_sha256(key: &[u8], data: &[u8]) -> Vec<u8> {
    let mut mac = HmacSha256::new_from_slice(key).expect("HMAC accepts any key length");
    mac.update(data);
    mac.finalize().into_bytes().to_vec()
}

/// URI-encode a component per AWS SigV4 rules (RFC 3986 unreserved characters stay unencoded).
fn aws_uri_encode(input: &str, encode_slash: bool) -> String {
    let mut out = String::with_capacity(input.len());
    for b in input.bytes() {
        let unreserved = b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~');
        if unreserved || (!encode_slash && b == b'/') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Compute AWS Signature Version 4 headers for an HTTP request.
#[allow(clippy::too_many_arguments)]
pub fn sign_aws_v4(
    method: &str,
    url_str: &str,
    extra_headers: &[(&str, &str)],
    payload: &[u8],
    creds: &AwsCredentials,
    region: &str,
    service: &str,
    now_utc: OffsetDateTime,
) -> Result<SignedHeaders, String> {
    let parsed = Url::parse(url_str).map_err(|_| "invalid AWS endpoint URL".to_owned())?;
    let host = match parsed.port() {
        Some(p) => format!("{}:{p}", parsed.host_str().unwrap_or("")),
        None => parsed.host_str().unwrap_or("").to_owned(),
    };

    let amz_date = format!(
        "{:04}{:02}{:02}T{:02}{:02}{:02}Z",
        now_utc.year(),
        u8::from(now_utc.month()),
        now_utc.day(),
        now_utc.hour(),
        now_utc.minute(),
        now_utc.second()
    );
    let date_stamp = &amz_date[0..8];
    let payload_hash = sha256_hex(payload);

    // Canonical URI
    let raw_path = parsed.path();
    let canonical_uri = if raw_path.is_empty() {
        "/".to_owned()
    } else {
        aws_uri_encode(raw_path, false)
    };

    // Canonical query string (sorted by encoded key then encoded value)
    let mut query_pairs: Vec<(String, String)> = parsed
        .query_pairs()
        .map(|(k, v)| (aws_uri_encode(&k, true), aws_uri_encode(&v, true)))
        .collect();
    query_pairs.sort();
    let canonical_query = query_pairs
        .into_iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("&");

    // Canonical headers (lowercased, sorted by key, trimmed values)
    let mut headers_map: BTreeMap<String, String> = BTreeMap::new();
    headers_map.insert("host".to_owned(), host.trim().to_owned());
    headers_map.insert("x-amz-date".to_owned(), amz_date.clone());
    if let Some(ref st) = creds.session_token {
        headers_map.insert("x-amz-security-token".to_owned(), st.trim().to_owned());
    }
    for (k, v) in extra_headers {
        let collapsed = v.split_whitespace().collect::<Vec<_>>().join(" ");
        headers_map.insert(k.to_ascii_lowercase(), collapsed);
    }

    let mut canonical_headers = String::new();
    let mut signed_header_names = Vec::with_capacity(headers_map.len());
    for (k, v) in &headers_map {
        canonical_headers.push_str(k);
        canonical_headers.push(':');
        canonical_headers.push_str(v);
        canonical_headers.push('\n');
        signed_header_names.push(k.as_str());
    }
    let signed_headers = signed_header_names.join(";");

    let canonical_request = format!(
        "{method}\n{canonical_uri}\n{canonical_query}\n{canonical_headers}\n{signed_headers}\n{payload_hash}"
    );
    let canonical_request_hash = sha256_hex(canonical_request.as_bytes());

    let credential_scope = format!("{date_stamp}/{region}/{service}/aws4_request");
    let string_to_sign =
        format!("AWS4-HMAC-SHA256\n{amz_date}\n{credential_scope}\n{canonical_request_hash}");

    // Signing key derivation
    let k_secret = format!("AWS4{}", creds.secret_access_key);
    let k_date = hmac_sha256(k_secret.as_bytes(), date_stamp.as_bytes());
    let k_region = hmac_sha256(&k_date, region.as_bytes());
    let k_service = hmac_sha256(&k_region, service.as_bytes());
    let k_signing = hmac_sha256(&k_service, b"aws4_request");
    let signature = hex::encode(hmac_sha256(&k_signing, string_to_sign.as_bytes()));

    let authorization = format!(
        "AWS4-HMAC-SHA256 Credential={}/{credential_scope}, SignedHeaders={signed_headers}, Signature={signature}",
        creds.access_key_id
    );

    Ok(SignedHeaders {
        authorization,
        amz_date,
        payload_hash,
        security_token: creds.session_token.clone(),
    })
}

#[derive(Debug, Deserialize)]
struct CostExplorerResponse {
    #[serde(rename = "ResultsByTime")]
    results_by_time: Vec<CeTimeResult>,
    #[serde(default, rename = "NextPageToken")]
    next_page_token: Option<String>,
}

#[derive(Debug, Deserialize)]
struct CeTimeResult {
    #[serde(rename = "TimePeriod")]
    time_period: CeTimePeriod,
    #[serde(default, rename = "Estimated")]
    estimated: Option<bool>,
    /// Present, possibly empty, in every answer to a `GroupBy` request.
    #[serde(default, rename = "Groups")]
    groups: Option<Vec<CeGroup>>,
}

#[derive(Debug, Deserialize)]
struct CeTimePeriod {
    #[serde(rename = "Start")]
    start: String,
}

#[derive(Debug, Deserialize)]
struct CeGroup {
    #[serde(rename = "Keys")]
    keys: Vec<String>,
    #[serde(rename = "Metrics")]
    metrics: BTreeMap<String, CeMetricValue>,
}

#[derive(Debug, Deserialize)]
struct CeMetricValue {
    #[serde(rename = "Amount")]
    amount: Box<RawValue>,
    #[serde(rename = "Unit")]
    unit: String,
}

#[derive(Debug, Clone)]
enum UsageAccum {
    Single {
        metric: String,
        unit: String,
        value: Decimal,
    },
    /// Different or incompatible units appeared for the same `(day, service)`: omit rather than sum.
    Mixed,
}

/// Pure parser for AWS Cost Explorer `GetCostAndUsage` pages.
///
/// `truncated_by_budget` is true when a scheduled live run received a `NextPageToken`
/// and declined to issue a second billed request, marking all days in the window incomplete.
pub fn build_aws_batch(
    pages: &[String],
    window: FetchWindow,
    truncated_by_budget: bool,
    secrets: &[&str],
) -> Result<FetchedBatch, FetchError> {
    let utc_today = window.now_utc.date();
    let mut costs: BTreeMap<(Date, String), Decimal> = BTreeMap::new();
    let mut usage_rows: BTreeMap<(Date, String), UsageAccum> = BTreeMap::new();
    // Map each returned period day to its `Estimated` flag (ORed if split across pages).
    let mut seen_days: BTreeMap<Date, bool> = BTreeMap::new();

    for body in pages {
        let parsed: CostExplorerResponse = serde_json::from_str(body)
            .map_err(|_| FetchError::parse("invalid aws Cost Explorer JSON"))?;

        for tr in &parsed.results_by_time {
            let day = parse_date(&tr.time_period.start)
                .map_err(|_| FetchError::parse("invalid aws TimePeriod.Start date"))?;
            if day > utc_today {
                return Err(FetchError::parse(
                    "aws Cost Explorer returned future TimePeriod.Start date",
                ));
            }
            let period_est = tr.estimated.unwrap_or(true);
            seen_days
                .entry(day)
                .and_modify(|e| *e = *e || period_est)
                .or_insert(period_est);

            let groups = tr.groups.as_ref().ok_or_else(|| {
                FetchError::parse("aws Cost Explorer returned a period without Groups")
            })?;
            for group in groups {
                let entity = group
                    .keys
                    .first()
                    .map(|s| s.trim())
                    .filter(|s| !s.is_empty())
                    .unwrap_or("Unattributed")
                    .to_owned();
                reject_credential_echo(&entity, secrets, "aws service key")?;

                let cost_m = group.metrics.get("UnblendedCost").ok_or_else(|| {
                    FetchError::parse("aws Cost Explorer returned a group without UnblendedCost")
                })?;
                if !cost_m.unit.eq_ignore_ascii_case("USD") {
                    return Err(FetchError::parse(
                        "aws Cost Explorer returned non-USD UnblendedCost unit",
                    ));
                }
                let dec = Decimal::parse_raw_json(&cost_m.amount)
                    .map_err(|_| FetchError::parse("invalid aws UnblendedCost amount"))?;
                let entry = costs.entry((day, entity.clone())).or_insert(Decimal::ZERO);
                *entry = entry
                    .checked_add(dec)
                    .map_err(|_| FetchError::parse("aws UnblendedCost arithmetic overflow"))?;

                let Some(u_m) = group.metrics.get("UsageQuantity") else {
                    // The quantity of this service is not fully known.
                    usage_rows.insert((day, entity), UsageAccum::Mixed);
                    continue;
                };
                let dec = Decimal::parse_raw_json(&u_m.amount)
                    .map_err(|_| FetchError::parse("invalid aws UsageQuantity amount"))?;
                if !dec.is_positive() {
                    continue;
                }
                let next = match (
                    classify_aws_usage_unit(&u_m.unit),
                    usage_rows.remove(&(day, entity.clone())),
                ) {
                    (Some((metric, unit)), None) => UsageAccum::Single {
                        metric: metric.to_owned(),
                        unit,
                        value: dec,
                    },
                    (
                        Some((new_metric, new_unit)),
                        Some(UsageAccum::Single {
                            metric,
                            unit,
                            value,
                        }),
                    ) if metric == new_metric && unit == new_unit => UsageAccum::Single {
                        metric,
                        unit,
                        value: value.checked_add(dec).map_err(|_| {
                            FetchError::parse("aws UsageQuantity arithmetic overflow")
                        })?,
                    },
                    // `N/A`, an unknown unit, or units that cannot be added, in any order.
                    _ => UsageAccum::Mixed,
                };
                usage_rows.insert((day, entity), next);
            }
        }
    }

    let eff_to = window.to.min(utc_today);
    let requested_days = date_range_inclusive(window.from, eff_to);
    let any_seen = requested_days.iter().any(|d| seen_days.contains_key(d));
    if !truncated_by_budget && !requested_days.is_empty() && !any_seen {
        return Err(FetchError::parse(
            "aws Cost Explorer returned no TimePeriod entries for requested window",
        ));
    }

    let mut batch = FetchedBatch::new();
    for day in requested_days {
        let day_estimated = seen_days.get(&day).copied().unwrap_or(true);
        let mut obs = Vec::new();
        for ((d, entity), dec) in &costs {
            if *d == day {
                obs.push(ObservationRow {
                    metric: "cost".to_owned(),
                    entity: entity.clone(),
                    day,
                    value: dec
                        .to_cents_string()
                        .map_err(|_| FetchError::parse("aws cost rounding error"))?,
                    unit: "USD".to_owned(),
                    estimated: day_estimated,
                });
            }
        }
        for ((d, entity), accum) in &usage_rows {
            if *d == day
                && let UsageAccum::Single {
                    metric,
                    unit,
                    value,
                } = accum
            {
                obs.push(ObservationRow {
                    metric: metric.clone(),
                    entity: entity.clone(),
                    day,
                    value: value.to_string(),
                    unit: unit.clone(),
                    estimated: day_estimated,
                });
            }
        }

        let day_present = seen_days.contains_key(&day);
        if truncated_by_budget || !day_present {
            batch.incomplete = true;
            if batch.first_uncertified_day.is_none() {
                batch.first_uncertified_day = Some(day);
            }
            // Do not emit uncertified observations when truncated across pages.
            batch.days.push((
                day,
                DayOutcome::Incomplete {
                    certified_observations: Vec::new(),
                    certified_events: Vec::new(),
                    certified_prices: Vec::new(),
                },
            ));
            continue;
        }

        // Open today with a present TimePeriod and empty Groups emits an explicit verified 0.00.
        if day == utc_today && !obs.iter().any(|o| o.metric == "cost") {
            obs.push(ObservationRow {
                metric: "cost".to_owned(),
                entity: "Unattributed".to_owned(),
                day,
                value: "0.00".to_owned(),
                unit: "USD".to_owned(),
                estimated: day_estimated,
            });
        }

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

    let cursor_day = batch
        .first_uncertified_day
        .map(|d| sub_days(d, 1))
        .unwrap_or(eff_to);
    batch.next_cursor = Some(json!({ "last_day": format_date(cursor_day) }));
    batch.data_as_of = Some(window.now_utc);
    Ok(batch)
}

/// Check that `body` answers an ungrouped one-day request (live smoke probe).
pub fn validate_cost_response(body: &str) -> Result<(), FetchError> {
    let parsed: CostExplorerResponse = serde_json::from_str(body)
        .map_err(|_| FetchError::parse("invalid aws Cost Explorer JSON"))?;
    if parsed.results_by_time.is_empty() {
        return Err(FetchError::parse(
            "aws Cost Explorer returned no TimePeriod entries",
        ));
    }
    for period in &parsed.results_by_time {
        parse_date(&period.time_period.start)
            .map_err(|_| FetchError::parse("invalid aws TimePeriod.Start date"))?;
    }
    Ok(())
}

fn classify_aws_usage_unit(raw_unit: &str) -> Option<(&'static str, String)> {
    let lower = raw_unit.trim().to_ascii_lowercase();
    if lower.is_empty() || lower == "n/a" || lower == "none" {
        return None;
    }
    match lower.as_str() {
        "hours" | "hrs" | "h" => Some(("usage", "hours".to_owned())),
        "requests" | "req" => Some(("usage", "requests".to_owned())),
        "gb-mo" | "gb-month" => Some(("usage", "gb-month".to_owned())),
        "gb" => Some(("level", "gb".to_owned())),
        "zones" | "hostedzones" => Some(("level", "zones".to_owned())),
        _ => None,
    }
}

impl Adapter for AwsAdapter {
    fn source(&self) -> SourceId {
        SourceId::Aws
    }

    fn fetch<'a>(
        &'a self,
        ctx: &'a AdapterContext<'a>,
        window: FetchWindow,
        _cursor: Option<&'a serde_json::Value>,
    ) -> Pin<Box<dyn Future<Output = Result<FetchedBatch, FetchError>> + Send + 'a>> {
        Box::pin(async move {
            let base = ctx.endpoints.url_for(SourceId::Aws)?;
            if ctx.config.aws.region != "us-east-1" {
                return Err(FetchError::parse(
                    "aws.region must be 'us-east-1' for Cost Explorer",
                ));
            }
            let Some(creds_path) = ctx.config.aws.credentials_file.as_deref() else {
                return Err(missing_credential_error(SourceId::Aws));
            };
            let creds = read_aws_credentials_file(Path::new(creds_path))
                .map_err(|_| missing_credential_error(SourceId::Aws))?;

            let mut extra_secrets: Vec<&str> = vec![
                creds.access_key_id.as_str(),
                creds.secret_access_key.as_str(),
            ];
            if let Some(ref st) = creds.session_token {
                extra_secrets.push(st.as_str());
            }
            let secret_refs = ctx.secret_refs(&extra_secrets);

            let utc_today = window.now_utc.date();
            let eff_from = window.from.max(sub_days(utc_today, 89));
            let eff_to = window.to.min(utc_today);
            let end_exclusive = eff_to.next_day().unwrap_or(eff_to);

            let url = format!("{base}/");
            let region = ctx.config.aws.region.as_str();
            let mut pages = Vec::new();
            let mut next_token: Option<String> = None;
            let mut seen_tokens: BTreeSet<String> = BTreeSet::new();
            let mut truncated_by_budget = false;
            // Every attempt may be billed, so a scheduled run never repeats its request.
            let retry = if window.is_backfill {
                ctx.retry
            } else {
                RetryPolicy {
                    max_attempts: 1,
                    ..ctx.retry
                }
            };

            loop {
                let mut payload_obj = json!({
                    "TimePeriod": {
                        "Start": format_date(eff_from),
                        "End": format_date(end_exclusive),
                    },
                    "Granularity": "DAILY",
                    "Metrics": ["UnblendedCost", "UsageQuantity"],
                    "GroupBy": [{"Type": "DIMENSION", "Key": "SERVICE"}],
                });
                if let Some(ref tok) = next_token {
                    payload_obj["NextPageToken"] = json!(tok);
                }
                let payload_bytes = serde_json::to_vec(&payload_obj)
                    .map_err(|_| FetchError::parse("aws request payload serialization error"))?;

                let resp = send_with_retry(
                    ctx.http,
                    Method::POST,
                    &url,
                    "aws/cost_explorer",
                    retry,
                    &secret_refs,
                    ctx.endpoints.loopback_only,
                    &ctx.cancel,
                    |attempt, mut req| {
                        // Use window.now_utc on attempt 0; refresh signing clock on retries!
                        let sign_ts = if attempt == 0 {
                            window.now_utc
                        } else {
                            OffsetDateTime::now_utc()
                        };
                        let signed = sign_aws_v4(
                            "POST",
                            &url,
                            &[
                                ("content-type", "application/x-amz-json-1.1"),
                                ("x-amz-target", "AWSInsightsIndexService.GetCostAndUsage"),
                            ],
                            &payload_bytes,
                            &creds,
                            region,
                            "ce",
                            sign_ts,
                        )
                        .map_err(FetchError::parse)?;
                        req = req
                            .header("Content-Type", "application/x-amz-json-1.1")
                            .header("X-Amz-Target", "AWSInsightsIndexService.GetCostAndUsage")
                            .header("X-Amz-Date", &signed.amz_date)
                            .header("Authorization", &signed.authorization)
                            .body(payload_bytes.clone());
                        if let Some(ref st) = signed.security_token {
                            req = req.header("X-Amz-Security-Token", st);
                        }
                        Ok(req)
                    },
                )
                .await?;

                let parsed: CostExplorerResponse = serde_json::from_str(&resp.body)
                    .map_err(|_| FetchError::parse("invalid aws Cost Explorer JSON"))?;
                let next = parsed.next_page_token.filter(|s| !s.is_empty());
                pages.push(resp.body);

                match next {
                    None => break,
                    Some(tok) => {
                        if !window.is_backfill {
                            // Scheduled live run is bounded to ONE billable Cost Explorer request (§6.2).
                            truncated_by_budget = true;
                            break;
                        }
                        if !seen_tokens.insert(tok.clone()) {
                            return Err(FetchError::parse(
                                "aws Cost Explorer returned repeated NextPageToken",
                            ));
                        }
                        if pages.len() >= MAX_BACKFILL_PAGES {
                            return Err(FetchError::parse(
                                "aws Cost Explorer backfill pagination exceeded page limit",
                            ));
                        }
                        next_token = Some(tok);
                    }
                }
            }

            let eff_window = FetchWindow {
                from: eff_from,
                to: eff_to,
                ..window
            };
            build_aws_batch(&pages, eff_window, truncated_by_budget, &secret_refs)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::parse_rfc3339;

    #[test]
    fn sigv4_matches_aws_published_test_vector() {
        // Official AWS SigV4 documentation test vector (IAM ListUsers GET):
        // https://docs.aws.amazon.com/general/latest/gr/sigv4-signed-request-examples.html
        let creds = AwsCredentials {
            access_key_id: "AKIDEXAMPLE".to_owned(),
            secret_access_key: "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY".to_owned(),
            session_token: None,
        };
        let ts = parse_rfc3339("2015-08-30T12:36:00Z").unwrap();
        let signed = sign_aws_v4(
            "GET",
            "https://iam.amazonaws.com/?Action=ListUsers&Version=2010-05-08",
            &[(
                "content-type",
                "application/x-www-form-urlencoded; charset=utf-8",
            )],
            b"",
            &creds,
            "us-east-1",
            "iam",
            ts,
        )
        .unwrap();
        assert_eq!(
            signed.authorization,
            "AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/20150830/us-east-1/iam/aws4_request, SignedHeaders=content-type;host;x-amz-date, Signature=5d672d79c15b13162d9279b0855cfba6789a8edb4c82c400e06b5924a6f2b5d7"
        );
    }

    #[test]
    fn sigv4_session_token_exact_signature_and_redacted_debug() {
        let creds = AwsCredentials {
            access_key_id: "AKIDEXAMPLE".to_owned(),
            secret_access_key: "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY".to_owned(),
            session_token: Some("SESSION_TOKEN_EXAMPLE".to_owned()),
        };
        let ts = parse_rfc3339("2026-12-28T01:00:00Z").unwrap();
        let signed = sign_aws_v4(
            "POST",
            "https://ce.us-east-1.amazonaws.com/",
            &[
                ("content-type", "application/x-amz-json-1.1"),
                ("x-amz-target", "AWSInsightsIndexService.GetCostAndUsage"),
            ],
            b"{}",
            &creds,
            "us-east-1",
            "ce",
            ts,
        )
        .unwrap();
        // Independently recompute canonical request & HMAC chain for exact full signature assertion.
        let payload_hash = sha256_hex(b"{}");
        let canonical = format!(
            "POST\n/\n\ncontent-type:application/x-amz-json-1.1\nhost:ce.us-east-1.amazonaws.com\nx-amz-date:20261228T010000Z\nx-amz-security-token:SESSION_TOKEN_EXAMPLE\nx-amz-target:AWSInsightsIndexService.GetCostAndUsage\n\ncontent-type;host;x-amz-date;x-amz-security-token;x-amz-target\n{payload_hash}"
        );
        let sts = format!(
            "AWS4-HMAC-SHA256\n20261228T010000Z\n20261228/us-east-1/ce/aws4_request\n{}",
            sha256_hex(canonical.as_bytes())
        );
        let k_date = hmac_sha256(b"AWS4wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY", b"20261228");
        let k_reg = hmac_sha256(&k_date, b"us-east-1");
        let k_svc = hmac_sha256(&k_reg, b"ce");
        let k_sig = hmac_sha256(&k_svc, b"aws4_request");
        let expected_sig = hex::encode(hmac_sha256(&k_sig, sts.as_bytes()));
        assert_eq!(
            signed.authorization,
            format!(
                "AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/20261228/us-east-1/ce/aws4_request, SignedHeaders=content-type;host;x-amz-date;x-amz-security-token;x-amz-target, Signature={expected_sig}"
            )
        );

        // Debug must NEVER expose the authorization header or session token.
        let dbg = format!("{signed:?}");
        assert!(!dbg.contains("AKIDEXAMPLE"));
        assert!(!dbg.contains("SESSION_TOKEN_EXAMPLE"));
        assert!(!dbg.contains(&expected_sig));
    }

    #[test]
    fn honors_estimated_false_preserves_units_omits_mixed_and_emits_verified_open_zero() {
        let now = parse_rfc3339("2026-12-28T01:00:00Z").unwrap();
        let window = FetchWindow {
            from: parse_date("2026-12-27").unwrap(),
            to: parse_date("2026-12-28").unwrap(),
            now_utc: now,
            local_offset_minutes: 480,
            is_backfill: false,
        };
        let body = r#"{
            "ResultsByTime": [
                {
                    "TimePeriod": {"Start": "2026-12-27", "End": "2026-12-28"},
                    "Estimated": false,
                    "Groups": [
                        {"Keys": ["Lightsail"], "Metrics": {
                            "UnblendedCost": {"Amount": "0.53", "Unit": "USD"},
                            "UsageQuantity": {"Amount": "24", "Unit": "hours"}
                        }},
                        {"Keys": ["S3"], "Metrics": {
                            "UnblendedCost": {"Amount": "0.36", "Unit": "USD"},
                            "UsageQuantity": {"Amount": "412", "Unit": "GB-Mo"}
                        }},
                        {"Keys": ["UnknownFirst"], "Metrics": {
                            "UnblendedCost": {"Amount": "0.01", "Unit": "USD"},
                            "UsageQuantity": {"Amount": "3", "Unit": "N/A"}
                        }},
                        {"Keys": ["UnknownFirst"], "Metrics": {
                            "UnblendedCost": {"Amount": "0.01", "Unit": "USD"},
                            "UsageQuantity": {"Amount": "1", "Unit": "hours"}
                        }},
                        {"Keys": ["UnknownLast"], "Metrics": {
                            "UnblendedCost": {"Amount": "0.01", "Unit": "USD"},
                            "UsageQuantity": {"Amount": "1", "Unit": "hours"}
                        }},
                        {"Keys": ["UnknownLast"], "Metrics": {
                            "UnblendedCost": {"Amount": "0.01", "Unit": "USD"},
                            "UsageQuantity": {"Amount": "3", "Unit": "N/A"}
                        }},
                        {"Keys": ["MixedSvc"], "Metrics": {
                            "UnblendedCost": {"Amount": "0.10", "Unit": "USD"},
                            "UsageQuantity": {"Amount": "10", "Unit": "hours"}
                        }},
                        {"Keys": ["MixedSvc"], "Metrics": {
                            "UnblendedCost": {"Amount": "0.05", "Unit": "USD"},
                            "UsageQuantity": {"Amount": "5", "Unit": "requests"}
                        }}
                    ]
                },
                {
                    "TimePeriod": {"Start": "2026-12-28", "End": "2026-12-29"},
                    "Estimated": true,
                    "Groups": []
                }
            ]
        }"#
        .to_owned();
        let batch = build_aws_batch(&[body], window, false, &[]).unwrap();
        // 27 Dec: Estimated=false must be preserved; GB-Mo is usage/gb-month (NOT level/gb);
        // MixedSvc usage is omitted while cost sums to 0.15.
        match &batch.days[0] {
            (
                _,
                DayOutcome::Certified {
                    coverage,
                    observations,
                    ..
                },
            ) => {
                assert_eq!(*coverage, CoverageState::Complete);
                assert!(observations.iter().all(|o| !o.estimated));
                assert!(observations.iter().any(|o| o.entity == "S3"
                    && o.metric == "usage"
                    && o.unit == "gb-month"
                    && o.value == "412"));
                assert!(
                    observations
                        .iter()
                        .any(|o| o.entity == "MixedSvc" && o.metric == "cost" && o.value == "0.15")
                );
                // Whichever unit comes first, a partly unknown quantity is not a quantity.
                for entity in ["MixedSvc", "UnknownFirst", "UnknownLast"] {
                    assert!(
                        !observations
                            .iter()
                            .any(|o| o.entity == entity && o.metric != "cost"),
                        "{entity}"
                    );
                }
            }
            _ => panic!("expected complete"),
        }
        // 28 Dec: verified empty open period emits explicit 0.00 estimated=true.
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
                assert!(observations[0].estimated);
            }
            _ => panic!("expected open"),
        }
    }
}
