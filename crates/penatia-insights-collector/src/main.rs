//! `penatia-insights-collector` — production CLI binary (Contract §6.2 step 7).
//!
//! Commands:
//! - `run` (under `insights_collector`, reloads `insights.toml` on every run)
//! - `once --source <id>` (under `insights_collector`)
//! - `backfill --source <id> --from <day> [--to <day>]` (under `insights_collector`)
//! - `rebuild-snapshots --from <day> --to <day>` (under `insights_collector`, no `--config` needed)
//! - `check-config` (offline, reads no database and no token contents)
//! - `sync-config` (under `insights_config`, reads config DB credentials only here)
//!
//! There is intentionally NO option or environment variable in this binary to
//! override provider URLs or the clock.

use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use clap::{Parser, Subcommand};
use tokio::sync::watch;
use tracing::error;

use penatia_insights_collector::adapters::ProviderEndpoints;
use penatia_insights_collector::clock::{Clock, SystemClock, parse_date};
use penatia_insights_collector::config::InsightsConfig;
use penatia_insights_collector::http::build_production_client;
use penatia_insights_collector::runner::{
    RunOutcome, RunnerOptions, run_backfill, run_loop, run_once, source_today,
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
    name = "penatia-insights-collector",
    about = "Insights collector process for Penatia: fetches configured provider data into PostgreSQL.",
    version
)]
struct Cli {
    /// Path to insights.toml (or set PENATIA_INSIGHTS_CONFIG).
    #[arg(long, env = "PENATIA_INSIGHTS_CONFIG", global = true)]
    config: Option<String>,

    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Run the continuous scheduling loop until SIGTERM/SIGINT.
    Run,
    /// Run a single live collection pass for one source.
    Once {
        /// Source identifier (github, anthropic, openai, openrouter, aws, fixed, fx, yahoo, coingecko).
        #[arg(long)]
        source: String,
    },
    /// Backfill historical data oldest-window-first for one source.
    Backfill {
        /// Source identifier.
        #[arg(long)]
        source: String,
        /// Inclusive start date (YYYY-MM-DD).
        #[arg(long)]
        from: String,
        /// Inclusive end date (YYYY-MM-DD; defaults to today in the source's day basis).
        #[arg(long)]
        to: Option<String>,
    },
    /// Rebuild wealth snapshots over an inclusive date range (does not require --config).
    RebuildSnapshots {
        /// Inclusive start date (YYYY-MM-DD).
        #[arg(long)]
        from: String,
        /// Inclusive end date (YYYY-MM-DD).
        #[arg(long)]
        to: String,
    },
    /// Validate insights.toml offline and preview upcoming bill charges without reading tokens.
    CheckConfig,
    /// Synchronise insights.toml into PostgreSQL under role `insights_config`.
    SyncConfig,
}

fn require_config_path(raw: Option<&str>) -> Result<PathBuf, String> {
    match raw.map(str::trim) {
        Some(p) if !p.is_empty() => Ok(PathBuf::from(p)),
        _ => Err(
            "configuration path is empty or unset: pass --config or set PENATIA_INSIGHTS_CONFIG"
                .to_owned(),
        ),
    }
}

/// What `sync-config` prints. A source that is enabled and was switched off all the same comes
/// with the reason, so that nobody waits for its data.
fn sync_report(unusable: &[(SourceId, String)]) -> String {
    if unusable.is_empty() {
        return "Configuration synced.".to_owned();
    }
    let mut lines = vec![
        "WARNING: the configuration is synced, but these enabled sources cannot be used and are switched off:"
            .to_owned(),
    ];
    for (source, problem) in unusable {
        lines.push(format!("  {source}: {problem}"));
    }
    let user = process_uid().map_or_else(String::new, |uid| format!(" (user id {uid})"));
    lines.push(format!(
        "This process{user} must be able to read each secret file and to enter its directory. Correct this and run sync-config again."
    ));
    lines.join("\n")
}

/// User id of this process; the owner of its `/proc` entry.
fn process_uid() -> Option<u32> {
    #[cfg(target_os = "linux")]
    return std::os::unix::fs::MetadataExt::uid(&std::fs::metadata("/proc/self").ok()?).into();
    #[cfg(not(target_os = "linux"))]
    None
}

fn spawn_shutdown_channel() -> watch::Receiver<bool> {
    let (tx, rx) = watch::channel(false);
    // Registered before the task starts, so that no signal falls in between.
    #[cfg(unix)]
    let sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate());
    tokio::spawn(async move {
        let ctrl_c = async {
            let _ = tokio::signal::ctrl_c().await;
        };

        #[cfg(unix)]
        let terminate = async {
            match sigterm {
                Ok(mut sig) => {
                    sig.recv().await;
                }
                Err(_) => std::future::pending().await,
            }
        };

        #[cfg(not(unix))]
        let terminate = std::future::pending::<()>();

        tokio::select! {
            _ = ctrl_c => {},
            _ = terminate => {},
        }
        let _ = tx.send(true);
    });
    rx
}

