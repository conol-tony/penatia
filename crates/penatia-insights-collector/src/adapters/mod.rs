//! Provider adapters behind one shared `Adapter` trait.
//!
//! Each provider lives in its own file (`github.rs`, `openrouter.rs`,
//! `anthropic.rs`, `openai.rs`, `aws.rs`, `fx.rs`, `coingecko.rs`, `yahoo.rs`).
//! `fixed` uses the dedicated advisory-locked posting transaction in `store.rs`.

pub mod anthropic;
pub mod aws;
pub mod coingecko;
pub mod fx;
pub mod github;
pub mod openai;
pub mod openrouter;
pub mod yahoo;

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::future::Future;
use std::net::IpAddr;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use reqwest::Client;
use time::{Date, Duration, OffsetDateTime};
use tokio::sync::watch;
use url::Url;

use crate::clock::{date_range_inclusive, start_of_utc_day};
use crate::config::InsightsConfig;
use crate::http::RetryPolicy;
use crate::money::Decimal;
use crate::store::MarketHolding;
use crate::types::{
    CoverageState, DayOutcome, FetchError, FetchWindow, FetchedBatch, ObservationRow,
    PartialReason, SourceId,
};

/// Provider base URLs.
///
/// Production code always uses [`ProviderEndpoints::production`].
/// Offline tests and `examples/testbed.rs` start from [`ProviderEndpoints::offline_unconfigured`]
/// (`loopback_only: true`, all endpoints `None`) and register explicit loopback overrides via
/// [`ProviderEndpoints::set_loopback_override`].
#[derive(Debug, Clone)]
pub struct ProviderEndpoints {
    pub loopback_only: bool,
    pub github: Option<String>,
    pub anthropic: Option<String>,
    pub openai: Option<String>,
    pub openrouter: Option<String>,
    pub aws: Option<String>,
    pub fx: Option<String>,
    pub yahoo: Option<String>,
    pub coingecko: Option<String>,
}

impl ProviderEndpoints {
    /// Fixed production HTTPS endpoints for all outbound providers.
    pub fn production() -> Self {
        Self {
            loopback_only: false,
            github: Some("https://api.github.com".to_owned()),
            anthropic: Some("https://api.anthropic.com".to_owned()),
            openai: Some("https://api.openai.com".to_owned()),
            openrouter: Some("https://openrouter.ai".to_owned()),
            aws: Some("https://ce.us-east-1.amazonaws.com".to_owned()),
            fx: Some("https://api.frankfurter.dev".to_owned()),
            yahoo: Some("https://query1.finance.yahoo.com".to_owned()),
            coingecko: Some("https://api.coingecko.com".to_owned()),
        }
    }

    /// Empty offline endpoint map: every provider is unconfigured until explicitly set to
    /// a loopback URL, and `loopback_only` is strictly enforced.
    pub fn offline_unconfigured() -> Self {
        Self {
            loopback_only: true,
            github: None,
            anthropic: None,
            openai: None,
            openrouter: None,
            aws: None,
            fx: None,
            yahoo: None,
            coingecko: None,
        }
    }

    /// Override one provider's base URL for offline testing; strictly requires a loopback host.
    pub fn set_loopback_override(&mut self, source: SourceId, raw_url: &str) -> Result<(), String> {
        validate_loopback_url(raw_url)?;
        let normalized = raw_url.trim_end_matches('/').to_owned();
        match source {
            SourceId::Github => self.github = Some(normalized),
            SourceId::Anthropic => self.anthropic = Some(normalized),
            SourceId::OpenAi => self.openai = Some(normalized),
            SourceId::OpenRouter => self.openrouter = Some(normalized),
            SourceId::Aws => self.aws = Some(normalized),
            SourceId::Fx => self.fx = Some(normalized),
            SourceId::Yahoo => self.yahoo = Some(normalized),
            SourceId::CoinGecko => self.coingecko = Some(normalized),
            SourceId::Fixed => {
                return Err("source 'fixed' has no HTTP endpoint".to_owned());
            }
        }
        Ok(())
    }

    /// Return whether an endpoint URL is configured for `source`.
    pub fn has_endpoint(&self, source: SourceId) -> bool {
        self.url_for(source).is_ok()
    }

