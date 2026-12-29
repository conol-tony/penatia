//! Loopback stub-server tests for all fetched provider adapters, security/redaction,
//! redirects, offline guards, GitHub reviews & CI, pagination/certification, Retry-After,
//! body timeouts, cancellation, smoke probes, and config validation.

mod common {
    pub mod fixture_gen;
}

use std::collections::HashMap;
use std::fs;
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::Router;
use axum::extract::{Path as AxumPath, Query};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post};
use serde_json::json;
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::watch;

use penatia_insights_collector::adapters::{AdapterContext, ProviderEndpoints, adapter_for};
use penatia_insights_collector::clock::{format_date, parse_date, parse_rfc3339};
use penatia_insights_collector::config::InsightsConfig;
use penatia_insights_collector::http::{RetryPolicy, build_offline_client};
use penatia_insights_collector::smoke::run_smoke_probes;
use penatia_insights_collector::store::MarketHolding;
use penatia_insights_collector::types::{
    CoverageState, DayOutcome, ErrorKind, FetchWindow, PartialReason, SourceId,
};

async fn spawn_stub(router: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    format!("http://{addr}")
}

fn write_secret(dir: &TempDir, name: &str, content: &str) -> String {
    let p = dir.path().join(name);
    fs::write(&p, content).unwrap();
    p.to_string_lossy().into_owned()
}

fn build_all_sources_config(dir: &TempDir, planted_token: &str) -> InsightsConfig {
    let gh_tok = write_secret(dir, "github", planted_token);
    let ant_tok = write_secret(dir, "anthropic", planted_token);
    let oai_tok = write_secret(dir, "openai", planted_token);
    let or_tok = write_secret(dir, "openrouter", planted_token);
    let cg_tok = write_secret(dir, "coingecko", planted_token);
    let aws_creds = write_secret(
        dir,
        "aws",
        &format!(
            "access_key_id = AKIAEXAMPLE12345\nsecret_access_key = {planted_token}\nsession_token = SESS_{planted_token}\n"
        ),
    );
    let toml_str = format!(
        r#"
local_utc_offset = "+08:00"

[github]
enabled = true
actor = "fixture"
pinned_repos = ["fixture/penatia"]

[[github.owner]]
login = "fixture"
token_file = "{gh_tok}"
repos = ["penatia"]

[anthropic]
enabled = true
token_file = "{ant_tok}"

[openai]
enabled = true
token_file = "{oai_tok}"

[openrouter]
enabled = true
token_file = "{or_tok}"

[aws]
enabled = true
credentials_file = "{aws_creds}"
region = "us-east-1"

[fixed]
enabled = true

[fx]
enabled = true

[yahoo]
enabled = true

[coingecko]
enabled = true
token_file = "{cg_tok}"

[[account]]
id = "brok"
name = "Brokerage"
sort = 1

[[holding]]
id = "dbs"
account_id = "brok"
name = "DBS"
class = "equities"
ccy = "SGD"
liquid = true
kind = "market"
symbol = "D05.SI"
price_source = "yahoo"
sort = 1
opened_on = "2025-12-23"

[[holding]]
id = "eth"
account_id = "brok"
name = "ETH"
class = "crypto"
ccy = "USD"
liquid = true
kind = "market"
symbol = "ethereum"
price_source = "coingecko"
sort = 2
opened_on = "2025-12-23"
"#
    );
    InsightsConfig::parse_and_validate(&toml_str).unwrap().0
}

fn make_ctx<'a>(
    http: &'a reqwest::Client,
    cfg: &'a InsightsConfig,
    endpoints: &'a ProviderEndpoints,
    cancel: watch::Receiver<bool>,
    market_holdings: Vec<MarketHolding>,
) -> AdapterContext<'a> {
    AdapterContext {
        http,
        config: cfg,
        endpoints,
        retry: RetryPolicy::fast_for_tests(),
        secrets: cfg.collect_mounted_secrets(),
        cancel,
        market_holdings,
        open_github_prs: Vec::new(),
        github_repo_filter: None,
        commit_stats_cache: Arc::new(Mutex::new(HashMap::new())),
        pr_reviews_cache: Arc::new(Mutex::new(HashMap::new())),
        run_pages_cache: Arc::new(Mutex::new(HashMap::new())),
    }
}

#[tokio::test]
async fn stub_tests_all_eight_fetched_adapters_against_documented_shapes() {
    let dir = TempDir::new().unwrap();
    let planted = "opaque_sentinel_value_98765";
    let cfg = build_all_sources_config(&dir, planted);
    let http = build_offline_client(Duration::from_secs(5)).unwrap();
    let (_tx, cancel) = watch::channel(false);

    let router = Router::new()
        .route(
            "/repos/fixture/penatia/commits",
            get(|| async { include_str!("fixtures/github/commits.json") }),
        )
        .route(
            "/repos/fixture/penatia/pulls",
            get(|| async { include_str!("fixtures/github/pulls.json") }),
        )
        .route(
            "/repos/fixture/penatia/pulls/101/reviews",
            get(|| async { include_str!("fixtures/github/reviews.json") }),
        )
        .route(
            "/repos/fixture/penatia/actions/runs",
            get(|| async { include_str!("fixtures/github/workflow_runs.json") }),
        )
        .route(
            "/api/v1/activity",
            get(|| async { include_str!("fixtures/openrouter/activity.json") }),
        )
        .route(
            "/v1/organizations/cost_report",
            get(|headers: HeaderMap| async move {
                assert!(
                    !headers.contains_key("anthropic-beta"),
                    "Anthropic request must NOT send undocumented anthropic-beta header"
                );
                assert_eq!(
                    headers
                        .get("anthropic-version")
                        .and_then(|v| v.to_str().ok()),
                    Some("2023-06-01")
                );
                include_str!("fixtures/anthropic/cost_report.json")
            }),
        )
        .route(
            "/v1/organizations/usage_report/messages",
            get(|headers: HeaderMap| async move {
                assert!(!headers.contains_key("anthropic-beta"));
                include_str!("fixtures/anthropic/usage_report.json")
            }),
        )
        .route(
            "/v1/organization/costs",
            get(|| async { include_str!("fixtures/openai/costs.json") }),
        )
        .route(
            "/v1/organization/usage/completions",
            get(|| async { include_str!("fixtures/openai/usage.json") }),
        )
        .route(
            "/v1/organization/usage/embeddings",
            get(|| async { include_str!("fixtures/openai/embeddings_usage.json") }),
        )
        .route(
            "/",
            post(|headers: HeaderMap| async move {
                assert!(headers.contains_key("authorization"));
                assert!(headers.contains_key("x-amz-date"));
                assert!(headers.contains_key("x-amz-security-token"));
                include_str!("fixtures/aws/cost_and_usage.json")
            }),
        )
        .route(
            "/v1/{range}",
            get(|| async { include_str!("fixtures/fx/rates.json") }),
        )
        .route(
            "/v8/finance/chart/D05.SI",
            get(|| async { include_str!("fixtures/yahoo/d05_si.json") }),
        )
        .route(
            "/v8/finance/chart/QQQ",
            get(|| async { include_str!("fixtures/yahoo/qqq.json") }),
        )
        .route(
            "/api/v3/simple/price",
            get(|| async { include_str!("fixtures/coingecko/simple_price.json") }),
        );

    let base = spawn_stub(router).await;
    let mut endpoints = ProviderEndpoints::offline_unconfigured();
    for src in [
        SourceId::Github,
        SourceId::Anthropic,
        SourceId::OpenAi,
        SourceId::OpenRouter,
        SourceId::Aws,
        SourceId::Fx,
        SourceId::Yahoo,
        SourceId::CoinGecko,
    ] {
        endpoints.set_loopback_override(src, &base).unwrap();
    }

    let market_holdings = vec![
        MarketHolding {
            id: "dbs".to_owned(),
            symbol: "D05.SI".to_owned(),
            ccy: "SGD".to_owned(),
            price_source: "yahoo".to_owned(),
            opened_on: parse_date("2025-12-23").unwrap(),
            closed_on: None,
        },
        MarketHolding {
            id: "qqq".to_owned(),
            symbol: "QQQ".to_owned(),
            ccy: "USD".to_owned(),
            price_source: "yahoo".to_owned(),
            opened_on: parse_date("2025-12-23").unwrap(),
            closed_on: None,
        },
        MarketHolding {
            id: "eth".to_owned(),
            symbol: "ethereum".to_owned(),
            ccy: "USD".to_owned(),
            price_source: "coingecko".to_owned(),
            opened_on: parse_date("2025-12-23").unwrap(),
            closed_on: None,
        },
    ];

    let ctx = make_ctx(&http, &cfg, &endpoints, cancel.clone(), market_holdings);

    // 1. GitHub: real PR reviews from `/pulls/101/reviews`, canonical links ignoring poisoned html_url.
    let gh = adapter_for(SourceId::Github).unwrap();
    let gh_batch = gh
        .fetch(
            &ctx,
            FetchWindow {
                from: parse_date("2026-12-27").unwrap(),
                to: parse_date("2026-12-28").unwrap(),
                now_utc: parse_rfc3339("2026-12-28T01:05:00Z").unwrap(),
                local_offset_minutes: 480,
                is_backfill: false,
            },
            None,
        )
        .await
        .unwrap();
    assert!(!gh_batch.incomplete);
    match &gh_batch.days[0] {
        (
            d,
            DayOutcome::Certified {
                coverage,
                observations,
                events,
                ..
            },
        ) => {
            assert_eq!(format_date(*d), "2026-12-27");
            assert_eq!(*coverage, CoverageState::Complete);
            assert!(
                observations
                    .iter()
                    .any(|o| o.metric == "commits" && o.value == "1")
            );
            assert!(
                observations
                    .iter()
                    .any(|o| o.metric == "reviews" && o.value == "1")
            );
            let pr = events.iter().find(|e| e.kind == "pull_request").unwrap();
            assert_eq!(pr.attrs["reviewed"], true);
            assert_eq!(
                pr.url.as_deref(),
                Some("https://github.com/fixture/penatia/pull/101")
            );
            let run = events.iter().find(|e| e.kind == "ci_run").unwrap();
            assert_eq!(
                run.url.as_deref(),
                Some("https://github.com/fixture/penatia/actions/runs/7300000000")
            );
        }
        _ => panic!("expected certified github day"),
    }
    // 28 Dec (open today) has explicit zeros for commits/additions/deletions/reviews.
    match &gh_batch.days[1] {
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
            assert!(
                observations
                    .iter()
                    .any(|o| o.metric == "commits" && o.value == "0")
            );
            assert!(
                observations
                    .iter()
                    .any(|o| o.metric == "reviews" && o.value == "0")
            );
        }
        _ => panic!("expected open today"),
    }

    // 2. OpenRouter: 27 Dec complete, 28 Dec partial/pending with no observation.
    let or = adapter_for(SourceId::OpenRouter).unwrap();
    let or_batch = or
        .fetch(
            &ctx,
            FetchWindow {
                from: parse_date("2026-12-27").unwrap(),
                to: parse_date("2026-12-28").unwrap(),
                now_utc: parse_rfc3339("2026-12-28T01:00:00Z").unwrap(),
                local_offset_minutes: 480,
                is_backfill: false,
            },
            None,
        )
        .await
        .unwrap();
    assert_eq!(or_batch.days.len(), 2);
    assert!(matches!(
        or_batch.days[1].1,
        DayOutcome::Certified {
            coverage: CoverageState::Partial(PartialReason::Pending),
            ref observations,
            ..
        } if observations.is_empty()
    ));

    // 3. Anthropic: cents converted once, nested cache_creation tokens summed, data_as_of = the
    //    cut-off the bucket declares (§8.2), never the end of the day.
    let ant = adapter_for(SourceId::Anthropic).unwrap();
    let ant_batch = ant
        .fetch(
            &ctx,
            FetchWindow {
                from: parse_date("2026-12-27").unwrap(),
                to: parse_date("2026-12-28").unwrap(),
                now_utc: parse_rfc3339("2026-12-28T01:02:00Z").unwrap(),
                local_offset_minutes: 480,
                is_backfill: false,
            },
            None,
        )
        .await
        .unwrap();
    assert_eq!(
        ant_batch.data_as_of,
        Some(parse_rfc3339("2026-12-27T21:00:00Z").unwrap())
    );
    match &ant_batch.days[0].1 {
        DayOutcome::Certified { observations, .. } => {
            // claude-opus tokens = 500000 + 100000 + 140000 + 6000 + 3250 = 749250
            assert!(
                observations.iter().any(|o| o.entity == "claude-opus"
                    && o.metric == "usage"
                    && o.value == "749250")
            );
        }
        _ => panic!("expected complete anthropic day"),
    }
    // The answer has no bucket for 28 Dec: stored as `partial`/`settling`, but never over rows that
    // an earlier answer certified (the first version replaced them with nothing).
    assert!(matches!(
        ant_batch.days[1].1,
        DayOutcome::SettlingIfNotComplete
    ));

    // 4. OpenAI: fetches BOTH completions and embeddings usage, aligns line_item to model name.
    let oai = adapter_for(SourceId::OpenAi).unwrap();
    let oai_batch = oai
        .fetch(
            &ctx,
            FetchWindow {
                from: parse_date("2026-12-27").unwrap(),
                to: parse_date("2026-12-28").unwrap(),
                now_utc: parse_rfc3339("2026-12-28T01:02:00Z").unwrap(),
                local_offset_minutes: 480,
                is_backfill: false,
            },
            None,
        )
        .await
        .unwrap();
    match &oai_batch.days[0].1 {
        DayOutcome::Certified { observations, .. } => {
            assert!(observations.iter().any(|o| o.entity == "text-embedding-3"
                && o.metric == "cost"
                && o.value == "0.08"));
            assert!(observations.iter().any(|o| o.entity == "text-embedding-3"
                && o.metric == "usage"
                && o.value == "520000"));
        }
        _ => panic!("expected certified openai day"),
    }

    // 5. AWS, 6. FX, 7. Yahoo, 8. CoinGecko.
    let aws_batch = adapter_for(SourceId::Aws)
        .unwrap()
        .fetch(
            &ctx,
            FetchWindow {
                from: parse_date("2026-12-27").unwrap(),
                to: parse_date("2026-12-28").unwrap(),
                now_utc: parse_rfc3339("2026-12-28T01:00:00Z").unwrap(),
                local_offset_minutes: 480,
                is_backfill: false,
            },
            None,
        )
        .await
        .unwrap();
    assert!(!aws_batch.incomplete);

    let fx_batch = adapter_for(SourceId::Fx)
        .unwrap()
        .fetch(
            &ctx,
            FetchWindow {
                from: parse_date("2026-12-24").unwrap(),
                to: parse_date("2026-12-28").unwrap(),
                now_utc: parse_rfc3339("2026-12-27T22:30:00Z").unwrap(),
                local_offset_minutes: 480,
                is_backfill: false,
            },
            None,
        )
        .await
        .unwrap();
    assert_eq!(fx_batch.days.len(), 5);

    let y_batch = adapter_for(SourceId::Yahoo)
        .unwrap()
        .fetch(
            &ctx,
            FetchWindow {
                from: parse_date("2026-12-24").unwrap(),
                to: parse_date("2026-12-28").unwrap(),
                now_utc: parse_rfc3339("2026-12-27T23:00:00Z").unwrap(),
                local_offset_minutes: 480,
                is_backfill: false,
            },
            None,
        )
        .await
        .unwrap();
    assert_eq!(y_batch.days.len(), 5);

    let cg_batch = adapter_for(SourceId::CoinGecko)
        .unwrap()
        .fetch(
            &ctx,
            FetchWindow {
                from: parse_date("2026-12-28").unwrap(),
                to: parse_date("2026-12-28").unwrap(),
                now_utc: parse_rfc3339("2026-12-27T23:00:00Z").unwrap(),
                local_offset_minutes: 480,
                is_backfill: false,
            },
            None,
        )
        .await
        .unwrap();
    assert!(!cg_batch.incomplete);
}

