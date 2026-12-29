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

use std::future::Future;
use std::net::IpAddr;
use std::pin::Pin;

use reqwest::Client;
use time::Date;
use url::Url;

use crate::config::InsightsConfig;
use crate::http::RetryPolicy;
use crate::store::MarketHolding;
use crate::types::{FetchError, FetchWindow, FetchedBatch, SourceId};

/// Provider base URLs.
///
/// Production code always uses [`ProviderEndpoints::production`].
/// Loopback overrides are accepted ONLY through [`ProviderEndpoints::set_loopback_override`],
/// which rejects any non-loopback host and is called only by tests and `examples/testbed.rs`.
#[derive(Debug, Clone)]
pub struct ProviderEndpoints {
    pub github: String,
    pub anthropic: String,
    pub openai: String,
    pub openrouter: String,
    pub aws: String,
    pub fx: String,
    pub yahoo: String,
    pub coingecko: String,
}

impl ProviderEndpoints {
    /// Fixed production endpoints for all outbound providers.
    pub fn production() -> Self {
        Self {
            github: "https://api.github.com".to_owned(),
            anthropic: "https://api.anthropic.com".to_owned(),
            openai: "https://api.openai.com".to_owned(),
            openrouter: "https://openrouter.ai".to_owned(),
            aws: "https://ce.us-east-1.amazonaws.com".to_owned(),
            fx: "https://api.frankfurter.dev".to_owned(),
            yahoo: "https://query1.finance.yahoo.com".to_owned(),
            coingecko: "https://api.coingecko.com".to_owned(),
        }
    }

    /// Override one provider's base URL for offline testing; strictly requires a loopback host.
    pub fn set_loopback_override(&mut self, source: SourceId, raw_url: &str) -> Result<(), String> {
        validate_loopback_url(raw_url)?;
        let normalized = raw_url.trim_end_matches('/').to_owned();
        match source {
            SourceId::Github => self.github = normalized,
            SourceId::Anthropic => self.anthropic = normalized,
            SourceId::OpenAi => self.openai = normalized,
            SourceId::OpenRouter => self.openrouter = normalized,
            SourceId::Aws => self.aws = normalized,
            SourceId::Fx => self.fx = normalized,
            SourceId::Yahoo => self.yahoo = normalized,
            SourceId::CoinGecko => self.coingecko = normalized,
            SourceId::Fixed => {
                return Err("source 'fixed' has no HTTP endpoint".to_owned());
            }
        }
        Ok(())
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

/// Shared execution context passed into every adapter fetch.
pub struct AdapterContext<'a> {
    pub http: &'a Client,
    pub config: &'a InsightsConfig,
    pub endpoints: &'a ProviderEndpoints,
    pub retry: RetryPolicy,
    pub market_holdings: Vec<MarketHolding>,
    pub open_github_prs: Vec<(String, u64)>,
    pub stale_github_days: Vec<Date>,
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
}