    /// Resolve the configured base URL for `source`, failing immediately in offline mode
    /// if the source's override was omitted.
    pub fn url_for(&self, source: SourceId) -> Result<&str, FetchError> {
        let opt = match source {
            SourceId::Github => self.github.as_deref(),
            SourceId::Anthropic => self.anthropic.as_deref(),
            SourceId::OpenAi => self.openai.as_deref(),
            SourceId::OpenRouter => self.openrouter.as_deref(),
            SourceId::Aws => self.aws.as_deref(),
            SourceId::Fx => self.fx.as_deref(),
            SourceId::Yahoo => self.yahoo.as_deref(),
            SourceId::CoinGecko => self.coingecko.as_deref(),
            SourceId::Fixed => None,
        };
        opt.ok_or_else(|| {
            FetchError::network(format!(
                "no endpoint configured for source '{}' (offline mode requires explicit loopback override)",
                source.as_str()
            ))
        })
    }
}

/// Verify that a testbed override URL targets loopback (`127.0.0.1`, `::1`, or `localhost`).
pub fn validate_loopback_url(raw: &str) -> Result<(), String> {
    let parsed = Url::parse(raw).map_err(|e| format!("invalid override URL: {e}"))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err("override URL must use http or https".to_owned());
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("override URL must not contain userinfo".to_owned());
    }
    let Some(host) = parsed.host_str() else {
        return Err("override URL missing host".to_owned());
    };
    let is_loopback = if host.eq_ignore_ascii_case("localhost") {
        true
    } else {
        let bare = host.trim_start_matches('[').trim_end_matches(']');
        bare.parse::<IpAddr>()
            .map(|ip| ip.is_loopback())
            .unwrap_or(false)
    };
    if !is_loopback {
        return Err(format!(
            "refusing non-loopback override host '{host}': testbed allows loopback only"
        ));
    }
    Ok(())
}