#[tokio::test]
async fn github_rate_limit_403_vs_plain_403_and_multi_repo_zero_search_calls() {
    let dir = TempDir::new().unwrap();
    let tok = write_secret(&dir, "gh", "ghp_rate_limit_test_token");
    let toml_str = format!(
        r#"
[github]
enabled = true
actor = "fixture"

[[github.owner]]
login = "fixture"
token_file = "{tok}"
repos = ["penatia", "conol", "homelab"]
"#
    );
    let cfg = InsightsConfig::parse_and_validate(&toml_str).unwrap().0;
    let http = build_offline_client(Duration::from_secs(5)).unwrap();
    let (_tx, cancel) = watch::channel(false);

    // 1. HTTP 403 WITH x-ratelimit-remaining: 0 -> RateLimited (Fable #1).
    //    `Retry-After: 0` would allow an inline retry; a 403 is still requested only once.
    let limited_hits = Arc::new(AtomicUsize::new(0));
    let lh_c = limited_hits.clone();
    let rl_router = Router::new().route(
        "/repos/fixture/{repo}/commits",
        get(move || {
            let h = lh_c.clone();
            async move {
                h.fetch_add(1, Ordering::SeqCst);
                (
                    StatusCode::FORBIDDEN,
                    [("x-ratelimit-remaining", "0"), ("Retry-After", "0")],
                    "API rate limit exceeded",
                )
            }
        }),
    );
    let rl_base = spawn_stub(rl_router).await;
    let mut ep = ProviderEndpoints::offline_unconfigured();
    ep.set_loopback_override(SourceId::Github, &rl_base)
        .unwrap();
    let ctx = make_ctx(&http, &cfg, &ep, cancel.clone(), Vec::new());
    let err = adapter_for(SourceId::Github)
        .unwrap()
        .fetch(
            &ctx,
            FetchWindow {
                from: parse_date("2026-12-27").unwrap(),
                to: parse_date("2026-12-28").unwrap(),
                now_utc: parse_rfc3339("2026-12-28T01:05:00Z").unwrap(),
                local_offset_minutes: 480,
                is_backfill: false,
            },
            None,
        )
        .await
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::RateLimited);
    assert_eq!(err.http_status, Some(403));
    assert!(err.retry_after_s.is_some());
    assert_eq!(limited_hits.load(Ordering::SeqCst), 1);

    // 2. Plain HTTP 403 WITHOUT rate-limit headers -> Auth, 1 attempt only.
    let plain_hits = Arc::new(AtomicUsize::new(0));
    let ph_c = plain_hits.clone();
    let auth_router = Router::new().route(
        "/repos/fixture/{repo}/commits",
        get(move || {
            let h = ph_c.clone();
            async move {
                h.fetch_add(1, Ordering::SeqCst);
                (StatusCode::FORBIDDEN, "Resource not accessible by token")
            }
        }),
    );
    let auth_base = spawn_stub(auth_router).await;
    let mut ep2 = ProviderEndpoints::offline_unconfigured();
    ep2.set_loopback_override(SourceId::Github, &auth_base)
        .unwrap();
    let ctx2 = make_ctx(&http, &cfg, &ep2, cancel.clone(), Vec::new());
    let err2 = adapter_for(SourceId::Github)
        .unwrap()
        .fetch(
            &ctx2,
            FetchWindow {
                from: parse_date("2026-12-27").unwrap(),
                to: parse_date("2026-12-28").unwrap(),
                now_utc: parse_rfc3339("2026-12-28T01:05:00Z").unwrap(),
                local_offset_minutes: 480,
                is_backfill: false,
            },
            None,
        )
        .await
        .unwrap_err();
    assert_eq!(err2.kind, ErrorKind::Auth);
    assert_eq!(err2.http_status, Some(403));
    assert_eq!(plain_hits.load(Ordering::SeqCst), 1);

    // 3. Full 7-day × 3-repo run uses ZERO /search/issues calls (Fable #1).
    let ds = Arc::new(common::fixture_gen::FixtureDataset::generate());
    let s8_base = spawn_stub(common::fixture_gen::build_section8_router(ds.clone())).await;
    let mut ep3 = ProviderEndpoints::offline_unconfigured();
    ep3.set_loopback_override(SourceId::Github, &s8_base)
        .unwrap();
    let ctx3 = make_ctx(&http, &cfg, &ep3, cancel, Vec::new());
    let batch = adapter_for(SourceId::Github)
        .unwrap()
        .fetch(
            &ctx3,
            FetchWindow {
                from: parse_date("2026-12-22").unwrap(),
                to: parse_date("2026-12-28").unwrap(),
                now_utc: parse_rfc3339("2026-12-28T01:05:00Z").unwrap(),
                local_offset_minutes: 480,
                is_backfill: false,
            },
            None,
        )
        .await
        .unwrap();
    assert!(!batch.incomplete);
    assert_eq!(batch.days.len(), 7);
    assert_eq!(
        ds.github_search_requests.load(Ordering::SeqCst),
        0,
        "7-day x 3-repo GitHub run must make 0 Search API requests"
    );
}

