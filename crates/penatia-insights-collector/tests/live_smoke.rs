//! Opt-in, read-only live smoke test against real configured provider accounts.
//!
//! Never runs in CI or default `cargo test`. Run manually with:
//!   PENATIA_INSIGHTS_CONFIG=/path/to/insights.toml \
//!   cargo test -p penatia-insights-collector --features live -- --ignored --nocapture

#![cfg(feature = "live")]

use std::path::Path;
use std::time::Duration;

use penatia_insights_collector::adapters::{AdapterContext, ProviderEndpoints, adapter_for};
use penatia_insights_collector::clock::{Clock, SystemClock, local_date, sub_days};
use penatia_insights_collector::config::InsightsConfig;
use penatia_insights_collector::http::{RetryPolicy, build_client};
use penatia_insights_collector::types::{DayBasis, FetchWindow, SourceId};

#[tokio::test]
#[ignore = "live opt-in smoke test against real provider APIs"]
async fn live_smoke_read_only_one_small_request_per_configured_source() {
    let config_path = std::env::var("PENATIA_INSIGHTS_CONFIG")
        .expect("set PENATIA_INSIGHTS_CONFIG to run the live smoke test");
    let (cfg, _warnings) = InsightsConfig::load_file(Path::new(&config_path))
        .expect("insights.toml failed validation");
    let offset = cfg.local_utc_offset_minutes().unwrap();
    let http = build_client(Duration::from_secs(30)).unwrap();
    let endpoints = ProviderEndpoints::production();
    let now = SystemClock.now_utc();

    let ctx = AdapterContext {
        http: &http,
        config: &cfg,
        endpoints: &endpoints,
        retry: RetryPolicy::default(),
        market_holdings: Vec::new(),
        open_github_prs: Vec::new(),
        stale_github_days: Vec::new(),
    };

    for source in SourceId::ALL {
        if source == SourceId::Fixed || !cfg.is_source_activatable(source) {
            continue;
        }
        // AWS Cost Explorer charges $0.01/request: require explicit opt-in even in live smoke.
        if source == SourceId::Aws && std::env::var("PENATIA_LIVE_ALLOW_AWS").as_deref() != Ok("1")
        {
            eprintln!("skipping aws (set PENATIA_LIVE_ALLOW_AWS=1 to include billable CE request)");
            continue;
        }
        let today = match source.day_basis() {
            DayBasis::Utc => now.date(),
            DayBasis::Local => local_date(now, offset),
        };
        let window = FetchWindow {
            from: sub_days(today, 1),
            to: today,
            now_utc: now,
            local_offset_minutes: offset,
            is_backfill: false,
        };
        let adapter = adapter_for(source).unwrap();
        let batch = adapter
            .fetch(&ctx, window, None)
            .await
            .unwrap_or_else(|e| panic!("live smoke failed for {source}: {e}"));
        eprintln!(
            "live smoke OK: source={} days={} incomplete={}",
            source,
            batch.days.len(),
            batch.incomplete
        );
    }
}
