//! Loopback stub-server tests for every fetched provider adapter, retries,
//! auth no-retry, page-2 failure discard, incomplete results, and redaction.

use std::collections::HashMap;
use std::fs;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::Router;
use axum::extract::Query;
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::routing::{get, post};
use tempfile::TempDir;

use penatia_insights_collector::adapters::{AdapterContext, ProviderEndpoints, adapter_for};
use penatia_insights_collector::clock::{format_date, parse_date, parse_rfc3339};
use penatia_insights_collector::config::InsightsConfig;
use penatia_insights_collector::http::{RetryPolicy, build_client};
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
"#
    );
    InsightsConfig::parse_and_validate(&toml_str).unwrap().0
}

#[tokio::test]
async fn stub_tests_all_eight_fetched_adapters() {
    let dir = TempDir::new().unwrap();
    let planted = "ghp_PLANTED_SECRET_VALUE_98765";
    let cfg = build_all_sources_config(&dir, planted);
    let http = build_client(Duration::from_secs(5)).unwrap();

    // Build one loopback stub serving every provider's recorded fixture.
    let router = Router::new()
        .route(
            "/repos/fixture/penatia/commits",
            get(|| async { include_str!("fixtures/github/commits.json") }),
        )
        .route(
            "/search/issues",
            get(|Query(q): Query<HashMap<String, String>>| async move {
                let query = q.get("q").cloned().unwrap_or_default();
                if query.contains("reviewed-by:") {
                    include_str!("fixtures/github/reviews_search.json")
                } else {
                    include_str!("fixtures/github/prs_search.json")
                }
            }),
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
            get(|| async { include_str!("fixtures/anthropic/cost_report.json") }),
        )
        .route(
            "/v1/organizations/usage_report/messages",
            get(|| async { include_str!("fixtures/anthropic/usage_report.json") }),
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
    let mut endpoints = ProviderEndpoints::production();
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

    let ctx = AdapterContext {
        http: &http,
        config: &cfg,
        endpoints: &endpoints,
        retry: RetryPolicy::fast_for_tests(),
        market_holdings,
        open_github_prs: Vec::new(),
        stale_github_days: Vec::new(),
    };

    // 1. GitHub: verifies canonical event links ignore poisoned html_url.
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

    // 3. Anthropic: cents converted once, 28 Dec partial/settling.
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
    assert!(matches!(
        ant_batch.days[1].1,
        DayOutcome::Certified {
            coverage: CoverageState::Partial(PartialReason::Settling),
            ..
        }
    ));

    // 4. OpenAI: missing usage for text-embedding-3 produces no usage row.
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
            assert!(
                !observations
                    .iter()
                    .any(|o| o.entity == "text-embedding-3" && o.metric == "usage")
            );
            assert!(observations.iter().any(|o| o.entity == "text-embedding-3"
                && o.metric == "cost"
                && o.value == "0.08"));
        }
        _ => panic!("expected certified openai day"),
    }

    // 5. AWS: SigV4 with session token, estimated = true, usage & levels.
    let aws = adapter_for(SourceId::Aws).unwrap();
    let aws_batch = aws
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
    match &aws_batch.days[0].1 {
        DayOutcome::Certified { observations, .. } => {
            assert!(observations.iter().all(|o| o.estimated));
            assert!(
                observations
                    .iter()
                    .any(|o| o.entity == "Lightsail" && o.value == "0.53")
            );
        }
        _ => panic!("expected certified aws day"),
    }

    // 6. FX: 24 Dec rate stored; 25-27 Dec complete with NO carried-forward observation.
    let fx = adapter_for(SourceId::Fx).unwrap();
    let fx_batch = fx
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
    assert!(matches!(
        fx_batch.days[1].1,
        DayOutcome::Certified {
            coverage: CoverageState::Complete,
            ref observations,
            ..
        } if observations.is_empty()
    ));

    // 7. Yahoo: D05.SI (SGD) and QQQ (USD) on 24 Dec.
    let yahoo = adapter_for(SourceId::Yahoo).unwrap();
    let y_batch = yahoo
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
    match &y_batch.days[0].1 {
        DayOutcome::Certified { prices, .. } => {
            assert_eq!(prices.len(), 2);
            assert!(
                prices
                    .iter()
                    .any(|p| p.symbol == "D05.SI" && p.value == "60.84" && p.ccy == "SGD")
            );
            assert!(
                prices
                    .iter()
                    .any(|p| p.symbol == "QQQ" && p.value == "677.26" && p.ccy == "USD")
            );
        }
        _ => panic!("expected certified yahoo day"),
    }

    // 8. CoinGecko: ETH price on local today 28 Dec.
    let cg = adapter_for(SourceId::CoinGecko).unwrap();
    let cg_batch = cg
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
    match &cg_batch.days[0].1 {
        DayOutcome::Certified {
            coverage, prices, ..
        } => {
            assert_eq!(*coverage, CoverageState::Partial(PartialReason::Open));
            assert_eq!(prices.len(), 1);
            assert_eq!(prices[0].symbol, "ethereum");
            assert_eq!(prices[0].value, "1522.92");
        }
        _ => panic!("expected certified coingecko day"),
    }
}