#[tokio::test]
async fn redirects_never_forward_custom_credential_headers_and_offline_refuses_missing_override() {
    let dir = TempDir::new().unwrap();
    let planted = "opaque_redirect_secret_443322";
    let cfg = build_all_sources_config(&dir, planted);
    let http = build_offline_client(Duration::from_secs(5)).unwrap();
    let (_tx, cancel) = watch::channel(false);

    // Second loopback server representing a redirect target that must NEVER receive any request.
    let target_hits = Arc::new(AtomicUsize::new(0));
    let th_c = target_hits.clone();
    let target_router = Router::new().fallback(move || {
        let h = th_c.clone();
        async move {
            h.fetch_add(1, Ordering::SeqCst);
            StatusCode::OK
        }
    });
    let target_base = spawn_stub(target_router).await;
    let target_loc = format!("{target_base}/steal");

    // First loopback server returning 302 Found to target_loc for Anthropic, CoinGecko, and AWS.
    let loc1 = target_loc.clone();
    let loc2 = target_loc.clone();
    let loc3 = target_loc.clone();
    let redir_router = Router::new()
        .route(
            "/v1/organizations/cost_report",
            get(move || async move { (StatusCode::FOUND, [("Location", loc1)]) }),
        )
        .route(
            // The window starts before today, so CoinGecko uses the range endpoint.
            "/api/v3/coins/ethereum/market_chart/range",
            get(move || async move { (StatusCode::FOUND, [("Location", loc2)]) }),
        )
        .route(
            "/",
            post(move || async move { (StatusCode::FOUND, [("Location", loc3)]) }),
        );
    let redir_base = spawn_stub(redir_router).await;
    let mut ep = ProviderEndpoints::offline_unconfigured();
    ep.set_loopback_override(SourceId::Anthropic, &redir_base)
        .unwrap();
    ep.set_loopback_override(SourceId::CoinGecko, &redir_base)
        .unwrap();
    ep.set_loopback_override(SourceId::Aws, &redir_base)
        .unwrap();

    let holdings = vec![MarketHolding {
        id: "eth".to_owned(),
        symbol: "ethereum".to_owned(),
        ccy: "USD".to_owned(),
        price_source: "coingecko".to_owned(),
        opened_on: parse_date("2025-12-23").unwrap(),
        closed_on: None,
    }];
    let ctx = make_ctx(&http, &cfg, &ep, cancel.clone(), holdings);
    let win = FetchWindow {
        from: parse_date("2026-12-27").unwrap(),
        to: parse_date("2026-12-28").unwrap(),
        now_utc: parse_rfc3339("2026-12-28T01:02:00Z").unwrap(),
        local_offset_minutes: 480,
        is_backfill: false,
    };

    for src in [SourceId::Anthropic, SourceId::CoinGecko, SourceId::Aws] {
        let err = adapter_for(src)
            .unwrap()
            .fetch(&ctx, win, None)
            .await
            .unwrap_err();
        assert_eq!(
            err.kind,
            ErrorKind::Upstream,
            "302 on {src} must be rejected"
        );
        assert_eq!(err.http_status, Some(302));
    }
    assert_eq!(
        target_hits.load(Ordering::SeqCst),
        0,
        "redirect target must receive ZERO requests with credential headers"
    );

    // Offline endpoints without an override for OpenAI must fail immediately without touching network.
    let err_missing = adapter_for(SourceId::OpenAi)
        .unwrap()
        .fetch(&ctx, win, None)
        .await
        .unwrap_err();
    assert_eq!(err_missing.kind, ErrorKind::Network);

    // Testbed CLI with missing or wrong override fails BEFORE opening nonexistent config/DB (Astra #2).
    let bin = env!("CARGO_BIN_EXE_penatia-insights-collector");
    let target_dir = std::path::Path::new(bin).parent().unwrap();
    let testbed_bin = target_dir.join("examples").join("testbed");
    if testbed_bin.exists() {
        let out = Command::new(&testbed_bin)
            .args([
                "collect",
                "--config",
                "/nonexistent/path/insights.toml",
                "--source",
                "openai",
                "--at",
                "2026-12-28T01:02:00Z",
                "--anthropic-url",
                &redir_base, // wrong source override!
            ])
            .output()
            .unwrap();
        assert!(!out.status.success());
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("--openai-url"),
            "expected missing --openai-url error before config open, got: {stderr}"
        );
    }
}

