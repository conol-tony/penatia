//! Test-only offline runner (`examples/testbed.rs`, Contract §6.2 step 8, §8.2).
//!
//! Runs the same runner and adapters as the production binary against local
//! loopback stub HTTP servers with zero jitter and fixed clocks (`--at` and
//! `--evaluate-at`).
//! - Starts from `ProviderEndpoints::offline_unconfigured()` (`loopback_only: true`).
//! - Requires an explicit loopback override for the selected fetched source BEFORE
//!   opening configuration/secret files or connecting to PostgreSQL (Astra #2).
//! - Never follows redirects and never overrides canonical event links.
//!
//! This example is NEVER built into the production container image.

use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use clap::{Args, Parser, Subcommand};
use tokio::sync::watch;

use penatia_insights_collector::adapters::ProviderEndpoints;
use penatia_insights_collector::clock::{
    FixedClock, date_range_inclusive, format_rfc3339, parse_date, parse_rfc3339, start_of_utc_day,
};
use penatia_insights_collector::config::InsightsConfig;
use penatia_insights_collector::http::{RetryPolicy, build_offline_client};
use penatia_insights_collector::runner::{
    RunOutcome, RunnerOptions, compute_next_slot, run_backfill, run_once,
};
use penatia_insights_collector::store::{
    CollectorStore, ConfigStore, StartupOptions, resolve_database_url,
};
use penatia_insights_collector::types::SourceId;

const COLLECTOR_DB_URL_ENV: &str = "PENATIA_INSIGHTS_DATABASE_URL";
const COLLECTOR_DB_URL_FILE_ENV: &str = "PENATIA_INSIGHTS_DATABASE_URL_FILE";
const CONFIG_DB_URL_ENV: &str = "PENATIA_INSIGHTS_CONFIG_DATABASE_URL";
const CONFIG_DB_URL_FILE_ENV: &str = "PENATIA_INSIGHTS_CONFIG_DATABASE_URL_FILE";

#[derive(Debug, Parser)]
#[command(
    name = "testbed",
    about = "Offline test-only runner for penatia-insights-collector (loopback stubs + pinned clocks)."
)]
struct TestbedCli {
    #[command(subcommand)]
    command: TestbedCommand,
}

#[derive(Debug, Args, Default)]
struct LoopbackOverrides {
    #[arg(long)]
    github_url: Option<String>,
    #[arg(long)]
    anthropic_url: Option<String>,
    #[arg(long)]
    openai_url: Option<String>,
    #[arg(long)]
    openrouter_url: Option<String>,
    #[arg(long)]
    aws_url: Option<String>,
    #[arg(long)]
    fx_url: Option<String>,
    #[arg(long)]
    yahoo_url: Option<String>,
    #[arg(long)]
    coingecko_url: Option<String>,
}

impl LoopbackOverrides {
    /// Build an offline loopback-only endpoint map. Any omitted source stays `None`
    /// so offline runs can NEVER fall back to real production endpoints.
    fn build_offline_endpoints(&self, required: SourceId) -> Result<ProviderEndpoints, String> {
        let mut ep = ProviderEndpoints::offline_unconfigured();
        let pairs = [
            (SourceId::Github, &self.github_url),
            (SourceId::Anthropic, &self.anthropic_url),
            (SourceId::OpenAi, &self.openai_url),
            (SourceId::OpenRouter, &self.openrouter_url),
            (SourceId::Aws, &self.aws_url),
            (SourceId::Fx, &self.fx_url),
            (SourceId::Yahoo, &self.yahoo_url),
            (SourceId::CoinGecko, &self.coingecko_url),
        ];
        for (id, opt) in pairs {
            if let Some(url) = opt.as_deref() {
                ep.set_loopback_override(id, url)?;
            }
        }
        if required != SourceId::Fixed && !ep.has_endpoint(required) {
            return Err(format!(
                "missing required loopback override --{}-url for offline source '{}'",
                required.as_str(),
                required.as_str()
            ));
        }
        Ok(ep)
    }
}

#[derive(Debug, Subcommand)]
enum TestbedCommand {
    /// Pinned configuration sync under role `insights_config`.
    SyncConfig {
        #[arg(long)]
        config: PathBuf,
        /// Fixed RFC 3339 UTC timestamp (e.g. 2025-12-01T00:00:00Z).
        #[arg(long)]
        at: String,
    },
    /// Replay one source's slot at `--at`, validating and reporting evaluation clock `--evaluate-at`.
    Collect {
        #[arg(long)]
        config: PathBuf,
        #[arg(long)]
        source: String,
        /// Slot instant (RFC 3339) used for fetch, posting, coverage basis, and stored timestamps.
        #[arg(long)]
        at: String,
        /// Final evaluation clock T (RFC 3339; must be >= --at).
        #[arg(long)]
        evaluate_at: Option<String>,
        #[command(flatten)]
        overrides: LoopbackOverrides,
    },
    /// Replay daily UTC-midnight fixed bill posting over `[from, to]` inclusive (§8.2).
    ReplayFixed {
        #[arg(long)]
        from: String,
        #[arg(long)]
        to: String,
    },
    /// Run a chunked backfill at a pinned clock against loopback stubs.
    Backfill {
        #[arg(long)]
        config: PathBuf,
        #[arg(long)]
        source: String,
        #[arg(long)]
        from: String,
        #[arg(long)]
        to: String,
        #[arg(long)]
        at: String,
        #[command(flatten)]
        overrides: LoopbackOverrides,
    },
}

fn testbed_runner_options() -> RunnerOptions {
    RunnerOptions {
        max_jitter_s: 0,
        poll_interval: Duration::from_secs(60),
        retry: RetryPolicy::fast_for_tests(),
        backfill_yield: Duration::ZERO,
    }
}

