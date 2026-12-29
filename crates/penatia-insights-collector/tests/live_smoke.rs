//! Opt-in, read-only live smoke test against real configured provider accounts (Astra #16).
//!
//! Issues AT MOST ONE bounded read-only request per enabled provider:
//! - Requires real configured market holdings for Yahoo and CoinGecko.
//! - Requires explicit `PENATIA_LIVE_ALLOW_AWS=1` to include the single billable Cost Explorer request.
//! - Fails if zero enabled providers were probed or any response fails validation.
//!
//! Never runs in CI or default `cargo test`. Run manually with:
//!   PENATIA_INSIGHTS_CONFIG=/path/to/insights.toml \
//!   cargo test -p penatia-insights-collector --features live -- --ignored --nocapture

#![cfg(feature = "live")]

use std::path::Path;
use std::time::Duration;

use tokio::sync::watch;

use penatia_insights_collector::adapters::ProviderEndpoints;
use penatia_insights_collector::clock::{Clock, SystemClock};
use penatia_insights_collector::config::InsightsConfig;
use penatia_insights_collector::http::build_production_client;
use penatia_insights_collector::smoke::run_smoke_probes;

#[tokio::test]
#[ignore = "live opt-in smoke test against real provider APIs"]
async fn live_smoke_read_only_one_small_request_per_configured_source() {
    let config_path = std::env::var("PENATIA_INSIGHTS_CONFIG")
        .expect("set PENATIA_INSIGHTS_CONFIG to run the live smoke test");
    let (cfg, _warnings) = InsightsConfig::load_file(Path::new(&config_path))
        .expect("insights.toml failed validation");
    let http = build_production_client(Duration::from_secs(30)).unwrap();
    let endpoints = ProviderEndpoints::production();
    let now = SystemClock.now_utc();
    let allow_aws = std::env::var("PENATIA_LIVE_ALLOW_AWS").as_deref() == Ok("1");
    let (_tx, cancel) = watch::channel(false);

    let results = run_smoke_probes(&http, &cfg, &endpoints, now, allow_aws, &cancel)
        .await
        .unwrap_or_else(|e| panic!("live smoke failed: {e}"));

    for r in &results {
        eprintln!("live smoke OK: source={} detail={}", r.source, r.detail);
    }
}