/// Percent-encode a query parameter or path segment per RFC 3986 unreserved characters.
pub fn percent_encode_component(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for b in input.bytes() {
        let unreserved = b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~');
        if unreserved {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Validate and advance cursor-based pagination (`has_more` + `next_page`).
///
/// Rejects `has_more = true` without a non-empty `next_page`, repeated tokens,
/// or exceeding `max_pages` as `FetchError::parse`.
pub fn advance_page_token(
    has_more: bool,
    next_page: Option<String>,
    seen: &mut BTreeSet<String>,
    max_pages: usize,
    pages_fetched: usize,
    label: &str,
) -> Result<Option<String>, FetchError> {
    if !has_more {
        return Ok(None);
    }
    let Some(tok) = next_page.filter(|s| !s.is_empty()) else {
        return Err(FetchError::parse(format!(
            "{label}: provider signalled has_more=true without a next_page token"
        )));
    };
    if !seen.insert(tok.clone()) {
        return Err(FetchError::parse(format!(
            "{label}: provider returned a repeated pagination token"
        )));
    }
    if pages_fetched >= max_pages {
        return Err(FetchError::parse(format!(
            "{label}: pagination exceeded safety page limit"
        )));
    }
    Ok(Some(tok))
}

/// Token totals of one usage report, summed over its pages.
#[derive(Default)]
struct UsageReport {
    /// Days with a bucket.
    seen: BTreeSet<Date>,
    /// Days with a result that lacks a documented total.
    malformed: BTreeSet<Date>,
    tokens: BTreeMap<(Date, String), u128>,
}

impl UsageReport {
    fn add(&mut self, day: Date, entity: String, total: Option<u128>) {
        match total {
            Some(total) => *self.tokens.entry((day, entity)).or_insert(0) += total,
            None => {
                self.malformed.insert(day);
            }
        }
    }

    /// Hand over the usable days: a malformed result makes its whole day of this report unusable.
    /// Returns the days this report certifies.
    fn finish(
        mut self,
        tokens: &mut BTreeMap<(Date, String), u128>,
        malformed: &mut BTreeSet<Date>,
    ) -> BTreeSet<Date> {
        for ((day, entity), total) in self.tokens {
            if !self.malformed.contains(&day) {
                *tokens.entry((day, entity)).or_insert(0) += total;
            }
        }
        self.seen.retain(|day| !self.malformed.contains(day));
        malformed.extend(self.malformed);
        self.seen
    }
}

/// Shared daily batch builder for work cost/usage providers (Anthropic and OpenAI).
///
/// A day is certified only when every report in `reports` (costs first, then each usage report)
/// returned a bucket for it, so a missing bucket never becomes a measured zero and never replaces
/// a complete day. A day in `malformed` had an unusable result: it is incomplete even while the
/// provider may still publish it. Days in `unsettled` are closed but the provider may still change them; they
/// are stored as `partial`/`settling`.
#[allow(clippy::too_many_arguments)]
pub fn build_daily_work_batch(
    window: FetchWindow,
    costs: &BTreeMap<(Date, String), Decimal>,
    tokens: &BTreeMap<(Date, String), u128>,
    reports: &[BTreeSet<Date>],
    malformed: &BTreeSet<Date>,
    unsettled: &BTreeSet<Date>,
    today_reason: PartialReason,
    lag_s: i32,
    emit_open_zero_when_cost_bucket_empty: bool,
    data_as_of: Option<OffsetDateTime>,
    provider_label: &str,
) -> Result<FetchedBatch, FetchError> {
    let utc_today = window.now_utc.date();
    let eff_to = window.to.min(utc_today);
    let requested_days = date_range_inclusive(window.from, eff_to);

    // If any closed day outside lag was requested and the provider returned ZERO cost
    // buckets across the entire requested window, treat the response as an ambiguous parse failure.
    let has_closed_outside_lag = requested_days.iter().any(|&day| {
        if day >= utc_today {
            return false;
        }
        let next_day_start = day
            .next_day()
            .map(start_of_utc_day)
            .unwrap_or(window.now_utc);
        lag_s <= 0 || window.now_utc >= next_day_start + Duration::seconds(i64::from(lag_s))
    });
    let any_requested_bucket_seen = requested_days
        .iter()
        .any(|d| reports.first().is_some_and(|costs| costs.contains(d)));
    if has_closed_outside_lag && !any_requested_bucket_seen {
        return Err(FetchError::parse(format!(
            "{provider_label}: response returned no cost buckets for requested window"
        )));
    }

    let mut batch = FetchedBatch::new();
    for day in requested_days {
        let mut obs = Vec::new();
        for ((d, entity), dec) in costs {
            if *d == day {
                obs.push(ObservationRow {
                    metric: "cost".to_owned(),
                    entity: entity.clone(),
                    day,
                    value: dec.to_cents_string().map_err(|_| {
                        FetchError::parse(format!("{provider_label}: cost rounding error"))
                    })?,
                    unit: "USD".to_owned(),
                    estimated: false,
                });
            }
        }
        for ((d, entity), tok) in tokens {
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

        let all_seen = reports.iter().all(|days| days.contains(&day));
        let is_today = day == utc_today;
        let next_day_start = day
            .next_day()
            .map(start_of_utc_day)
            .unwrap_or(window.now_utc);
        let within_lag =
            lag_s > 0 && window.now_utc < next_day_start + Duration::seconds(i64::from(lag_s));

        if !all_seen {
            if within_lag && !malformed.contains(&day) {
                // Not published yet. Keeps a complete row and any value stored before.
                batch.days.push((day, DayOutcome::SettlingIfNotComplete));
                continue;
            }
            batch.incomplete = true;
            batch.first_uncertified_day.get_or_insert(day);
            batch.days.push((
                day,
                DayOutcome::Incomplete {
                    certified_observations: obs,
                    certified_events: Vec::new(),
                    certified_prices: Vec::new(),
                },
            ));
            continue;
        }

        let coverage = if is_today {
            CoverageState::Partial(today_reason)
        } else if unsettled.contains(&day) {
            CoverageState::Partial(PartialReason::Settling)
        } else {
            CoverageState::Complete
        };
        if is_today
            && emit_open_zero_when_cost_bucket_empty
            && !obs.iter().any(|o| o.metric == "cost")
        {
            obs.push(ObservationRow {
                metric: "cost".to_owned(),
                entity: "Unattributed".to_owned(),
                day,
                value: "0.00".to_owned(),
                unit: "USD".to_owned(),
                estimated: false,
            });
        }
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

    batch.data_as_of = data_as_of;
    Ok(batch)
}

/// GitHub commit `(additions, deletions)` keyed by `"{repo_id}:{sha}"`. Only answers that carried
/// the numbers are kept.
pub type CommitStatsCache = Arc<Mutex<HashMap<String, (u64, u64)>>>;

/// Submitted reviews of one pull request, kept for one run.
#[derive(Debug)]
pub struct PrReviews {
    /// `(review id, reviewer login, submission instant)`.
    pub submitted: Vec<(u64, Option<String>, OffsetDateTime)>,
    /// False when the page cap was reached.
    pub complete: bool,
}

/// Reviews by `(repo id, pull request number)`, so that consecutive windows of one run do not
/// request the same pull request again.
pub type PrReviewsCache = Arc<Mutex<HashMap<(String, u64), Arc<PrReviews>>>>;

/// Pages of workflow-run lists by request URL, kept for the life of the process and always
/// revalidated with their `ETag`: a finished run can be started again for 30 days, so an old list
/// is never assumed to be unchanged. GitHub does not count an answer "304 Not Modified" against
/// the hourly limit.
pub type RunPagesCache = Arc<Mutex<HashMap<String, Arc<github::CachedRunPage>>>>;

/// Shared execution context passed into every adapter fetch.
pub struct AdapterContext<'a> {
    pub http: &'a Client,
    pub config: &'a InsightsConfig,
    pub endpoints: &'a ProviderEndpoints,
    pub retry: RetryPolicy,
    pub secrets: Vec<String>,
    pub cancel: watch::Receiver<bool>,
    pub market_holdings: Vec<MarketHolding>,
    pub open_github_prs: Vec<(String, u64)>,
    /// When set for GitHub stale-day catch-up, fetch ONLY these newly added repo IDs
    /// and emit `MergeCertifiedEntities` / `MergeIncompleteEntities` outcomes.
    pub github_repo_filter: Option<BTreeSet<String>>,
    pub commit_stats_cache: CommitStatsCache,
    pub pr_reviews_cache: PrReviewsCache,
    pub run_pages_cache: RunPagesCache,
}

impl<'a> AdapterContext<'a> {
    /// Collect references to all mounted secrets plus any extra per-call tokens.
    pub fn secret_refs<'b>(&'b self, extra: &[&'b str]) -> Vec<&'b str> {
        let mut refs: Vec<&'b str> = self.secrets.iter().map(String::as_str).collect();
        refs.extend_from_slice(extra);
        refs
    }
}

/// Shared provider fetch trait (Contract §6.2 step 6).
pub trait Adapter: Send + Sync {
    fn source(&self) -> SourceId;

    fn fetch<'a>(
        &'a self,
        ctx: &'a AdapterContext<'a>,
        window: FetchWindow,
        cursor: Option<&'a serde_json::Value>,
    ) -> Pin<Box<dyn Future<Output = Result<FetchedBatch, FetchError>> + Send + 'a>>;
}

/// Construct the adapter implementation for any fetched source.
pub fn adapter_for(source: SourceId) -> Option<Box<dyn Adapter>> {
    match source {
        SourceId::Github => Some(Box::new(github::GitHubAdapter)),
        SourceId::Anthropic => Some(Box::new(anthropic::AnthropicAdapter)),
        SourceId::OpenAi => Some(Box::new(openai::OpenAiAdapter)),
        SourceId::OpenRouter => Some(Box::new(openrouter::OpenRouterAdapter)),
        SourceId::Aws => Some(Box::new(aws::AwsAdapter)),
        SourceId::Fixed => None,
        SourceId::Fx => Some(Box::new(fx::FxAdapter)),
        SourceId::Yahoo => Some(Box::new(yahoo::YahooAdapter)),
        SourceId::CoinGecko => Some(Box::new(coingecko::CoinGeckoAdapter)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loopback_validation() {
        assert!(validate_loopback_url("http://127.0.0.1:18000").is_ok());
        assert!(validate_loopback_url("http://[::1]:18000").is_ok());
        assert!(validate_loopback_url("http://localhost:8080").is_ok());
        assert!(validate_loopback_url("https://api.github.com").is_err());
        assert!(validate_loopback_url("http://192.168.1.10:8080").is_err());
        assert!(validate_loopback_url("http://user:pass@127.0.0.1:8080").is_err());
    }

    #[test]
    fn offline_endpoints_start_unconfigured_and_require_override() {
        let mut ep = ProviderEndpoints::offline_unconfigured();
        assert!(ep.loopback_only);
        assert!(ep.url_for(SourceId::Anthropic).is_err());
        assert!(ep.url_for(SourceId::Github).is_err());
        ep.set_loopback_override(SourceId::Anthropic, "http://127.0.0.1:19999/")
            .unwrap();
        assert_eq!(
            ep.url_for(SourceId::Anthropic).unwrap(),
            "http://127.0.0.1:19999"
        );
        assert!(ep.url_for(SourceId::Github).is_err());
    }

    #[test]
    fn pagination_helper_rejects_missing_and_repeated_tokens() {
        let mut seen = BTreeSet::new();
        assert!(
            advance_page_token(false, None, &mut seen, 10, 1, "test")
                .unwrap()
                .is_none()
        );
        assert!(advance_page_token(true, None, &mut seen, 10, 1, "test").is_err());
        assert!(advance_page_token(true, Some(String::new()), &mut seen, 10, 1, "test").is_err());
        assert_eq!(
            advance_page_token(true, Some("p2".to_owned()), &mut seen, 10, 1, "test").unwrap(),
            Some("p2".to_owned())
        );
        assert!(advance_page_token(true, Some("p2".to_owned()), &mut seen, 10, 2, "test").is_err());
    }

    #[test]
    fn percent_encodes_query_tokens() {
        assert_eq!(
            percent_encode_component("abc+def/123=xyz&foo=bar"),
            "abc%2Bdef%2F123%3Dxyz%26foo%3Dbar"
        );
    }
}
