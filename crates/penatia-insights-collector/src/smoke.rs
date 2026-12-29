//! Bounded read-only live smoke probes (Astra #16).
//!
//! Issues AT MOST ONE read-only HTTP request per enabled, activatable provider:
//! - Requires real configured market holdings for Yahoo and CoinGecko (fails if absent).
//! - Requires explicit `allow_aws == true` to issue the single billable Cost Explorer request.
//! - Fails if zero probes were enabled so a silent zero-request pass is impossible.
//! - Validates response structure and redacts all mounted secrets on failure.

use std::path::Path;

use reqwest::{Client, Method};
use serde_json::json;
use time::OffsetDateTime;
use tokio::sync::watch;

use crate::adapters::aws::sign_aws_v4;
use crate::adapters::coingecko::parse_simple_price;
use crate::adapters::fx::parse_fx_response;
use crate::adapters::yahoo::parse_yahoo_chart;
use crate::adapters::{ProviderEndpoints, percent_encode_component};
use crate::clock::{format_date, local_date, start_of_utc_day, sub_days};
use crate::config::InsightsConfig;
use crate::http::{RetryPolicy, send_with_retry};
use crate::secrets::{read_aws_credentials_file, read_token_file};
use crate::types::{FetchError, FetchWindow, SourceId};

const GITHUB_API_VERSION: &str = "2022-11-28";
const ANTHROPIC_VERSION: &str = "2023-06-01";

#[derive(Debug, Clone)]
pub struct SmokeProbeResult {
    pub source: SourceId,
    pub detail: String,
}