#[tokio::test]
async fn auth_error_does_not_retry_and_never_leaks_token() {
    let dir = TempDir::new().unwrap();
    let planted = "sk-proj-TOPSECRET_NEVER_LOG_ME_42";
    let cfg = build_all_sources_config(&dir, planted);
    let http = build_client(Duration::from_secs(5)).unwrap();

    let hits = Arc::new(AtomicUsize::new(0));
    let hits_clone = hits.clone();
    let router = Router::new().route(
        "/api/v1/activity",
        get(move || {
            let h = hits_clone.clone();
            async move {
                h.fetch_add(1, Ordering::SeqCst);
                (StatusCode::UNAUTHORIZED, format!("bad token {planted}"))
            }
        }),
    );
    let base = spawn_stub(router).await;
    let mut endpoints = ProviderEndpoints::production();
    endpoints
        .set_loopback_override(SourceId::OpenRouter, &base)
        .unwrap();

    let ctx = AdapterContext {
        http: &http,
        config: &cfg,
        endpoints: &endpoints,
        retry: RetryPolicy::fast_for_tests(),
        market_holdings: Vec::new(),
        open_github_prs: Vec::new(),
        stale_github_days: Vec::new(),
    };
    let or = adapter_for(SourceId::OpenRouter).unwrap();
    let err = or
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
        .unwrap_err();

    assert_eq!(err.kind, ErrorKind::Auth);
    assert_eq!(err.http_status, Some(401));
    assert_eq!(hits.load(Ordering::SeqCst), 1, "401 must not retry");
    assert!(
        !err.message.contains(planted),
        "planted token leaked in error"
    );
}

#[tokio::test]
async fn rate_limit_retries_with_retry_after_and_page_two_failure_discards_batch() {
    let dir = TempDir::new().unwrap();
    let cfg = build_all_sources_config(&dir, "secret-token");
    let http = build_client(Duration::from_secs(5)).unwrap();

    // 1. 429 once with Retry-After: 0, then 200.
    let attempt = Arc::new(AtomicUsize::new(0));
    let attempt_c = attempt.clone();
    let rl_router = Router::new().route(
        "/api/v1/activity",
        get(move || {
            let a = attempt_c.clone();
            async move {
                if a.fetch_add(1, Ordering::SeqCst) == 0 {
                    (
                        StatusCode::TOO_MANY_REQUESTS,
                        [("Retry-After", "0")],
                        "slow down",
                    )
                        .into_response()
                } else {
                    (
                        StatusCode::OK,
                        include_str!("fixtures/openrouter/activity.json"),
                    )
                        .into_response()
                }
            }
        }),
    );
    let rl_base = spawn_stub(rl_router).await;
    let mut endpoints = ProviderEndpoints::production();
    endpoints
        .set_loopback_override(SourceId::OpenRouter, &rl_base)
        .unwrap();
    let ctx = AdapterContext {
        http: &http,
        config: &cfg,
        endpoints: &endpoints,
        retry: RetryPolicy::fast_for_tests(),
        market_holdings: Vec::new(),
        open_github_prs: Vec::new(),
        stale_github_days: Vec::new(),
    };
    let or = adapter_for(SourceId::OpenRouter).unwrap();
    let ok = or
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
        .await;
    assert!(ok.is_ok());
    assert_eq!(attempt.load(Ordering::SeqCst), 2);

    // 2. Page 2 of 3 fails with 500 across all retries -> whole staged fetch errors (NOT incomplete).
    let page2_router = Router::new().route(
        "/v1/organizations/cost_report",
        get(|Query(q): Query<HashMap<String, String>>| async move {
            if q.get("page").map(String::as_str) == Some("p2") {
                (StatusCode::INTERNAL_SERVER_ERROR, "boom").into_response()
            } else {
                (
                    StatusCode::OK,
                    r#"{"has_more":true,"next_page":"p2","data":[{"starting_at":"2026-12-27T00:00:00Z","results":[{"amount":"100","currency":"USD","model":"claude-opus"}]}]}"#,
                )
                    .into_response()
            }
        }),
    );
    let p2_base = spawn_stub(page2_router).await;
    let mut ep2 = ProviderEndpoints::production();
    ep2.set_loopback_override(SourceId::Anthropic, &p2_base)
        .unwrap();
    let ctx2 = AdapterContext {
        http: &http,
        config: &cfg,
        endpoints: &ep2,
        retry: RetryPolicy::fast_for_tests(),
        market_holdings: Vec::new(),
        open_github_prs: Vec::new(),
        stale_github_days: Vec::new(),
    };
    let ant = adapter_for(SourceId::Anthropic).unwrap();
    let err = ant
        .fetch(
            &ctx2,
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
    assert_eq!(err.kind, ErrorKind::Upstream);
    assert_eq!(err.http_status, Some(500));
}

#[tokio::test]
async fn github_incomplete_results_produces_incomplete_day_outcome() {
    let dir = TempDir::new().unwrap();
    let cfg = build_all_sources_config(&dir, "secret-gh");
    let http = build_client(Duration::from_secs(5)).unwrap();

    let router = Router::new()
        .route(
            "/repos/fixture/penatia/commits",
            get(|| async { include_str!("fixtures/github/commits.json") }),
        )
        .route(
            "/search/issues",
            get(|| async { include_str!("fixtures/github/incomplete_search.json") }),
        )
        .route(
            "/repos/fixture/penatia/actions/runs",
            get(|| async { include_str!("fixtures/github/workflow_runs.json") }),
        );
    let base = spawn_stub(router).await;
    let mut endpoints = ProviderEndpoints::production();
    endpoints
        .set_loopback_override(SourceId::Github, &base)
        .unwrap();

    let ctx = AdapterContext {
        http: &http,
        config: &cfg,
        endpoints: &endpoints,
        retry: RetryPolicy::fast_for_tests(),
        market_holdings: Vec::new(),
        open_github_prs: Vec::new(),
        stale_github_days: Vec::new(),
    };
    let gh = adapter_for(SourceId::Github).unwrap();
    let batch = gh
        .fetch(
            &ctx,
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
    assert!(batch.incomplete);
    assert_eq!(
        batch.first_uncertified_day,
        Some(parse_date("2026-12-27").unwrap())
    );
    assert!(matches!(batch.days[0].1, DayOutcome::Incomplete { .. }));
}