#[tokio::test]
async fn github_multiple_reviews_later_edits_overnight_ci_empty_ci_and_slice_certification() {
    let dir = TempDir::new().unwrap();
    let cfg = build_all_sources_config(&dir, "secret-gh-reviews");
    let http = build_offline_client(Duration::from_secs(5)).unwrap();
    let (_tx, cancel) = watch::channel(false);

    // Scenario A:
    // - PR #201 opened 25 Dec, edited 28 Dec; actor ("fixture") left TWO submitted reviews:
    //   one on 26 Dec, one on 27 Dec, plus one PENDING draft on 27 Dec (ignored).
    // - PR #190 (older open PR in open_github_prs) was NOT in the pulls list, refreshed via /pulls/190.
    // - Overnight CI run: started 26 Dec 23:55Z, finished (`updated_at`) 27 Dec 00:05Z -> counted on 27 Dec!
    // - A run created on 1 Dec finished on 28 Dec: found, because the list starts 35 days earlier.
    // - 26 Dec has NO CI runs -> certified complete with 0 CI events.
    let run_ranges = Arc::new(Mutex::new(Vec::<String>::new()));
    let r = run_ranges.clone();
    let router = Router::new()
        .route("/repos/fixture/penatia/commits", get(|| async { "[]" }))
        .route(
            "/repos/fixture/penatia/pulls",
            get(|| async {
                serde_json::to_string(&json!([{
                    "number": 201,
                    "node_id": "PR_201",
                    "title": "Later-edited PR",
                    "state": "open",
                    "created_at": "2026-12-25T10:00:00Z",
                    "updated_at": "2026-12-28T00:30:00Z",
                    "merged_at": null,
                    "closed_at": null
                }]))
                .unwrap()
            }),
        )
        .route(
            "/repos/fixture/penatia/pulls/201/reviews",
            get(|| async {
                serde_json::to_string(&json!([
                    {"id": 1, "user": {"login": "fixture"}, "state": "COMMENTED", "submitted_at": "2026-12-26T12:00:00Z"},
                    {"id": 2, "user": {"login": "fixture"}, "state": "APPROVED", "submitted_at": "2026-12-27T15:00:00Z"},
                    {"id": 3, "user": {"login": "fixture"}, "state": "PENDING", "submitted_at": "2026-12-27T16:00:00Z"}
                ]))
                .unwrap()
            }),
        )
        .route(
            "/repos/fixture/penatia/pulls/190",
            get(|| async {
                serde_json::to_string(&json!({
                    "number": 190,
                    "node_id": "PR_190",
                    "title": "Old still-open PR",
                    "state": "closed",
                    "created_at": "2026-12-01T10:00:00Z",
                    "updated_at": "2026-12-27T11:00:00Z",
                    "merged_at": "2026-12-27T11:00:00Z",
                    "closed_at": "2026-12-27T11:00:00Z"
                }))
                .unwrap()
            }),
        )
        .route(
            "/repos/fixture/penatia/pulls/190/reviews",
            get(|| async { "[]" }),
        )
        .route(
            "/repos/fixture/penatia/actions/runs",
            get(move |Query(q): Query<HashMap<String, String>>| { let ranges = r.clone(); async move {
                ranges.lock().unwrap().push(q["created"].clone());
                serde_json::to_string(&json!({
                    "total_count": 2,
                    "workflow_runs": [{
                        "id": 7400000002u64,
                        "run_number": 50002,
                        "name": "soak",
                        "display_title": "Long soak test",
                        "conclusion": "success",
                        "run_started_at": "2026-12-01T00:30:00Z",
                        "updated_at": "2026-12-28T00:30:00Z"
                    }, {
                        "id": 7400000001u64,
                        "run_number": 50001,
                        "name": "web",
                        "display_title": "Overnight build",
                        "conclusion": "success",
                        "run_started_at": "2026-12-26T23:55:00Z",
                        "updated_at": "2026-12-27T00:05:00Z"
                    }]
                }))
                .unwrap()
            }}),
        );

    let base = spawn_stub(router).await;
    let mut ep = ProviderEndpoints::offline_unconfigured();
    ep.set_loopback_override(SourceId::Github, &base).unwrap();
    let mut ctx = make_ctx(&http, &cfg, &ep, cancel.clone(), Vec::new());
    ctx.open_github_prs = vec![("fixture/penatia".to_owned(), 190)];

    let batch = adapter_for(SourceId::Github)
        .unwrap()
        .fetch(
            &ctx,
            FetchWindow {
                from: parse_date("2026-12-26").unwrap(),
                to: parse_date("2026-12-28").unwrap(),
                now_utc: parse_rfc3339("2026-12-28T01:05:00Z").unwrap(),
                local_offset_minutes: 480,
                is_backfill: false,
            },
            None,
        )
        .await
        .unwrap();
    // GitHub's longest run takes 35 days: 2026-12-26 -> 2026-11-21. (An earlier version of this
    // test expected one request for the whole time; the runs created before the window are a
    // request of their own now, so that an unchanged answer need not be sent again.)
    assert_eq!(
        *run_ranges.lock().unwrap(),
        ["2026-11-21..2026-12-25", "2026-12-26..2026-12-28"],
        "actions/runs must look back one maximal run duration, without a hole"
    );
    assert!(!batch.incomplete);

    // 26 Dec: 1 review (by submitted_at, unaffected by 28 Dec PR edit!), 0 CI runs.
    match &batch.days[0].1 {
        DayOutcome::Certified {
            coverage,
            observations,
            events,
            ..
        } => {
            assert_eq!(*coverage, CoverageState::Complete);
            assert!(
                observations
                    .iter()
                    .any(|o| o.metric == "reviews" && o.value == "1")
            );
            assert!(events.is_empty());
        }
        _ => panic!("expected complete 26 Dec"),
    }
    // 27 Dec: 1 review (PENDING ignored!), plus overnight CI run finished at 00:05Z!
    match &batch.days[1].1 {
        DayOutcome::Certified {
            observations,
            events,
            ..
        } => {
            assert!(
                observations
                    .iter()
                    .any(|o| o.metric == "reviews" && o.value == "1")
            );
            assert_eq!(events.len(), 1);
            assert_eq!(events[0].kind, "ci_run");
            assert_eq!(events[0].external_id, "run:7400000001");
            assert_eq!(events[0].attrs["duration_s"], 600);
        }
        _ => panic!("expected complete 27 Dec"),
    }
    // 28 Dec: 0 reviews (later edit on 28 Dec did NOT move reviews to 28 Dec!).
    match &batch.days[2].1 {
        DayOutcome::Certified {
            observations,
            events,
            ..
        } => {
            assert!(
                observations
                    .iter()
                    .any(|o| o.metric == "reviews" && o.value == "0")
            );
            assert_eq!(events.len(), 1);
            assert_eq!(events[0].external_id, "run:7400000002");
        }
        _ => panic!("expected open 28 Dec"),
    }
    // Extra events: PR #201 (opened 25 Dec, reviewed=true) + old PR #190 (merged, reviewed=false).
    assert!(
        batch
            .extra_events
            .iter()
            .any(|e| e.external_id == "pr:PR_201" && e.attrs["reviewed"] == true)
    );
    assert!(
        batch
            .extra_events
            .iter()
            .any(|e| e.external_id == "pr:PR_190"
                && e.attrs["reviewed"] == false
                && e.attrs["state"] == "merged")
    );

    // Scenario B (R2-3): Exactly 100 commits with NO `Link: rel="next"` header MUST be
    // certified complete (GitHub's pagination guide: follow only Link rel="next").
    let full_page_commits: Vec<serde_json::Value> = (0..100)
        .map(|i| {
            json!({
                "sha": format!("sha{i:04}"),
                "commit": {"committer": {"date": "2026-12-27T10:00:00Z"}},
                "stats": {"additions": 10, "deletions": 2}
            })
        })
        .collect();
    let full_json = serde_json::to_string(&full_page_commits).unwrap();
    let exact100_router = Router::new()
        .route(
            "/repos/fixture/penatia/commits",
            get(move || async move { full_json }),
        )
        .route(
            "/repos/fixture/penatia/pulls",
            get(|| async { include_str!("fixtures/github/pulls.json") }),
        )
        .route(
            "/repos/fixture/penatia/pulls/101/reviews",
            get(|| async { include_str!("fixtures/github/reviews.json") }),
        )
        .route(
            "/repos/fixture/penatia/actions/runs",
            get(|| async { r#"{"total_count":0,"workflow_runs":[]}"# }),
        );
    let exact100_base = spawn_stub(exact100_router).await;
    let mut ep_exact = ProviderEndpoints::offline_unconfigured();
    ep_exact
        .set_loopback_override(SourceId::Github, &exact100_base)
        .unwrap();
    let ctx_exact = make_ctx(&http, &cfg, &ep_exact, cancel.clone(), Vec::new());
    let exact_batch = adapter_for(SourceId::Github)
        .unwrap()
        .fetch(
            &ctx_exact,
            FetchWindow {
                from: parse_date("2026-12-27").unwrap(),
                to: parse_date("2026-12-27").unwrap(),
                now_utc: parse_rfc3339("2026-12-28T01:05:00Z").unwrap(),
                local_offset_minutes: 480,
                is_backfill: false,
            },
            None,
        )
        .await
        .unwrap();
    assert!(
        !exact_batch.incomplete,
        "a full page of 100 commits without Link: rel=\"next\" is the end of the list, not truncated"
    );
    match &exact_batch.days[0].1 {
        DayOutcome::Certified {
            coverage,
            observations,
            ..
        } => {
            assert_eq!(*coverage, CoverageState::Complete);
            assert!(
                observations
                    .iter()
                    .any(|o| o.metric == "commits" && o.value == "100")
            );
            assert!(
                observations
                    .iter()
                    .any(|o| o.metric == "additions" && o.value == "1000")
            );
        }
        _ => panic!("expected Certified day for exact 100 commits without Link rel=next"),
    }

    // Scenario C: Single-day commits hitting MAX_PAGES (10) WITH `Link: rel="next"` + valid reviews:
    // Commits/stats are NOT certified (never published as capped), while verified reviews ARE kept!
    let page_commit_json = serde_json::to_string(&vec![json!({
        "sha": "shacap01",
        "commit": {"committer": {"date": "2026-12-27T10:00:00Z"}},
        "stats": {"additions": 10, "deletions": 2}
    })])
    .unwrap();
    let cap_router = Router::new()
        .route(
            "/repos/fixture/penatia/commits",
            get(move |Query(q): Query<HashMap<String, String>>| {
                let body = page_commit_json.clone();
                async move {
                    let next_p = q
                        .get("page")
                        .and_then(|s| s.parse::<u32>().ok())
                        .unwrap_or(1)
                        + 1;
                    (
                        StatusCode::OK,
                        [(
                            "Link",
                            format!("<http://127.0.0.1/commits?page={next_p}>; rel=\"next\""),
                        )],
                        body,
                    )
                }
            }),
        )
        .route(
            "/repos/fixture/penatia/pulls",
            get(|| async { include_str!("fixtures/github/pulls.json") }),
        )
        .route(
            "/repos/fixture/penatia/pulls/101/reviews",
            get(|| async { include_str!("fixtures/github/reviews.json") }),
        )
        .route(
            "/repos/fixture/penatia/actions/runs",
            get(|| async { r#"{"total_count":0,"workflow_runs":[]}"# }),
        );
    let cap_base = spawn_stub(cap_router).await;
    let mut ep_cap = ProviderEndpoints::offline_unconfigured();
    ep_cap
        .set_loopback_override(SourceId::Github, &cap_base)
        .unwrap();
    let ctx_cap = make_ctx(&http, &cfg, &ep_cap, cancel, Vec::new());
    let cap_batch = adapter_for(SourceId::Github)
        .unwrap()
        .fetch(
            &ctx_cap,
            FetchWindow {
                from: parse_date("2026-12-27").unwrap(),
                to: parse_date("2026-12-27").unwrap(),
                now_utc: parse_rfc3339("2026-12-28T01:05:00Z").unwrap(),
                local_offset_minutes: 480,
                is_backfill: false,
            },
            None,
        )
        .await
        .unwrap();
    assert!(cap_batch.incomplete);
    match &cap_batch.days[0].1 {
        DayOutcome::Incomplete {
            certified_observations,
            ..
        } => {
            assert!(
                !certified_observations.iter().any(|o| o.metric == "commits"),
                "capped commits must NOT be emitted as certified"
            );
            assert!(
                certified_observations
                    .iter()
                    .any(|o| o.metric == "reviews" && o.value == "1"),
                "independently verified reviews slice must be preserved"
            );
        }
        _ => panic!("expected Incomplete day for capped commits"),
    }
}

#[tokio::test]
async fn github_splits_multi_day_overflow_and_fetches_cached_per_commit_stats() {
    let dir = TempDir::new().unwrap();
    let cfg = build_all_sources_config(&dir, "opaque-split-secret-991");
    let http = build_offline_client(Duration::from_secs(5)).unwrap();
    let (_tx, cancel) = watch::channel(false);

    // 1. Multi-day chunk (26..=27 Dec) where `/actions/runs` returns total_count=1500 on the
    //    multi-day query, and `/commits` returns infinite Link: rel="next" on the multi-day query,
    //    while single-day queries return clean paginated answers with NO inline `stats` on `/commits`
    //    so per-commit `GET /commits/{sha}` is exercised and cached!
    let detail_hits = Arc::new(AtomicUsize::new(0));
    let dh_c = detail_hits.clone();
    let overflow_hits = Arc::new(AtomicUsize::new(0));
    let oh = overflow_hits.clone();
    let router = Router::new()
        .route(
            "/repos/fixture/penatia/commits",
            get(|Query(q): Query<HashMap<String, String>>| async move {
                let since = q.get("since").cloned().unwrap_or_default();
                let until = q.get("until").cloned().unwrap_or_default();
                // Multi-day query spans 26..27 -> simulate >MAX_PAGES with Link: rel="next".
                if since.starts_with("2026-12-26") && until.starts_with("2026-12-27") {
                    let next_p = q
                        .get("page")
                        .and_then(|s| s.parse::<u32>().ok())
                        .unwrap_or(1)
                        + 1;
                    return (
                        StatusCode::OK,
                        [(
                            "Link",
                            format!("<http://127.0.0.1/commits?page={next_p}>; rel=\"next\""),
                        )],
                        serde_json::to_string(&vec![json!({
                            "sha": "multiday_dummy",
                            "commit": {"committer": {"date": "2026-12-26T10:00:00Z"}}
                        })])
                        .unwrap(),
                    );
                }
                // Single-day queries: omit `stats` so adapter MUST fetch `/commits/{sha}`!
                let body = if since.starts_with("2026-12-26") {
                    serde_json::to_string(&vec![json!({
                        "sha": "sha_dec26_a",
                        "commit": {"committer": {"date": "2026-12-26T12:00:00Z"}}
                    })])
                    .unwrap()
                } else {
                    serde_json::to_string(&vec![json!({
                        "sha": "sha_dec27_b",
                        "commit": {"committer": {"date": "2026-12-27T14:00:00Z"}}
                    })])
                    .unwrap()
                };
                (StatusCode::OK, [("Link", String::new())], body)
            }),
        )
        .route(
            "/repos/fixture/penatia/commits/{sha}",
            get(move |AxumPath(sha): AxumPath<String>| {
                let dh = dh_c.clone();
                async move {
                    dh.fetch_add(1, Ordering::SeqCst);
                    match sha.as_str() {
                        "sha_dec26_a" => {
                            r#"{"sha":"sha_dec26_a","stats":{"additions":40,"deletions":7}}"#
                        }
                        "sha_dec27_b" => {
                            r#"{"sha":"sha_dec27_b","stats":{"additions":15,"deletions":3}}"#
                        }
                        _ => r#"{"sha":"other","stats":{"additions":0,"deletions":0}}"#,
                    }
                }
            }),
        )
        .route("/repos/fixture/penatia/pulls", get(|| async { "[]" }))
        .route(
            "/repos/fixture/penatia/actions/runs",
            get(move |Query(q): Query<HashMap<String, String>>| {
                let oh = oh.clone();
                async move {
                    let created = q.get("created").cloned().unwrap_or_default();
                    // Every range of more than one day that holds 27 December is over GitHub's limit of
                    // 1000. (An earlier version named a range that is never requested.)
                    let (from, to) = created.split_once("..").unwrap();
                    let whole_days = to.len() == 10;
                    if whole_days && to >= "2026-12-27" && from != "2026-12-27" {
                        oh.fetch_add(1, Ordering::SeqCst);
                        return r#"{"total_count":1500,"workflow_runs":[]}"#.to_owned();
                    }
                    if created == "2026-12-27..2026-12-27" {
                        serde_json::to_string(&json!({
                            "total_count": 1,
                            "workflow_runs": [{
                                "id": 7500000001u64,
                                "run_number": 60001,
                                "name": "CG-build",
                                "display_title": "CG-142: fix login redirect",
                                "conclusion": "success",
                                "run_started_at": "2026-12-27T08:00:00Z",
                                "updated_at": "2026-12-27T08:04:00Z"
                            }]
                        }))
                        .unwrap()
                    } else {
                        r#"{"total_count":0,"workflow_runs":[]}"#.to_owned()
                    }
                }
            }),
        );

    let base = spawn_stub(router).await;
    let mut ep = ProviderEndpoints::offline_unconfigured();
    ep.set_loopback_override(SourceId::Github, &base).unwrap();
    let ctx = make_ctx(&http, &cfg, &ep, cancel.clone(), Vec::new());
    let win = FetchWindow {
        from: parse_date("2026-12-26").unwrap(),
        to: parse_date("2026-12-27").unwrap(),
        now_utc: parse_rfc3339("2026-12-28T01:05:00Z").unwrap(),
        local_offset_minutes: 480,
        is_backfill: false,
    };

    let batch = adapter_for(SourceId::Github)
        .unwrap()
        .fetch(&ctx, win, None)
        .await
        .unwrap();
    assert!(
        overflow_hits.load(Ordering::SeqCst) >= 1,
        "the range of runs must really overflow"
    );
    assert!(
        !batch.incomplete,
        "day-splitting overflowed commits and actions/runs must certify both days"
    );
    assert_eq!(
        detail_hits.load(Ordering::SeqCst),
        2,
        "must fetch /commits/{{sha}} once for each commit lacking inline stats"
    );
    match &batch.days[0].1 {
        DayOutcome::Certified { observations, .. } => {
            assert!(
                observations
                    .iter()
                    .any(|o| o.metric == "commits" && o.value == "1")
            );
            assert!(
                observations
                    .iter()
                    .any(|o| o.metric == "additions" && o.value == "40")
            );
            assert!(
                observations
                    .iter()
                    .any(|o| o.metric == "deletions" && o.value == "7")
            );
        }
        _ => panic!("expected certified 26 Dec after day split"),
    }
    match &batch.days[1].1 {
        DayOutcome::Certified {
            observations,
            events,
            ..
        } => {
            assert!(
                observations
                    .iter()
                    .any(|o| o.metric == "additions" && o.value == "15")
            );
            assert!(
                events.iter().any(|e| e.kind == "ci_run"
                    && e.title.as_deref() == Some("CG-142: fix login redirect"))
            );
        }
        _ => panic!("expected certified 27 Dec after day split"),
    }

    // Re-running with the same AdapterContext MUST reuse cached per-SHA commit stats (0 extra detail calls)!
    let _batch2 = adapter_for(SourceId::Github)
        .unwrap()
        .fetch(&ctx, win, None)
        .await
        .unwrap();
    assert_eq!(
        detail_hits.load(Ordering::SeqCst),
        2,
        "immutable per-SHA commit stats must be cached across runs"
    );

    // 2. When `/commits/{sha}` ALSO omits `stats`, `commits` IS certified while `additions`/`deletions`
    //    are NOT emitted and the day is marked `Incomplete` (never zero!).
    let missing_stats_router = Router::new()
        .route(
            "/repos/fixture/penatia/commits",
            get(|| async {
                r#"[{"sha":"nostats1","commit":{"committer":{"date":"2026-12-27T10:00:00Z"}}}]"#
            }),
        )
        .route(
            "/repos/fixture/penatia/commits/nostats1",
            get(|| async { r#"{"sha":"nostats1"}"# }),
        )
        .route("/repos/fixture/penatia/pulls", get(|| async { "[]" }))
        .route(
            "/repos/fixture/penatia/actions/runs",
            get(|| async { r#"{"total_count":0,"workflow_runs":[]}"# }),
        );
    let ms_base = spawn_stub(missing_stats_router).await;
    let mut ep_ms = ProviderEndpoints::offline_unconfigured();
    ep_ms
        .set_loopback_override(SourceId::Github, &ms_base)
        .unwrap();
    let ctx_ms = make_ctx(&http, &cfg, &ep_ms, cancel, Vec::new());
    let ms_batch = adapter_for(SourceId::Github)
        .unwrap()
        .fetch(
            &ctx_ms,
            FetchWindow {
                from: parse_date("2026-12-27").unwrap(),
                to: parse_date("2026-12-27").unwrap(),
                now_utc: parse_rfc3339("2026-12-28T01:05:00Z").unwrap(),
                local_offset_minutes: 480,
                is_backfill: false,
            },
            None,
        )
        .await
        .unwrap();
    assert!(ms_batch.incomplete);
    match &ms_batch.days[0].1 {
        DayOutcome::Incomplete {
            certified_observations,
            ..
        } => {
            assert!(
                certified_observations
                    .iter()
                    .any(|o| o.metric == "commits" && o.value == "1"),
                "commits count is still certified when detail stats are absent"
            );
            assert!(
                !certified_observations
                    .iter()
                    .any(|o| o.metric == "additions" || o.metric == "deletions"),
                "missing commit stats must NEVER be stored as zero"
            );
        }
        _ => panic!("expected Incomplete day when commit detail lacks stats"),
    }
}

#[tokio::test]
async fn secret_check_allows_ordinary_titles_rejects_mounted_secret_and_omits_unmounted_token() {
    let dir = TempDir::new().unwrap();
    let mounted = "ghp_MountedSecretForThisRun123456";
    let cfg = build_all_sources_config(&dir, mounted);
    let http = build_offline_client(Duration::from_secs(5)).unwrap();
    let (_tx, cancel) = watch::channel(false);

    // 1. All five ordinary titles from Fable Round 2 + workflow "CG-build" + an unmounted
    //    real-looking token in PR #306 (omitted as title = None without failing the run!).
    let ok_router = Router::new()
        .route("/repos/fixture/penatia/commits", get(|| async { "[]" }))
        .route(
            "/repos/fixture/penatia/pulls",
            get(|| async {
                serde_json::to_string(&json!([
                    {"number": 301, "node_id": "PR_301", "title": "Bump sk-learn to 1.5", "state": "open", "created_at": "2026-12-27T01:00:00Z", "updated_at": "2026-12-27T01:00:00Z"},
                    {"number": 302, "node_id": "PR_302", "title": "CG-142: fix login redirect", "state": "open", "created_at": "2026-12-27T02:00:00Z", "updated_at": "2026-12-27T02:00:00Z"},
                    {"number": 303, "node_id": "PR_303", "title": "Add ASIA region to deploy matrix", "state": "open", "created_at": "2026-12-27T03:00:00Z", "updated_at": "2026-12-27T03:00:00Z"},
                    {"number": 304, "node_id": "PR_304", "title": "Rotate AKIA key docs", "state": "open", "created_at": "2026-12-27T04:00:00Z", "updated_at": "2026-12-27T04:00:00Z"},
                    {"number": 305, "node_id": "PR_305", "title": "Use sk-proj style ids in fixtures", "state": "open", "created_at": "2026-12-27T05:00:00Z", "updated_at": "2026-12-27T05:00:00Z"},
                    {"number": 306, "node_id": "PR_306", "title": "Accidentally pasted ghp_UnmountedRealLookingToken123456", "state": "open", "created_at": "2026-12-27T06:00:00Z", "updated_at": "2026-12-27T06:00:00Z"}
                ]))
                .unwrap()
            }),
        )
        .route("/repos/fixture/penatia/pulls/{n}/reviews", get(|| async { "[]" }))
        .route(
            "/repos/fixture/penatia/actions/runs",
            get(|| async {
                serde_json::to_string(&json!({
                    "total_count": 1,
                    "workflow_runs": [{
                        "id": 7600000001u64,
                        "run_number": 70001,
                        "name": "CG-build",
                        "display_title": "Bump sk-learn to 1.5",
                        "conclusion": "success",
                        "run_started_at": "2026-12-27T09:00:00Z",
                        "updated_at": "2026-12-27T09:02:00Z"
                    }]
                }))
                .unwrap()
            }),
        );
    let ok_base = spawn_stub(ok_router).await;
    let mut ep_ok = ProviderEndpoints::offline_unconfigured();
    ep_ok
        .set_loopback_override(SourceId::Github, &ok_base)
        .unwrap();
    let ctx_ok = make_ctx(&http, &cfg, &ep_ok, cancel.clone(), Vec::new());
    let win = FetchWindow {
        from: parse_date("2026-12-27").unwrap(),
        to: parse_date("2026-12-27").unwrap(),
        now_utc: parse_rfc3339("2026-12-28T01:05:00Z").unwrap(),
        local_offset_minutes: 480,
        is_backfill: false,
    };
    let batch = adapter_for(SourceId::Github)
        .unwrap()
        .fetch(&ctx_ok, win, None)
        .await
        .unwrap();
    assert!(!batch.incomplete);
    let events = match &batch.days[0].1 {
        DayOutcome::Certified { events, .. } => events,
        _ => panic!("expected certified day"),
    };
    for (ext, expected_title) in [
        ("pr:PR_301", Some("Bump sk-learn to 1.5")),
        ("pr:PR_302", Some("CG-142: fix login redirect")),
        ("pr:PR_303", Some("Add ASIA region to deploy matrix")),
        ("pr:PR_304", Some("Rotate AKIA key docs")),
        ("pr:PR_305", Some("Use sk-proj style ids in fixtures")),
        ("pr:PR_306", None), // unmounted strict token pattern -> omitted, run succeeds!
        ("run:7600000001", Some("Bump sk-learn to 1.5")),
    ] {
        let ev = events
            .iter()
            .find(|e| e.external_id == ext)
            .unwrap_or_else(|| panic!("missing event {ext}"));
        assert_eq!(
            ev.title.as_deref(),
            expected_title,
            "title mismatch for {ext}"
        );
    }

    // 2. Real mounted secret echoed in a PR title MUST fail the run with ErrorKind::Parse!
    let leaked_title = format!("oops {mounted} leaked");
    let leak_router = Router::new()
        .route("/repos/fixture/penatia/commits", get(|| async { "[]" }))
        .route(
            "/repos/fixture/penatia/pulls",
            get(move || {
                let t = leaked_title.clone();
                async move {
                    serde_json::to_string(&json!([{
                        "number": 399,
                        "node_id": "PR_399",
                        "title": t,
                        "state": "open",
                        "created_at": "2026-12-27T01:00:00Z",
                        "updated_at": "2026-12-27T01:00:00Z"
                    }]))
                    .unwrap()
                }
            }),
        )
        .route(
            "/repos/fixture/penatia/pulls/399/reviews",
            get(|| async { "[]" }),
        )
        .route(
            "/repos/fixture/penatia/actions/runs",
            get(|| async { r#"{"total_count":0,"workflow_runs":[]}"# }),
        );
    let leak_base = spawn_stub(leak_router).await;
    let mut ep_leak = ProviderEndpoints::offline_unconfigured();
    ep_leak
        .set_loopback_override(SourceId::Github, &leak_base)
        .unwrap();
    let ctx_leak = make_ctx(&http, &cfg, &ep_leak, cancel, Vec::new());
    let err = adapter_for(SourceId::Github)
        .unwrap()
        .fetch(&ctx_leak, win, None)
        .await
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::Parse);
    assert!(!err.message.contains(mounted));
}

#[tokio::test]
async fn openai_has_more_without_next_page_and_aws_live_next_page_token_cap() {
    let dir = TempDir::new().unwrap();
    let cfg = build_all_sources_config(&dir, "secret-pag");
    let http = build_offline_client(Duration::from_secs(5)).unwrap();
    let (_tx, cancel) = watch::channel(false);

    // 1. OpenAI {"has_more": true, "data": []} without next_page -> Parse error (Astra #3, Fable #4).
    let oai_router = Router::new().route(
        "/v1/organization/costs",
        get(|| async { r#"{"has_more":true,"data":[]}"# }),
    );
    let oai_base = spawn_stub(oai_router).await;
    let mut ep = ProviderEndpoints::offline_unconfigured();
    ep.set_loopback_override(SourceId::OpenAi, &oai_base)
        .unwrap();
    let ctx = make_ctx(&http, &cfg, &ep, cancel.clone(), Vec::new());
    let err = adapter_for(SourceId::OpenAi)
        .unwrap()
        .fetch(
            &ctx,
            FetchWindow {
                from: parse_date("2026-12-27").unwrap(),
                to: parse_date("2026-12-28").unwrap(),
                now_utc: parse_rfc3339("2026-12-28T01:02:00Z").unwrap(),
                local_offset_minutes: 480,
                is_backfill: false,
            },
            None,
        )
        .await
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::Parse);

    // 2. AWS live run returning NextPageToken -> issues EXACTLY 1 billed request and marks Incomplete!
    let aws_hits = Arc::new(AtomicUsize::new(0));
    let ah_c = aws_hits.clone();
    let aws_router = Router::new().route(
        "/",
        post(move || {
            let h = ah_c.clone();
            async move {
                h.fetch_add(1, Ordering::SeqCst);
                r#"{"NextPageToken":"page2","ResultsByTime":[{"TimePeriod":{"Start":"2026-12-27","End":"2026-12-28"},"Estimated":true,"Groups":[]}]}"#
            }
        }),
    );
    let aws_base = spawn_stub(aws_router).await;
    let mut ep2 = ProviderEndpoints::offline_unconfigured();
    ep2.set_loopback_override(SourceId::Aws, &aws_base).unwrap();
    let ctx2 = make_ctx(&http, &cfg, &ep2, cancel, Vec::new());
    let aws_batch = adapter_for(SourceId::Aws)
        .unwrap()
        .fetch(
            &ctx2,
            FetchWindow {
                from: parse_date("2026-12-27").unwrap(),
                to: parse_date("2026-12-27").unwrap(),
                now_utc: parse_rfc3339("2026-12-28T01:00:00Z").unwrap(),
                local_offset_minutes: 480,
                is_backfill: false,
            },
            None,
        )
        .await
        .unwrap();
    assert_eq!(
        aws_hits.load(Ordering::SeqCst),
        1,
        "scheduled live AWS run must issue at most 1 Cost Explorer request"
    );
    assert!(aws_batch.incomplete);
    assert!(matches!(aws_batch.days[0].1, DayOutcome::Incomplete { .. }));
}

#[tokio::test]
async fn retry_after_long_deadline_body_timeout_retry_and_cancellation() {
    let dir = TempDir::new().unwrap();
    let cfg = build_all_sources_config(&dir, "secret-rl");

    // 1. Retry-After: 120 exceeds fast_for_tests max_inline_retry_after (2 s) ->
    //    fails immediately in 1 attempt with retry_after_s = Some(120) (never shortened!).
    let hits = Arc::new(AtomicUsize::new(0));
    let h_c = hits.clone();
    let rl_router = Router::new().route(
        "/api/v1/activity",
        get(move || {
            let h = h_c.clone();
            async move {
                h.fetch_add(1, Ordering::SeqCst);
                (
                    StatusCode::TOO_MANY_REQUESTS,
                    [("Retry-After", "120")],
                    "wait 120s",
                )
            }
        }),
    );
    let rl_base = spawn_stub(rl_router).await;
    let mut ep = ProviderEndpoints::offline_unconfigured();
    ep.set_loopback_override(SourceId::OpenRouter, &rl_base)
        .unwrap();
    let http = build_offline_client(Duration::from_secs(5)).unwrap();
    let (_tx, cancel) = watch::channel(false);
    let ctx = make_ctx(&http, &cfg, &ep, cancel.clone(), Vec::new());
    let win = FetchWindow {
        from: parse_date("2026-12-27").unwrap(),
        to: parse_date("2026-12-28").unwrap(),
        now_utc: parse_rfc3339("2026-12-28T01:00:00Z").unwrap(),
        local_offset_minutes: 480,
        is_backfill: false,
    };
    let err = adapter_for(SourceId::OpenRouter)
        .unwrap()
        .fetch(&ctx, win, None)
        .await
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::RateLimited);
    assert_eq!(err.retry_after_s, Some(120));
    assert_eq!(
        hits.load(Ordering::SeqCst),
        1,
        "must not retry inline when Retry-After exceeds inline cap"
    );

    // 1b. Only GitHub uses 403 for rate limits: OpenRouter's 403 is a credential error even with
    //     `Retry-After`, and is requested once.
    let forbidden_hits = Arc::new(AtomicUsize::new(0));
    let fh_c = forbidden_hits.clone();
    let forbidden_base = spawn_stub(Router::new().route(
        "/api/v1/activity",
        get(move || {
            let h = fh_c.clone();
            async move {
                h.fetch_add(1, Ordering::SeqCst);
                (StatusCode::FORBIDDEN, [("Retry-After", "0")], "no")
            }
        }),
    ))
    .await;
    let mut ep_forbidden = ProviderEndpoints::offline_unconfigured();
    ep_forbidden
        .set_loopback_override(SourceId::OpenRouter, &forbidden_base)
        .unwrap();
    let ctx_forbidden = make_ctx(&http, &cfg, &ep_forbidden, cancel.clone(), Vec::new());
    let forbidden = adapter_for(SourceId::OpenRouter)
        .unwrap()
        .fetch(&ctx_forbidden, win, None)
        .await
        .unwrap_err();
    assert_eq!(forbidden.kind, ErrorKind::Auth);
    assert_eq!(forbidden_hits.load(Ordering::SeqCst), 1);

    // 2. Delayed body-read timeout on attempt 1 retries and succeeds on attempt 2 (Astra #12).
    let body_attempts = Arc::new(AtomicUsize::new(0));
    let ba_c = body_attempts.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let sb_addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let ok_body = include_str!("fixtures/openrouter/activity.json");
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let a = ba_c.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 1024];
                let _ = sock.read(&mut buf).await;
                if a.fetch_add(1, Ordering::SeqCst) == 0 {
                    // Send headers immediately, then stall body past the 150ms client timeout.
                    let _ = sock
                        .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 50\r\n\r\n{")
                        .await;
                    tokio::time::sleep(Duration::from_millis(600)).await;
                } else {
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{ok_body}",
                        ok_body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                }
            });
        }
    });
    let sb_base = format!("http://{sb_addr}");
    let mut ep2 = ProviderEndpoints::offline_unconfigured();
    ep2.set_loopback_override(SourceId::OpenRouter, &sb_base)
        .unwrap();
    let short_http = build_offline_client(Duration::from_millis(150)).unwrap();
    let ctx2 = make_ctx(&short_http, &cfg, &ep2, cancel, Vec::new());
    let ok = adapter_for(SourceId::OpenRouter)
        .unwrap()
        .fetch(&ctx2, win, None)
        .await;
    assert!(ok.is_ok(), "body read timeout must retry and recover");
    assert_eq!(body_attempts.load(Ordering::SeqCst), 2);

    // 3. Shutdown cancellation interrupts a stalled request promptly (Astra #12, Fable #14).
    let stall_router = Router::new().route(
        "/api/v1/activity",
        get(|| async {
            tokio::time::sleep(Duration::from_secs(10)).await;
            "{}"
        }),
    );
    let stall_base = spawn_stub(stall_router).await;
    let mut ep3 = ProviderEndpoints::offline_unconfigured();
    ep3.set_loopback_override(SourceId::OpenRouter, &stall_base)
        .unwrap();
    let (cancel_tx, cancel_rx) = watch::channel(false);
    let ctx3 = make_ctx(&http, &cfg, &ep3, cancel_rx, Vec::new());
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(80)).await;
        let _ = cancel_tx.send(true);
    });
    let t0 = Instant::now();
    let cancelled_err = adapter_for(SourceId::OpenRouter)
        .unwrap()
        .fetch(&ctx3, win, None)
        .await
        .unwrap_err();
    assert!(cancelled_err.cancelled);
    assert!(
        t0.elapsed() < Duration::from_secs(2),
        "cancellation must interrupt stalled request promptly"
    );
}

#[tokio::test]
async fn smoke_probes_issue_exactly_one_request_per_enabled_source_and_fail_on_missing_holdings() {
    let dir = TempDir::new().unwrap();
    let cfg = build_all_sources_config(&dir, "smoke-secret");
    let http = build_offline_client(Duration::from_secs(5)).unwrap();
    let (_tx, cancel) = watch::channel(false);

    let counts = Arc::new(AtomicUsize::new(0));
    let c1 = counts.clone();
    let c2 = counts.clone();
    let c3 = counts.clone();
    let c4 = counts.clone();
    let c5 = counts.clone();
    let c6 = counts.clone();
    let c7 = counts.clone();
    let c8 = counts.clone();

    let router = Router::new()
        .route(
            "/repos/fixture/penatia/commits",
            get(move || {
                let c = c1.clone();
                async move {
                    c.fetch_add(1, Ordering::SeqCst);
                    "[]"
                }
            }),
        )
        .route(
            "/v1/organizations/cost_report",
            get(move || {
                let c = c2.clone();
                async move {
                    c.fetch_add(1, Ordering::SeqCst);
                    r#"{"data":[],"has_more":false}"#
                }
            }),
        )
        .route(
            "/v1/organization/costs",
            get(move || {
                let c = c3.clone();
                async move {
                    c.fetch_add(1, Ordering::SeqCst);
                    r#"{"data":[],"has_more":false}"#
                }
            }),
        )
        .route(
            "/api/v1/activity",
            get(move || {
                let c = c4.clone();
                async move {
                    c.fetch_add(1, Ordering::SeqCst);
                    r#"{"data":[]}"#
                }
            }),
        )
        .route(
            "/",
            post(move || {
                let c = c5.clone();
                async move {
                    c.fetch_add(1, Ordering::SeqCst);
                    r#"{"ResultsByTime":[{"TimePeriod":{"Start":"2026-12-27","End":"2026-12-28"}}]}"#
                }
            }),
        )
        .route(
            "/v1/{range}",
            get(move || {
                let c = c6.clone();
                async move {
                    c.fetch_add(1, Ordering::SeqCst);
                    include_str!("fixtures/fx/rates.json")
                }
            }),
        )
        .route(
            "/v8/finance/chart/{sym}",
            get(move |AxumPath(_s): AxumPath<String>| {
                let c = c7.clone();
                async move {
                    c.fetch_add(1, Ordering::SeqCst);
                    include_str!("fixtures/yahoo/d05_si.json")
                }
            }),
        )
        .route(
            "/api/v3/simple/price",
            get(move || {
                let c = c8.clone();
                async move {
                    c.fetch_add(1, Ordering::SeqCst);
                    include_str!("fixtures/coingecko/simple_price.json")
                }
            }),
        );

    let base = spawn_stub(router).await;
    let mut ep = ProviderEndpoints::offline_unconfigured();
    for src in [
        SourceId::Github,
        SourceId::Anthropic,
        SourceId::OpenAi,
        SourceId::OpenRouter,
        SourceId::Aws,
        SourceId::Fx,
        SourceId::Yahoo,
        SourceId::CoinGecko,
    ] {
        ep.set_loopback_override(src, &base).unwrap();
    }
    let now = parse_rfc3339("2026-12-28T01:05:00Z").unwrap();

    // Without allow_aws: exactly 7 requests (all enabled sources except AWS).
    let res = run_smoke_probes(&http, &cfg, &ep, now, false, &cancel)
        .await
        .unwrap();
    assert_eq!(res.len(), 7);
    assert_eq!(counts.load(Ordering::SeqCst), 7);

    // With allow_aws: exactly 8 requests (+1 for AWS).
    counts.store(0, Ordering::SeqCst);
    let res_aws = run_smoke_probes(&http, &cfg, &ep, now, true, &cancel)
        .await
        .unwrap();
    assert_eq!(res_aws.len(), 8);
    assert_eq!(counts.load(Ordering::SeqCst), 8);

    // Yahoo enabled with NO yahoo holding -> MUST fail (never silently pass with 0 HTTP!).
    let mut no_yahoo_holding = cfg.clone();
    no_yahoo_holding.holdings.clear();
    assert!(
        run_smoke_probes(&http, &no_yahoo_holding, &ep, now, false, &cancel)
            .await
            .is_err()
    );

    // Zero enabled sources -> MUST fail!
    let empty_cfg = InsightsConfig::parse_and_validate("").unwrap().0;
    assert!(
        run_smoke_probes(&http, &empty_cfg, &ep, now, false, &cancel)
            .await
            .is_err()
    );
}

#[test]
fn config_errors_never_echo_values_and_reject_secret_in_actor_or_duplicate_owner() {
    // 1. Wrong type with secret string: names offending key path, does NOT echo value! (Fable #8, R2-4)
    let bad_type = r#"
[github]
enabled = "ghp_DO_NOT_ECHO_THIS_VALUE_999"
"#;
    let err = InsightsConfig::parse_and_validate(bad_type).unwrap_err();
    assert!(!err.contains("ghp_DO_NOT_ECHO_THIS_VALUE_999"));
    assert!(
        err.contains("github.enabled"),
        "expected offending key path in error, got: {err}"
    );

    // 2. Unknown enum variant: names offending key path, does NOT echo value! (Fable #8, R2-4)
    let bad_enum = r#"
[[bill]]
id = "b"
name = "B"
starts_on = "2026-01-01"
amount = "10.00"
ccy = "USD"
interval = "secret_enum_value_777"
day_of_month = 5
"#;
    let err2 = InsightsConfig::parse_and_validate(bad_enum).unwrap_err();
    assert!(!err2.contains("secret_enum_value_777"));
    assert!(
        err2.contains("bill.interval"),
        "expected offending key path in error, got: {err2}"
    );

    // 2b. Ordinary human names containing prefixes ("ASIA Brokerage", "sk-learn cloud") MUST be accepted! (R2-2)
    let ordinary_names = r#"
[[account]]
id = "asia"
name = "ASIA Brokerage"
sort = 1

[[holding]]
id = "skl"
account_id = "asia"
name = "sk-learn cloud"
class = "equities"
ccy = "USD"
liquid = true
kind = "manual"
sort = 1
opened_on = "2026-01-01"
"#;
    assert!(
        InsightsConfig::parse_and_validate(ordinary_names).is_ok(),
        "ordinary account/holding names like 'ASIA Brokerage' and 'sk-learn cloud' must be accepted"
    );

    // 3. Token pasted in github.actor: rejected with key name only (Fable #8).
    let bad_actor = r#"
[github]
enabled = true
actor = "sk-ant-SECRET_IN_ACTOR_FIELD"
"#;
    let err3 = InsightsConfig::parse_and_validate(bad_actor).unwrap_err();
    assert!(err3.contains("github.actor"));
    assert!(!err3.contains("sk-ant-SECRET_IN_ACTOR_FIELD"));

    // 4. Duplicate [[github.owner]] rejected (Astra #4).
    let dup_owner = r#"
[github]
enabled = true
actor = "alice"

[[github.owner]]
login = "alice"
token_file = "/run/secrets/gh1"
repos = ["r1"]

[[github.owner]]
login = "alice"
token_file = "/run/secrets/gh2"
repos = ["r2"]
"#;
    assert!(InsightsConfig::parse_and_validate(dup_owner).is_err());

    // 5. Non-us-east-1 AWS region rejected (Astra #10, Fable #15).
    let bad_region = r#"
[aws]
enabled = true
credentials_file = "/run/secrets/aws"
region = "ap-southeast-1"
"#;
    assert!(InsightsConfig::parse_and_validate(bad_region).is_err());
}

/// A probe must read the answer, not just see an array: every malformed element fails it.
#[tokio::test]
async fn smoke_probes_reject_malformed_elements_of_every_provider() {
    let dir = TempDir::new().unwrap();
    let cfg = build_all_sources_config(&dir, "smoke-secret");
    let http = build_offline_client(Duration::from_secs(5)).unwrap();
    let (_tx, cancel) = watch::channel(false);
    let good = [
        ("/commits", "[]"),
        ("/cost_report", r#"{"data":[]}"#),
        ("/costs", r#"{"data":[]}"#),
        ("/activity", r#"{"data":[]}"#),
        (
            "/",
            r#"{"ResultsByTime":[{"TimePeriod":{"Start":"2026-12-27"}}]}"#,
        ),
        ("/v1/2", include_str!("fixtures/fx/rates.json")),
        ("/D05.SI", include_str!("fixtures/yahoo/d05_si.json")),
        (
            "/simple/price",
            include_str!("fixtures/coingecko/simple_price.json"),
        ),
    ];
    let probe = async |bad: Option<(&'static str, &'static str)>| {
        let router = Router::new().fallback(move |uri: axum::http::Uri| async move {
            let path = uri.path().to_owned();
            let matches = |key: &str| {
                path == key || (key != "/" && (path.ends_with(key) || path.starts_with(key)))
            };
            bad.into_iter()
                .chain(good)
                .find(|(key, _)| matches(key))
                .map_or("no such route", |(_, body)| body)
        });
        let base = spawn_stub(router).await;
        let mut ep = ProviderEndpoints::offline_unconfigured();
        for src in SourceId::ALL {
            if src != SourceId::Fixed {
                ep.set_loopback_override(src, &base).unwrap();
            }
        }
        let now = parse_rfc3339("2026-12-28T01:05:00Z").unwrap();
        run_smoke_probes(&http, &cfg, &ep, now, true, &cancel).await
    };
    assert_eq!(probe(None).await.unwrap().len(), 8);
    for bad in [
        ("/commits", "[null]"),
        ("/commits", r#"[{"sha":"a"}]"#),
        ("/cost_report", r#"{"data":[null]}"#),
        ("/costs", r#"{"data":[null]}"#),
        ("/activity", r#"{"data":[null]}"#),
        ("/", r#"{"ResultsByTime":[null]}"#),
        ("/", r#"{"ResultsByTime":[]}"#),
        ("/v1/2", r#"{"base":"USD","rates":{"2026-12-24":null}}"#),
        ("/D05.SI", r#"{"chart":{"result":[null]}}"#),
        ("/simple/price", r#"{"ethereum":null}"#),
    ] {
        let err = probe(Some(bad)).await.expect_err(&format!("{bad:?}"));
        assert_eq!(err.kind, ErrorKind::Parse, "{bad:?}");
    }
}

/// Ambiguous GitHub answers leave the day open instead of storing a zero.
#[tokio::test]
async fn github_ambiguous_answers_are_never_certified() {
    let dir = TempDir::new().unwrap();
    let cfg = build_all_sources_config(&dir, "secret-gh-ambiguous");
    let http = build_offline_client(Duration::from_secs(5)).unwrap();
    let (_tx, cancel) = watch::channel(false);
    let commit =
        r#"{"sha":"s1","commit":{"committer":{"date":"2026-12-26T10:00:00Z"}},"stats":{}}"#;
    let fetch = async |detail: &'static str, reviews: &'static str, runs: &'static str| {
        let router = Router::new()
            .route(
                "/repos/fixture/penatia/commits",
                get(move || async move { format!("[{commit}]") }),
            )
            .route(
                "/repos/fixture/penatia/commits/s1",
                get(move || async move { detail }),
            )
            .route(
                "/repos/fixture/penatia/pulls",
                get(|| async {
                    r#"[{"number":7,"node_id":"PR_7","state":"open","created_at":"2026-12-26T09:00:00Z"}]"#
                }),
            )
            .route(
                "/repos/fixture/penatia/pulls/7/reviews",
                get(move || async move { reviews }),
            )
            .route(
                "/repos/fixture/penatia/actions/runs",
                get(move || async move { runs }),
            );
        let base = spawn_stub(router).await;
        let mut ep = ProviderEndpoints::offline_unconfigured();
        ep.set_loopback_override(SourceId::Github, &base).unwrap();
        let ctx = make_ctx(&http, &cfg, &ep, cancel.clone(), Vec::new());
        let day = parse_date("2026-12-26").unwrap();
        adapter_for(SourceId::Github)
            .unwrap()
            .fetch(
                &ctx,
                FetchWindow {
                    from: day,
                    to: day,
                    now_utc: parse_rfc3339("2026-12-28T01:05:00Z").unwrap(),
                    local_offset_minutes: 480,
                    is_backfill: false,
                },
                None,
            )
            .await
    };
    let full = r#"{"sha":"s1","stats":{"additions":4,"deletions":0}}"#;
    let no_runs = r#"{"total_count":0,"workflow_runs":[]}"#;
    let stored = |batch: &penatia_insights_collector::types::FetchedBatch, metric: &str| {
        let (DayOutcome::Certified { observations, .. }
        | DayOutcome::Incomplete {
            certified_observations: observations,
            ..
        }) = &batch.days[0].1
        else {
            panic!("unexpected outcome");
        };
        observations.iter().any(|o| o.metric == metric)
    };

    assert!(!fetch(full, "[]", no_runs).await.unwrap().incomplete);

    // `stats: {}` in the list and in the detail: the commit counts, its lines do not.
    let batch = fetch(r#"{"sha":"s1","stats":{}}"#, "[]", no_runs)
        .await
        .unwrap();
    assert!(batch.incomplete);
    assert!(stored(&batch, "commits"));
    assert!(!stored(&batch, "additions") && !stored(&batch, "deletions"));

    // A submitted review without a date cannot be assigned to a day.
    let batch = fetch(full, r#"[{"id":1,"state":"APPROVED"}]"#, no_runs)
        .await
        .unwrap();
    assert!(batch.incomplete);

    // An empty object is not an empty list of runs.
    let err = fetch(full, "[]", "{}").await.unwrap_err();
    assert_eq!(err.kind, ErrorKind::Parse);
}

fn day_window(from: &str, to: &str) -> FetchWindow {
    FetchWindow {
        from: parse_date(from).unwrap(),
        to: parse_date(to).unwrap(),
        now_utc: parse_rfc3339("2026-12-28T01:05:00Z").unwrap(),
        local_offset_minutes: 480,
        is_backfill: false,
    }
}

/// Every documented spelling of a next-page link is followed, also on a short page (Astra R1.8).
#[tokio::test]
async fn github_follows_every_spelling_of_the_next_link() {
    let dir = TempDir::new().unwrap();
    let cfg = build_all_sources_config(&dir, "secret-gh-links");
    let http = build_offline_client(Duration::from_secs(5)).unwrap();
    let (_tx, cancel) = watch::channel(false);
    let foreign = "https://evil.example/commits?a=1,2;rel=x&page=2";
    let commits = async |links: Vec<String>| {
        let router = Router::new()
            .route(
                "/repos/fixture/penatia/commits",
                get(move |Query(q): Query<HashMap<String, String>>| {
                    let second = q["page"] == "2";
                    let headers: Vec<_> = links
                        .iter()
                        .filter(|_| !second)
                        .map(|link| ("Link", link.clone()))
                        .collect();
                    async move {
                        let sha = if second { "s2" } else { "s1" };
                        (
                            axum::response::AppendHeaders(headers),
                            format!(r#"[{{"sha":"{sha}","commit":{{"committer":{{"date":"2026-12-26T10:00:00Z"}}}},"stats":{{"additions":1,"deletions":0}}}}]"#),
                        )
                    }
                }),
            )
            .route("/repos/fixture/penatia/pulls", get(|| async { "[]" }))
            .route(
                "/repos/fixture/penatia/actions/runs",
                get(|| async { r#"{"total_count":0,"workflow_runs":[]}"# }),
            );
        let base = spawn_stub(router).await;
        let mut ep = ProviderEndpoints::offline_unconfigured();
        ep.set_loopback_override(SourceId::Github, &base).unwrap();
        let ctx = make_ctx(&http, &cfg, &ep, cancel.clone(), Vec::new());
        let batch = adapter_for(SourceId::Github)
            .unwrap()
            .fetch(&ctx, day_window("2026-12-26", "2026-12-26"), None)
            .await
            .unwrap();
        let DayOutcome::Certified { observations, .. } = &batch.days[0].1 else {
            panic!("unexpected outcome");
        };
        let row = observations.iter().find(|o| o.metric == "commits");
        row.unwrap().value.clone()
    };
    for links in [
        vec![format!("<{foreign}>; rel=next")],
        vec![
            format!("<{foreign}>; rel=\"last\""),
            format!("<{foreign}>; rel=\"next\""),
        ],
        vec![format!("<{foreign}>; rel='next'")],
        vec![format!(
            "<{foreign}>;title=\"a, b; rel=prev\" ; REL = \"last Next\""
        )],
    ] {
        assert_eq!(commits(links.clone()).await, "2", "{links:?}");
    }
    // Words that only contain `next`, and `next` outside the relation, are no next page.
    for links in [
        vec![format!("<{foreign}>; rel=\"nextish\"; title=\"next\"")],
        vec![format!("<{foreign}>; title=\"rel=next\"; rel=prev")],
        vec!["<https://evil.example/?rel=next>; rel=first".to_owned()],
    ] {
        assert_eq!(commits(links.clone()).await, "1", "{links:?}");
    }
}

/// Pages that overlap repeat one run and hide another: the total is compared with the distinct
/// runs, and smaller ranges recover the hidden one (Astra, new 1).
#[tokio::test]
async fn github_counts_distinct_runs_across_pages() {
    let dir = TempDir::new().unwrap();
    let cfg = build_all_sources_config(&dir, "secret-gh-overlap");
    let http = build_offline_client(Duration::from_secs(5)).unwrap();
    let (_tx, cancel) = watch::channel(false);
    let run = |id: u64| json!({"id":id,"run_number":id,"name":"ci","conclusion":"success","updated_at":"2026-12-26T12:00:00Z"});
    let router = Router::new()
        .route("/repos/fixture/penatia/commits", get(|| async { "[]" }))
        .route("/repos/fixture/penatia/pulls", get(|| async { "[]" }))
        .route(
            "/repos/fixture/penatia/actions/runs",
            get(move |Query(q): Query<HashMap<String, String>>| {
                let created = q["created"].clone();
                let second = q["page"] == "2";
                async move {
                    let (from, to) = created.split_once("..").unwrap();
                    if from == "2026-12-26" && to == "2026-12-26" {
                        let runs = [run(1), run(2), run(3)];
                        return (
                            axum::response::AppendHeaders(vec![]),
                            json!({"total_count":3,"workflow_runs":runs}).to_string(),
                        );
                    }
                    if from > "2026-12-26" || to < "2026-12-26" {
                        return (
                            axum::response::AppendHeaders(vec![]),
                            json!({"total_count":0,"workflow_runs":[]}).to_string(),
                        );
                    }
                    // Four entries for three runs, but run 3 is not among them.
                    let runs = [run(1), run(2)];
                    let link = if second {
                        vec![]
                    } else {
                        vec![("Link", "<https://x>; rel=\"next\"")]
                    };
                    (
                        axum::response::AppendHeaders(link),
                        json!({"total_count":3,"workflow_runs":runs}).to_string(),
                    )
                }
            }),
        );
    let base = spawn_stub(router).await;
    let mut ep = ProviderEndpoints::offline_unconfigured();
    ep.set_loopback_override(SourceId::Github, &base).unwrap();
    let ctx = make_ctx(&http, &cfg, &ep, cancel.clone(), Vec::new());
    let batch = adapter_for(SourceId::Github)
        .unwrap()
        .fetch(&ctx, day_window("2026-12-25", "2026-12-27"), None)
        .await
        .unwrap();
    assert!(!batch.incomplete);
    let DayOutcome::Certified { events, .. } = &batch.days[1].1 else {
        panic!("unexpected outcome");
    };
    assert_eq!(events.len(), 3, "{events:?}");
}

/// Run lists that did not change are not sent again, and a run that was started again after it had
/// finished is still seen (Fable R3-4).
#[tokio::test]
async fn github_run_lists_are_revalidated_not_downloaded_again() {
    let dir = TempDir::new().unwrap();
    let cfg = build_all_sources_config(&dir, "secret-gh-etag");
    let http = build_offline_client(Duration::from_secs(5)).unwrap();
    let (_tx, cancel) = watch::channel(false);
    let full = Arc::new(Mutex::new(Vec::<String>::new()));
    let version = Arc::new(AtomicUsize::new(1));
    let (f, v) = (full.clone(), version.clone());
    let router = Router::new()
        .route("/repos/fixture/penatia/commits", get(|| async { "[]" }))
        .route("/repos/fixture/penatia/pulls", get(|| async { "[]" }))
        .route(
            "/repos/fixture/penatia/actions/runs",
            get(move |headers: HeaderMap, Query(q): Query<HashMap<String, String>>| {
                let version = v.load(Ordering::SeqCst);
                let created = q["created"].clone();
                let old = created.as_str() < "2026-12-25" && created.contains("2026-12-01") || created.starts_with("2026-11");
                let etag = if old { format!("W/\"old-{version}\"") } else { "W/\"new\"".to_owned() };
                let known = headers.get("if-none-match").is_some_and(|h| h.to_str().unwrap() == etag);
                if !known {
                    f.lock().unwrap().push(created);
                }
                async move {
                    if known {
                        return (StatusCode::NOT_MODIFIED, [("ETag", etag)], String::new());
                    }
                    // Created on 1 December; the second version finished again on 27 December.
                    let finished = if version == 1 { "2026-12-01T03:00:00Z" } else { "2026-12-27T03:00:00Z" };
                    let runs = if old {
                        vec![json!({"id":5,"run_number":5,"name":"ci","conclusion":"success","updated_at":finished})]
                    } else {
                        vec![]
                    };
                    (StatusCode::OK, [("ETag", etag)], json!({"total_count":runs.len(),"workflow_runs":runs}).to_string())
                }
            }),
        );
    let base = spawn_stub(router).await;
    let mut ep = ProviderEndpoints::offline_unconfigured();
    ep.set_loopback_override(SourceId::Github, &base).unwrap();
    let ctx = make_ctx(&http, &cfg, &ep, cancel.clone(), Vec::new());
    let events = async || {
        let batch = adapter_for(SourceId::Github)
            .unwrap()
            .fetch(&ctx, day_window("2026-12-26", "2026-12-27"), None)
            .await
            .unwrap();
        assert!(!batch.incomplete);
        let DayOutcome::Certified { events, .. } = &batch.days[1].1 else {
            panic!("unexpected outcome");
        };
        events.len()
    };
    assert_eq!(events().await, 0);
    let first = full.lock().unwrap().len();
    assert_eq!(events().await, 0);
    assert_eq!(
        full.lock().unwrap().len(),
        first,
        "nothing changed: no list is sent again"
    );
    version.store(2, Ordering::SeqCst);
    assert_eq!(
        events().await,
        1,
        "the run that finished again belongs to 27 December"
    );
    assert_eq!(
        full.lock().unwrap().len(),
        first + 1,
        "only the changed list"
    );
}

/// A usage result without one of its documented totals leaves the day open, inside Anthropic's
/// settling time too. An empty list is a verified zero (Astra R1.3).
#[test]
fn usage_results_without_totals_are_never_certified() {
    use penatia_insights_collector::adapters::{
        anthropic::build_anthropic_batch, openai::build_openai_batch,
    };
    let day = "2026-12-27";
    let cost =
        json!({"data":[{"starting_at":"2026-12-27T00:00:00Z","results":[{"amount":"150"}]}]})
            .to_string();
    let usage = |results: &str| {
        format!(r#"{{"data":[{{"starting_at":"2026-12-27T00:00:00Z","results":{results}}}]}}"#)
    };
    let whole = r#"{"model":"m","uncached_input_tokens":1,"cache_read_input_tokens":2,"output_tokens":3,"cache_creation":{"ephemeral_5m_input_tokens":4,"ephemeral_1h_input_tokens":5}}"#;
    // Two days later the day is settled; one hour later it is not.
    for now in ["2026-12-29T12:00:00Z", "2026-12-28T01:00:00Z"] {
        let window = FetchWindow {
            now_utc: parse_rfc3339(now).unwrap(),
            ..day_window(day, day)
        };
        let build = |results: &str| {
            build_anthropic_batch(std::slice::from_ref(&cost), &[usage(results)], window, &[])
                .unwrap()
        };
        assert!(!build("[]").incomplete);
        assert!(!build(&format!("[{whole}]")).incomplete);
        for bad in [
            "{}",
            r#"{"model":"m"}"#,
            r#"{"model":"m","uncached_input_tokens":1,"cache_read_input_tokens":2,"cache_creation":{}}"#,
            r#"{"model":"m","uncached_input_tokens":1,"output_tokens":3,"cache_creation":{}}"#,
            r#"{"model":"m","cache_read_input_tokens":2,"output_tokens":3,"cache_creation":{}}"#,
            r#"{"model":"m","uncached_input_tokens":1,"cache_read_input_tokens":2,"output_tokens":null,"cache_creation":{}}"#,
            r#"{"model":"m","uncached_input_tokens":1,"cache_read_input_tokens":2,"output_tokens":3}"#,
        ] {
            let batch = build(&format!("[{whole},{bad}]"));
            assert!(batch.incomplete, "{now} {bad}");
            let DayOutcome::Incomplete {
                certified_observations: rows,
                ..
            } = &batch.days[0].1
            else {
                panic!("{bad} must leave the day open");
            };
            assert!(rows.iter().all(|o| o.metric == "cost"), "{bad}: {rows:?}");
        }
    }

    let start = parse_rfc3339("2026-12-27T00:00:00Z")
        .unwrap()
        .unix_timestamp();
    let page =
        |results: &str| format!(r#"{{"data":[{{"start_time":{start},"results":{results}}}]}}"#);
    let cost = page(r#"[{"amount":{"value":1.5,"currency":"usd"}}]"#);
    let build = |completions: &str, embeddings: &str| {
        build_openai_batch(
            std::slice::from_ref(&cost),
            &[page(completions)],
            &[page(embeddings)],
            day_window(day, day),
            &[],
        )
        .unwrap()
    };
    // Embeddings have no output tokens.
    let embedded = r#"[{"model":"e","input_tokens":7}]"#;
    assert!(!build("[]", "[]").incomplete);
    assert!(
        !build(
            r#"[{"model":"m","input_tokens":1,"output_tokens":2}]"#,
            embedded
        )
        .incomplete
    );
    for bad in [
        r#"[{}]"#,
        r#"[{"model":"m","input_cached_tokens":20}]"#,
        r#"[{"model":"m","input_tokens":1}]"#,
        r#"[{"model":"m","output_tokens":1}]"#,
    ] {
        let batch = build(bad, embedded);
        assert!(batch.incomplete, "{bad}");
        let DayOutcome::Incomplete {
            certified_observations: rows,
            ..
        } = &batch.days[0].1
        else {
            panic!("{bad} must leave the day open");
        };
        assert!(rows.iter().all(|o| o.entity != "m"), "{bad}: {rows:?}");
        assert!(rows.iter().any(|o| o.entity == "e" && o.value == "7"));
    }
    assert!(build("[]", r#"[{"model":"e"}]"#).incomplete);
}
