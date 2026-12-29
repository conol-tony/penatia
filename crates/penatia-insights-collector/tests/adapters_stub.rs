//! Loopback stub-server tests for all fetched provider adapters, security/redaction,
//! redirects, offline guards, GitHub reviews & CI, pagination/certification, Retry-After,
//! body timeouts, cancellation, smoke probes, and config validation.

mod common {
    pub mod fixture_gen;
}

use std::collections::HashMap;
use std::fs;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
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
        open_prior_days: Vec::new(),
        github_repo_filter: None,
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

    // 3. Anthropic: cents converted once, nested cache_creation tokens summed, data_as_of = ending_at.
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
        Some(parse_rfc3339("2026-12-28T00:00:00Z").unwrap())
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
    assert!(matches!(
        ant_batch.days[1].1,
        DayOutcome::Certified {
            coverage: CoverageState::Partial(PartialReason::Settling),
            ..
        }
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
    let rl_router = Router::new().route(
        "/repos/fixture/{repo}/commits",
        get(|| async {
            (
                StatusCode::FORBIDDEN,
                [
                    ("x-ratelimit-remaining", "0"),
                    ("x-ratelimit-reset", "1900000000"),
                ],
                "API rate limit exceeded",
            )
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
            "/api/v3/simple/price",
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
    // - 26 Dec has NO CI runs -> certified complete with 0 CI events.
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
            get(|Query(q): Query<HashMap<String, String>>| async move {
                // Verify 2-day lookback before window.from (2026-12-26 -> 2026-12-24).
                assert!(
                    q.get("created").is_some_and(|c| c.starts_with("2026-12-24..")),
                    "actions/runs must query with 2-day lookback for overnight runs"
                );
                serde_json::to_string(&json!({
                    "total_count": 1,
                    "incomplete_results": false,
                    "workflow_runs": [{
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
            }),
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
        DayOutcome::Certified { observations, .. } => {
            assert!(
                observations
                    .iter()
                    .any(|o| o.metric == "reviews" && o.value == "0")
            );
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

    // Scenario B: Capped commits (100 items, no Link: rel="next") + valid reviews:
    // Commits/stats are NOT certified (never published as 100!), while verified reviews ARE kept!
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
    let cap_router = Router::new()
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
            get(|| async { r#"{"total_count":0,"incomplete_results":false,"workflow_runs":[]}"# }),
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
                    r#"{"ResultsByTime":[]}"#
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
    // 1. Wrong type with secret string: value must NOT be echoed! (Fable #8)
    let bad_type = r#"
[github]
enabled = "ghp_DO_NOT_ECHO_THIS_VALUE_999"
"#;
    let err = InsightsConfig::parse_and_validate(bad_type).unwrap_err();
    assert!(!err.contains("ghp_DO_NOT_ECHO_THIS_VALUE_999"));

    // 2. Unknown enum variant: offending value must NOT be echoed! (Fable #8)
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