/// Run exactly one bounded read-only probe per enabled, activatable provider.
pub async fn run_smoke_probes(
    http: &Client,
    config: &InsightsConfig,
    endpoints: &ProviderEndpoints,
    now_utc: OffsetDateTime,
    allow_aws: bool,
    cancel: &watch::Receiver<bool>,
) -> Result<Vec<SmokeProbeResult>, FetchError> {
    let offset = config
        .local_utc_offset_minutes()
        .map_err(FetchError::parse)?;
    let utc_today = now_utc.date();
    let local_today = local_date(now_utc, offset);
    let mounted_secrets = config.collect_mounted_secrets();
    let secret_refs: Vec<&str> = mounted_secrets.iter().map(String::as_str).collect();
    let policy = RetryPolicy::single_attempt();
    let mut results = Vec::new();

    for source in SourceId::ALL {
        if source == SourceId::Fixed || !config.is_source_activatable(source) {
            continue;
        }
        if source == SourceId::Aws && !allow_aws {
            continue;
        }

        let base = endpoints.url_for(source)?;
        match source {
            SourceId::Github => {
                let repos = config
                    .resolved_github_repos()
                    .map_err(|_| FetchError::parse("invalid GitHub repository config"))?;
                let first = repos.first().ok_or_else(|| {
                    FetchError::parse("github smoke probe requires at least one configured repo")
                })?;
                let token = read_token_file(&first.token_file)
                    .map_err(|_| FetchError::auth(None, "github token unreadable"))?;
                let mut s = secret_refs.clone();
                s.push(token.as_str());
                let url = format!(
                    "{base}/repos/{}/{}/commits?per_page=1",
                    first.owner, first.name
                );
                let resp = send_with_retry(
                    http,
                    Method::GET,
                    &url,
                    "smoke/github",
                    policy,
                    &s,
                    endpoints.loopback_only,
                    cancel,
                    |_attempt, req| {
                        Ok(req
                            .header("Authorization", format!("Bearer {token}"))
                            .header("Accept", "application/vnd.github+json")
                            .header("X-GitHub-Api-Version", GITHUB_API_VERSION))
                    },
                )
                .await?;
                let arr: serde_json::Value = serde_json::from_str(&resp.body)
                    .map_err(|_| FetchError::parse("github smoke probe returned non-JSON"))?;
                if !arr.is_array() {
                    return Err(FetchError::parse(
                        "github smoke probe expected JSON array from commits endpoint",
                    ));
                }
                results.push(SmokeProbeResult {
                    source,
                    detail: format!("probed {}", first.id),
                });
            }
            SourceId::Anthropic => {
                let path = config
                    .anthropic
                    .token_file
                    .as_deref()
                    .ok_or_else(|| FetchError::auth(None, "anthropic token_file missing"))?;
                let token = read_token_file(Path::new(path))
                    .map_err(|_| FetchError::auth(None, "anthropic token unreadable"))?;
                let mut s = secret_refs.clone();
                s.push(token.as_str());
                let yest = sub_days(utc_today, 1);
                let url = format!(
                    "{base}/v1/organizations/cost_report?starting_at={}T00:00:00Z&ending_at={}T00:00:00Z&bucket_width=1d&limit=1",
                    format_date(yest),
                    format_date(utc_today)
                );
                let resp = send_with_retry(
                    http,
                    Method::GET,
                    &url,
                    "smoke/anthropic",
                    policy,
                    &s,
                    endpoints.loopback_only,
                    cancel,
                    |_attempt, req| {
                        Ok(req
                            .header("x-api-key", &token)
                            .header("anthropic-version", ANTHROPIC_VERSION))
                    },
                )
                .await?;
                let val: serde_json::Value = serde_json::from_str(&resp.body)
                    .map_err(|_| FetchError::parse("anthropic smoke probe returned non-JSON"))?;
                if !val.get("data").is_some_and(serde_json::Value::is_array) {
                    return Err(FetchError::parse(
                        "anthropic smoke probe missing data array",
                    ));
                }
                results.push(SmokeProbeResult {
                    source,
                    detail: "cost_report reachable".to_owned(),
                });
            }
            SourceId::OpenAi => {
                let path = config
                    .openai
                    .token_file
                    .as_deref()
                    .ok_or_else(|| FetchError::auth(None, "openai token_file missing"))?;
                let token = read_token_file(Path::new(path))
                    .map_err(|_| FetchError::auth(None, "openai token unreadable"))?;
                let mut s = secret_refs.clone();
                s.push(token.as_str());
                let start_unix = start_of_utc_day(sub_days(utc_today, 1)).unix_timestamp();
                let end_unix = start_of_utc_day(utc_today).unix_timestamp();
                let url = format!(
                    "{base}/v1/organization/costs?start_time={start_unix}&end_time={end_unix}&bucket_width=1d&limit=1"
                );
                let resp = send_with_retry(
                    http,
                    Method::GET,
                    &url,
                    "smoke/openai",
                    policy,
                    &s,
                    endpoints.loopback_only,
                    cancel,
                    |_attempt, req| Ok(req.header("Authorization", format!("Bearer {token}"))),
                )
                .await?;
                let val: serde_json::Value = serde_json::from_str(&resp.body)
                    .map_err(|_| FetchError::parse("openai smoke probe returned non-JSON"))?;
                if !val.get("data").is_some_and(serde_json::Value::is_array) {
                    return Err(FetchError::parse("openai smoke probe missing data array"));
                }
                results.push(SmokeProbeResult {
                    source,
                    detail: "organization costs reachable".to_owned(),
                });
            }
            SourceId::OpenRouter => {
                let path = config
                    .openrouter
                    .token_file
                    .as_deref()
                    .ok_or_else(|| FetchError::auth(None, "openrouter token_file missing"))?;
                let token = read_token_file(Path::new(path))
                    .map_err(|_| FetchError::auth(None, "openrouter token unreadable"))?;
                let mut s = secret_refs.clone();
                s.push(token.as_str());
                let url = format!("{base}/api/v1/activity");
                let resp = send_with_retry(
                    http,
                    Method::GET,
                    &url,
                    "smoke/openrouter",
                    policy,
                    &s,
                    endpoints.loopback_only,
                    cancel,
                    |_attempt, req| Ok(req.header("Authorization", format!("Bearer {token}"))),
                )
                .await?;
                let val: serde_json::Value = serde_json::from_str(&resp.body)
                    .map_err(|_| FetchError::parse("openrouter smoke probe returned non-JSON"))?;
                if !val.get("data").is_some_and(serde_json::Value::is_array) {
                    return Err(FetchError::parse(
                        "openrouter smoke probe missing data array",
                    ));
                }
                results.push(SmokeProbeResult {
                    source,
                    detail: "activity endpoint reachable".to_owned(),
                });
            }
            SourceId::Aws => {
                if config.aws.region != "us-east-1" {
                    return Err(FetchError::parse("aws.region must be 'us-east-1'"));
                }
                let path = config
                    .aws
                    .credentials_file
                    .as_deref()
                    .ok_or_else(|| FetchError::auth(None, "aws credentials_file missing"))?;
                let creds = read_aws_credentials_file(Path::new(path))
                    .map_err(|_| FetchError::auth(None, "aws credentials unreadable"))?;
                let mut s = secret_refs.clone();
                s.push(creds.access_key_id.as_str());
                s.push(creds.secret_access_key.as_str());
                if let Some(ref st) = creds.session_token {
                    s.push(st.as_str());
                }
                let yest = sub_days(utc_today, 1);
                let payload = serde_json::to_vec(&json!({
                    "TimePeriod": {
                        "Start": format_date(yest),
                        "End": format_date(utc_today),
                    },
                    "Granularity": "DAILY",
                    "Metrics": ["UnblendedCost"],
                }))
                .map_err(|_| FetchError::parse("aws smoke payload error"))?;
                let url = format!("{base}/");
                let resp = send_with_retry(
                    http,
                    Method::POST,
                    &url,
                    "smoke/aws",
                    policy,
                    &s,
                    endpoints.loopback_only,
                    cancel,
                    |_attempt, mut req| {
                        let signed = sign_aws_v4(
                            "POST",
                            &url,
                            &[
                                ("content-type", "application/x-amz-json-1.1"),
                                ("x-amz-target", "AWSInsightsIndexService.GetCostAndUsage"),
                            ],
                            &payload,
                            &creds,
                            "us-east-1",
                            "ce",
                            now_utc,
                        )
                        .map_err(FetchError::parse)?;
                        req = req
                            .header("Content-Type", "application/x-amz-json-1.1")
                            .header("X-Amz-Target", "AWSInsightsIndexService.GetCostAndUsage")
                            .header("X-Amz-Date", &signed.amz_date)
                            .header("Authorization", &signed.authorization)
                            .body(payload.clone());
                        if let Some(ref st) = signed.security_token {
                            req = req.header("X-Amz-Security-Token", st);
                        }
                        Ok(req)
                    },
                )
                .await?;
                let val: serde_json::Value = serde_json::from_str(&resp.body)
                    .map_err(|_| FetchError::parse("aws smoke probe returned non-JSON"))?;
                if !val
                    .get("ResultsByTime")
                    .is_some_and(serde_json::Value::is_array)
                {
                    return Err(FetchError::parse(
                        "aws smoke probe missing ResultsByTime array",
                    ));
                }
                results.push(SmokeProbeResult {
                    source,
                    detail: "Cost Explorer reachable (1 request)".to_owned(),
                });
            }
            SourceId::Fx => {
                let from = sub_days(local_today, 5);
                let url = format!(
                    "{base}/v1/{}..{}?base=USD&symbols=SGD",
                    format_date(from),
                    format_date(local_today)
                );
                let resp = send_with_retry(
                    http,
                    Method::GET,
                    &url,
                    "smoke/fx",
                    policy,
                    &secret_refs,
                    endpoints.loopback_only,
                    cancel,
                    |_attempt, req| Ok(req),
                )
                .await?;
                let win = FetchWindow {
                    from,
                    to: local_today,
                    now_utc,
                    local_offset_minutes: offset,
                    is_backfill: false,
                };
                parse_fx_response(&resp.body, win)?;
                results.push(SmokeProbeResult {
                    source,
                    detail: "USD/SGD series valid".to_owned(),
                });
            }
            SourceId::Yahoo => {
                let holding = config
                    .holdings
                    .iter()
                    .find(|h| h.kind == "market" && h.price_source.as_deref() == Some("yahoo"))
                    .ok_or_else(|| {
                        FetchError::parse(
                            "yahoo smoke probe requires at least one configured yahoo holding in insights.toml",
                        )
                    })?;
                let sym = holding
                    .symbol
                    .as_deref()
                    .ok_or_else(|| FetchError::parse("yahoo holding missing symbol"))?;
                let url = format!(
                    "{base}/v8/finance/chart/{}?range=5d&interval=1d",
                    percent_encode_component(sym)
                );
                let resp = send_with_retry(
                    http,
                    Method::GET,
                    &url,
                    "smoke/yahoo",
                    policy,
                    &secret_refs,
                    endpoints.loopback_only,
                    cancel,
                    |_attempt, req| Ok(req),
                )
                .await?;
                parse_yahoo_chart(&resp.body, sym, &holding.ccy, local_today)?;
                results.push(SmokeProbeResult {
                    source,
                    detail: format!("probed {sym}"),
                });
            }
            SourceId::CoinGecko => {
                let holding = config
                    .holdings
                    .iter()
                    .find(|h| h.kind == "market" && h.price_source.as_deref() == Some("coingecko"))
                    .ok_or_else(|| {
                        FetchError::parse(
                            "coingecko smoke probe requires at least one configured coingecko holding in insights.toml",
                        )
                    })?;
                let sym = holding
                    .symbol
                    .as_deref()
                    .ok_or_else(|| FetchError::parse("coingecko holding missing symbol"))?;
                let api_key = match config.coingecko.token_file.as_deref() {
                    Some(p) => Some(
                        read_token_file(Path::new(p))
                            .map_err(|_| FetchError::auth(None, "coingecko token unreadable"))?,
                    ),
                    None => None,
                };
                let mut s = secret_refs.clone();
                if let Some(ref k) = api_key {
                    s.push(k.as_str());
                }
                let ccy_lower = holding.ccy.to_ascii_lowercase();
                let url = format!(
                    "{base}/api/v3/simple/price?ids={}&vs_currencies={ccy_lower}",
                    percent_encode_component(sym)
                );
                let resp = send_with_retry(
                    http,
                    Method::GET,
                    &url,
                    "smoke/coingecko",
                    policy,
                    &s,
                    endpoints.loopback_only,
                    cancel,
                    |_attempt, mut req| {
                        if let Some(ref k) = api_key {
                            req = req.header("x-cg-demo-api-key", k);
                        }
                        Ok(req)
                    },
                )
                .await?;
                let (_rows, all_ok) = parse_simple_price(
                    &resp.body,
                    &[(sym.to_owned(), holding.ccy.clone())],
                    local_today,
                )?;
                if !all_ok {
                    return Err(FetchError::parse(
                        "coingecko smoke probe response omitted requested symbol",
                    ));
                }
                results.push(SmokeProbeResult {
                    source,
                    detail: format!("probed {sym}"),
                });
            }
            SourceId::Fixed => unreachable!(),
        }
    }

    if results.is_empty() {
        return Err(FetchError::parse(
            "smoke probe found zero enabled fetched sources to probe",
        ));
    }

    Ok(results)
}