async fn execute(cli: Cli) -> Result<(), String> {
    let clock = SystemClock;

    match cli.command {
        Command::RebuildSnapshots { from, to } => {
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
            let store = CollectorStore::connect(&db_url, StartupOptions::default())
                .await
                .map_err(|e| e.to_string())?;
            store
                .rebuild_snapshots(from_day, to_day)
                .await
                .map_err(|e| e.to_string())
        }
        Command::CheckConfig => {
            let config_path = require_config_path(cli.config.as_deref())?;
            let (cfg, warnings) = InsightsConfig::load_file(&config_path)?;
            cfg.check_accepted_gaps(clock.now_utc())?;
            let report = cfg.check_report(clock.now_utc().date(), warnings)?;
            println!("{}", InsightsConfig::format_check_report(&report));
            Ok(())
        }
        Command::SyncConfig => {
            let config_path = require_config_path(cli.config.as_deref())?;
            let (cfg, _warnings) = InsightsConfig::load_file(&config_path)?;
            let db_url =
                resolve_database_url(CONFIG_DB_URL_ENV, CONFIG_DB_URL_FILE_ENV, "insights_config")
                    .map_err(|e| e.to_string())?;
            let mut store = ConfigStore::connect(&db_url, StartupOptions::default())
                .await
                .map_err(|e| e.to_string())?;
            let unusable = store
                .sync_config(&cfg, clock.now_utc())
                .await
                .map_err(|e| e.to_string())?;
            println!("{}", sync_report(&unusable));
            Ok(())
        }
        Command::Run => {
            let config_path = require_config_path(cli.config.as_deref())?;
            // Validate at startup before connecting, then reload on every source run.
            let (cfg, _warnings) = InsightsConfig::load_file(&config_path)?;
            cfg.check_accepted_gaps(clock.now_utc())?;
            let db_url = resolve_database_url(
                COLLECTOR_DB_URL_ENV,
                COLLECTOR_DB_URL_FILE_ENV,
                "insights_collector",
            )
            .map_err(|e| e.to_string())?;
            let cancel = spawn_shutdown_channel();
            let mut stopped = cancel.clone();
            let mut store = tokio::select! {
                store = CollectorStore::connect(&db_url, StartupOptions::default()) => {
                    store.map_err(|e| e.to_string())?
                }
                _ = stopped.wait_for(|stop| *stop) => return Ok(()),
            };
            let http = build_production_client(Duration::from_secs(30))
                .map_err(|e| format!("failed to build HTTP client: {e}"))?;
            let endpoints = ProviderEndpoints::production();
            run_loop(
                &mut store,
                &http,
                &config_path,
                &endpoints,
                &clock,
                RunnerOptions::default(),
                cancel,
            )
            .await
            .map_err(|e| e.to_string())
        }
        Command::Once { source } => {
            let config_path = require_config_path(cli.config.as_deref())?;
            let (cfg, _warnings) = InsightsConfig::load_file(&config_path)?;
            let source_id = SourceId::parse(&source)?;
            let db_url = resolve_database_url(
                COLLECTOR_DB_URL_ENV,
                COLLECTOR_DB_URL_FILE_ENV,
                "insights_collector",
            )
            .map_err(|e| e.to_string())?;
            let mut store = CollectorStore::connect(&db_url, StartupOptions::default())
                .await
                .map_err(|e| e.to_string())?;
            let http = build_production_client(Duration::from_secs(30))
                .map_err(|e| format!("failed to build HTTP client: {e}"))?;
            let endpoints = ProviderEndpoints::production();
            let cancel = spawn_shutdown_channel();
            let outcome = run_once(
                &mut store,
                &http,
                &cfg,
                &endpoints,
                &clock,
                RunnerOptions::default(),
                source_id,
                &cancel,
            )
            .await
            .map_err(|e| e.to_string())?;
            if matches!(outcome, RunOutcome::Failed) {
                return Err(format!("collection failed for source '{source}'"));
            }
            if matches!(outcome, RunOutcome::SkippedNoHoldings) {
                println!("No holding uses the price source '{source}'; nothing was requested.");
            }
            Ok(())
        }
        Command::Backfill { source, from, to } => {
            let config_path = require_config_path(cli.config.as_deref())?;
            let (cfg, _warnings) = InsightsConfig::load_file(&config_path)?;
            let source_id = SourceId::parse(&source)?;
            let from_day = parse_date(&from)?;
            let offset = cfg.local_utc_offset_minutes()?;
            let to_day = match to {
                Some(t) => parse_date(&t)?,
                None => source_today(source_id, clock.now_utc(), offset),
            };
            if from_day > to_day {
                return Err("backfill --from must be on or before --to".to_owned());
            }
            let db_url = resolve_database_url(
                COLLECTOR_DB_URL_ENV,
                COLLECTOR_DB_URL_FILE_ENV,
                "insights_collector",
            )
            .map_err(|e| e.to_string())?;
            let mut store = CollectorStore::connect(&db_url, StartupOptions::default())
                .await
                .map_err(|e| e.to_string())?;
            let http = build_production_client(Duration::from_secs(30))
                .map_err(|e| format!("failed to build HTTP client: {e}"))?;
            let endpoints = ProviderEndpoints::production();
            let cancel = spawn_shutdown_channel();
            run_backfill(
                &mut store,
                &http,
                &cfg,
                &endpoints,
                &clock,
                RunnerOptions::default(),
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

    let cli = Cli::parse();
    match execute(cli).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(msg) => {
            error!("{msg}");
            eprintln!("error: {msg}");
            ExitCode::FAILURE
        }
    }
}