fn testbed_startup_options() -> StartupOptions {
    StartupOptions {
        max_attempts: 5,
        retry_delay: Duration::from_millis(200),
        connect_timeout: Duration::from_secs(5),
    }
}

async fn run(cli: TestbedCli) -> Result<(), String> {
    let (_tx, cancel) = watch::channel(false);

    match cli.command {
        TestbedCommand::SyncConfig { config, at } => {
            let at_utc = parse_rfc3339(&at)?;
            let (cfg, _warnings) = InsightsConfig::load_file(&config)?;
            let db_url =
                resolve_database_url(CONFIG_DB_URL_ENV, CONFIG_DB_URL_FILE_ENV, "insights_config")
                    .map_err(|e| e.to_string())?;
            let mut store = ConfigStore::connect(&db_url, testbed_startup_options())
                .await
                .map_err(|e| e.to_string())?;
            store
                .sync_config(&cfg, at_utc)
                .await
                .map_err(|e| e.to_string())?;
            Ok(())
        }
        TestbedCommand::Collect {
            config,
            source,
            at,
            evaluate_at,
            overrides,
        } => {
            let at_utc = parse_rfc3339(&at)?;
            let eval_utc = match evaluate_at.as_deref() {
                Some(eval_str) => {
                    let parsed = parse_rfc3339(eval_str)?;
                    if parsed < at_utc {
                        return Err("--evaluate-at must be on or after --at".to_owned());
                    }
                    Some(parsed)
                }
                None => None,
            };
            let source_id = SourceId::parse(&source)?;
            // Validate required loopback override BEFORE opening config/secret files or DB!
            let endpoints = overrides.build_offline_endpoints(source_id)?;
            let (cfg, _warnings) = InsightsConfig::load_file(&config)?;
            let db_url = resolve_database_url(
                COLLECTOR_DB_URL_ENV,
                COLLECTOR_DB_URL_FILE_ENV,
                "insights_collector",
            )
            .map_err(|e| e.to_string())?;
            let mut store = CollectorStore::connect(&db_url, testbed_startup_options())
                .await
                .map_err(|e| e.to_string())?;
            let http = build_offline_client(Duration::from_secs(10))
                .map_err(|e| format!("failed to build HTTP client: {e}"))?;
            let clock = FixedClock(at_utc);
            let outcome = run_once(
                &mut store,
                &http,
                &cfg,
                &endpoints,
                &clock,
                testbed_runner_options(),
                source_id,
                &cancel,
            )
            .await
            .map_err(|e| e.to_string())?;
            if matches!(outcome, RunOutcome::Failed) {
                return Err(format!("testbed collect failed for source '{source}'"));
            }
            if let Some(eval_t) = eval_utc {
                let row = store
                    .load_source(source_id)
                    .await
                    .map_err(|e| e.to_string())?;
                let age_s = row.last_success_at.map(|s| (eval_t - s).whole_seconds());
                println!(
                    "source={} at={} evaluate_at={} outcome={:?} age_s={:?}",
                    source_id.as_str(),
                    format_rfc3339(at_utc),
                    format_rfc3339(eval_t),
                    outcome,
                    age_s
                );
            }
            Ok(())
        }
        TestbedCommand::ReplayFixed { from, to } => {
            let from_day = parse_date(&from)?;
            let to_day = parse_date(&to)?;
            if from_day > to_day {
                return Err("--from must be on or before --to".to_owned());
            }
            let db_url = resolve_database_url(
                COLLECTOR_DB_URL_ENV,
                COLLECTOR_DB_URL_FILE_ENV,
                "insights_collector",
            )
            .map_err(|e| e.to_string())?;
            let mut store = CollectorStore::connect(&db_url, testbed_startup_options())
                .await
                .map_err(|e| e.to_string())?;
            let offset = store
                .load_local_utc_offset_minutes()
                .await
                .map_err(|e| e.to_string())?;
            for day in date_range_inclusive(from_day, to_day) {
                let midnight = start_of_utc_day(day);
                let next_slot = compute_next_slot(SourceId::Fixed, midnight, offset, 0);
                store
                    .post_fixed_bills(midnight, next_slot, None)
                    .await
                    .map_err(|e| e.to_string())?;
            }
            Ok(())
        }
        TestbedCommand::Backfill {
            config,
            source,
            from,
            to,
            at,
            overrides,
        } => {
            let at_utc = parse_rfc3339(&at)?;
            let from_day = parse_date(&from)?;
            let to_day = parse_date(&to)?;
            let source_id = SourceId::parse(&source)?;
            // Validate required loopback override BEFORE opening config/secret files or DB!
            let endpoints = overrides.build_offline_endpoints(source_id)?;
            let (cfg, _warnings) = InsightsConfig::load_file(&config)?;
            let db_url = resolve_database_url(
                COLLECTOR_DB_URL_ENV,
                COLLECTOR_DB_URL_FILE_ENV,
                "insights_collector",
            )
            .map_err(|e| e.to_string())?;
            let mut store = CollectorStore::connect(&db_url, testbed_startup_options())
                .await
                .map_err(|e| e.to_string())?;
            let http = build_offline_client(Duration::from_secs(10))
                .map_err(|e| format!("failed to build HTTP client: {e}"))?;
            let clock = FixedClock(at_utc);
            run_backfill(
                &mut store,
                &http,
                &cfg,
                &endpoints,
                &clock,
                testbed_runner_options(),
                source_id,
                from_day,
                to_day,
                &cancel,
            )
            .await
            .map_err(|e| e.to_string())
        }
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .without_time()
        .init();

    let cli = TestbedCli::parse();
    match run(cli).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(msg) => {
            eprintln!("error: {msg}");
            ExitCode::FAILURE
        }
    }
}
