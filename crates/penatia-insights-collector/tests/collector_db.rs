//! PostgreSQL integration tests for `penatia-insights-collector`:
//! - Panic-safe cluster role lock (`7310017`) always restoring `NOLOGIN`
//! - Full §3.2 privilege matrix (SQLSTATE `42501`, `has_schema_privilege`, `has_function_privilege`),
//!   schema CHECK constraints (`23514`), and §3.3 canonical event link CHECK (PR + CI)
//! - §8.9 SQL bill schedule vectors, guards, and TRUE overlapping concurrent races in both lock orders
//! - §3.3 run outcomes: activation, local opt-out, opaque secret redaction in `last_error` & logs,
//!   query-string-free errors, write-error recording, concurrent `sync-config` stale plan abort,
//!   credential loss (0 requests), page-2 failure preserving cursor/data_as_of, missing-bucket &
//!   `has_more` protection, isolated gap day, explicit open zero, empty CI day
//! - Backfill scoped checkpoints, incomplete stop, 429 resume, wider range non-skip, downtime catch-up,
//!   and bounded 7-day stale-repo catch-up (>7 stale days)
//! - Market rollover (CoinGecko closing yesterday's open day), removed FX rate rebuild, non-default offset
//! - Pre-connect role rejection (0 TCP connections), no DB URL in logs, CLI without `--config` for `rebuild-snapshots`
//! - Fresh-install automatic depths (GitHub 365, Anthropic floor 2026-01-01, OpenRouter 30+1, AWS 90 in 1 req, CoinGecko 1)
//! - Real `examples/testbed` subprocess replay at exact §8.2 slots verifying §8.3, §8.4, §8.6 numbers

mod common {
    pub mod fixture_gen;
}
/// Open days of one repository and configuration changes during a run.
#[path = "db/configured.rs"]
mod configured;
/// Cursor, accepted gaps and price sources without holdings.
#[path = "db/gaps.rs"]
mod gaps;
/// Cases for gaps, retries, races and shutdown.
#[path = "db/outcomes.rs"]
mod outcomes;

#[path = "db/recovery.rs"]
mod recovery;
/// Regression cases of the first version of this suite.
#[path = "db/regressions.rs"]
mod regressions;

use std::collections::HashMap;
use std::fs;
use std::future::Future;
use std::io::Write;
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::extract::Query;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::{get, post};
use serde::Deserialize;
use tempfile::TempDir;
use tokio::sync::{Mutex as AsyncMutex, Notify, watch};
use tokio_postgres::{Client, NoTls};
use tracing_subscriber::fmt::MakeWriter;
use url::Url;

use penatia_insights_collector::adapters::ProviderEndpoints;
use penatia_insights_collector::clock::{
    FixedClock, date_range_inclusive, format_date, format_rfc3339, parse_date, parse_rfc3339,
    start_of_utc_day, sub_days,
};
use penatia_insights_collector::config::InsightsConfig;
use penatia_insights_collector::http::{RetryPolicy, build_offline_client};
use penatia_insights_collector::runner::{
    RunOutcome, RunnerOptions, compute_next_slot, due_sources, run_backfill, run_once,
};
use penatia_insights_collector::store::{
    BILL_ADVISORY_LOCK_KEY, CollectorStore, ConfigStore, StartupOptions, StoreError,
    validate_database_url,
};
use penatia_insights_collector::types::SourceId;

const ROLE_LOCK_KEY: i64 = 7310017;
const WEB_PW: &str = "test-insights-web";
const CONFIG_PW: &str = "test-insights-config";
const COLLECTOR_PW: &str = "test-insights-collector";

static DB_SEQ: AtomicU64 = AtomicU64::new(1);
static LOCAL_ROLE_MUTEX: AsyncMutex<()> = AsyncMutex::const_new(());

const BASE_MIGRATIONS: [&str; 6] = [
    include_str!("../../../migrations/0001_roles_and_schemas.sql"),
    include_str!("../../../migrations/0002_app.sql"),
    include_str!("../../../migrations/0003_telemetry.sql"),
    include_str!("../../../migrations/0004_pairings.sql"),
    include_str!("../../../migrations/0005_locations.sql"),
    include_str!("../../../migrations/0006_agent_updates.sql"),
];
const INSIGHTS_MIGRATION: &str = include_str!("../../../migrations/0007_insights.sql");

fn replace_db_name(raw_url: &str, new_db: &str) -> String {
    let mut url = Url::parse(raw_url).expect("valid PENATIA_TEST_DATABASE_URL");
    url.set_path(&format!("/{new_db}"));
    url.into()
}

fn role_url(owner_url: &str, user: &str, password: &str) -> String {
    let mut url = Url::parse(owner_url).expect("valid owner url");
    url.set_username(user).unwrap();
    url.set_password(Some(password)).unwrap();
    url.into()
}

async fn pg_connect(url: &str) -> Client {
    let (client, conn) = tokio_postgres::connect(url, NoTls).await.unwrap();
    tokio::spawn(async move {
        let _ = conn.await;
    });
    client
}

#[derive(Clone)]
struct TestDb {
    owner_url: String,
}

impl TestDb {
    fn collector_url(&self) -> String {
        role_url(&self.owner_url, "insights_collector", COLLECTOR_PW)
    }

    fn config_url(&self) -> String {
        role_url(&self.owner_url, "insights_config", CONFIG_PW)
    }

    async fn connect_owner(&self) -> Client {
        pg_connect(&self.owner_url).await
    }
}

struct RoleControl {
    lock_client: Arc<Client>,
}

impl RoleControl {
    async fn enable_test_logins(&self) {
        self.lock_client
            .batch_execute(&format!(
                "ALTER ROLE insights_web LOGIN PASSWORD '{WEB_PW}';
                 ALTER ROLE insights_config LOGIN PASSWORD '{CONFIG_PW}';
                 ALTER ROLE insights_collector LOGIN PASSWORD '{COLLECTOR_PW}';"
            ))
            .await
            .unwrap();
    }

    async fn disable_all_logins(&self) -> Result<(), String> {
        self.lock_client
            .batch_execute(
                "DO $$ BEGIN
                    IF EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'insights_web') THEN
                        ALTER ROLE insights_web NOLOGIN;
                    END IF;
                    IF EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'insights_config') THEN
                        ALTER ROLE insights_config NOLOGIN;
                    END IF;
                    IF EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'insights_collector') THEN
                        ALTER ROLE insights_collector NOLOGIN;
                    END IF;
                 END $$;",
            )
            .await
            .map_err(|e| format!("failed to restore NOLOGIN: {e}"))
    }
}

/// Panic-safe test harness (Astra #14): holds both local mutex and cluster advisory lock
/// `7310017`, runs the test body inside a spawned task so panics are caught, ALWAYS restores
/// `NOLOGIN`, drops the disposable DB, unlocks `7310017`, and surfaces cleanup errors.
async fn with_test_db<F, Fut>(tag: &str, with_insights: bool, f: F)
where
    F: FnOnce(TestDb, Arc<RoleControl>) -> Fut + Send + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    let base_url = match std::env::var("PENATIA_TEST_DATABASE_URL") {
        Ok(v) if !v.trim().is_empty() => v,
        _ => {
            eprintln!("skipped: PENATIA_TEST_DATABASE_URL is not set");
            return;
        }
    };

    let _local_guard = LOCAL_ROLE_MUTEX.lock().await;
    let admin_postgres_url = replace_db_name(&base_url, "postgres");
    let lock_client = Arc::new(pg_connect(&admin_postgres_url).await);
    lock_client
        .execute("SELECT pg_advisory_lock($1)", &[&ROLE_LOCK_KEY])
        .await
        .unwrap();

    let role_ctl = Arc::new(RoleControl {
        lock_client: lock_client.clone(),
    });
    let seq = DB_SEQ.fetch_add(1, Ordering::Relaxed);
    let db_name = format!("penatia_col_{tag}_{}_{seq}", std::process::id());
    lock_client
        .batch_execute(&format!("CREATE DATABASE \"{db_name}\""))
        .await
        .unwrap();
    // Disposable data: do not wait for the disk on every commit.
    lock_client
        .batch_execute(&format!(
            "ALTER DATABASE \"{db_name}\" SET synchronous_commit = off"
        ))
        .await
        .unwrap();
    let owner_url = replace_db_name(&base_url, &db_name);

    let owner = pg_connect(&owner_url).await;
    for sql in BASE_MIGRATIONS {
        owner.batch_execute(sql).await.unwrap();
    }
    if with_insights {
        owner.batch_execute(INSIGHTS_MIGRATION).await.unwrap();
        role_ctl.enable_test_logins().await;
    }
    drop(owner);

    let db = TestDb { owner_url };

    let handle = tokio::spawn(f(db, role_ctl.clone()));
    let join_res = handle.await;

    // ALWAYS restore NOLOGIN, drop database, and release advisory lock even on panic!
    let mut cleanup_errs = Vec::new();
    if let Err(e) = role_ctl.disable_all_logins().await {
        cleanup_errs.push(e);
    }
    if let Err(e) = lock_client
        .execute(
            "SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE datname = $1",
            &[&db_name],
        )
        .await
    {
        cleanup_errs.push(format!("terminate_backend failed: {e}"));
    }
    if let Err(e) = lock_client
        .batch_execute(&format!("DROP DATABASE IF EXISTS \"{db_name}\""))
        .await
    {
        cleanup_errs.push(format!("drop database failed: {e}"));
    }
    if let Err(e) = lock_client
        .execute("SELECT pg_advisory_unlock($1)", &[&ROLE_LOCK_KEY])
        .await
    {
        cleanup_errs.push(format!("advisory unlock failed: {e}"));
    }

    if let Err(join_err) = join_res {
        // A failed test must not hide that the roles or the database were left behind.
        for err in &cleanup_errs {
            eprintln!("cleanup after a failed test also failed: {err}");
        }
        if join_err.is_panic() {
            std::panic::resume_unwind(join_err.into_panic());
        } else {
            panic!("test task cancelled: {join_err}");
        }
    }
    assert!(
        cleanup_errs.is_empty(),
        "database/role cleanup failed: {}",
        cleanup_errs.join("; ")
    );
}

fn fast_startup() -> StartupOptions {
    StartupOptions {
        max_attempts: 3,
        retry_delay: Duration::from_millis(25),
        connect_timeout: Duration::from_secs(2),
    }
}

fn test_runner_opts() -> RunnerOptions {
    RunnerOptions {
        max_jitter_s: 0,
        poll_interval: Duration::from_secs(60),
        retry: RetryPolicy::fast_for_tests(),
        backfill_yield: Duration::ZERO,
    }
}

async fn spawn_stub(router: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    format!("http://{addr}")
}

fn write_secret(dir: &TempDir, name: &str, val: &str) -> String {
    let p = dir.path().join(name);
    fs::write(&p, val).unwrap();
    p.to_string_lossy().into_owned()
}

/// Body of an OpenAI report page: one bucket per requested day, except where `results` is `None`.
fn openai_page(
    q: &HashMap<String, String>,
    results: impl Fn(time::Date) -> Option<serde_json::Value>,
) -> String {
    let day = |key: &str| {
        let ts: i64 = q[key].parse().unwrap();
        time::OffsetDateTime::from_unix_timestamp(ts)
            .unwrap()
            .date()
    };
    let data: Vec<serde_json::Value> =
        date_range_inclusive(day("start_time"), sub_days(day("end_time"), 1))
            .into_iter()
            .filter_map(|d| {
                results(d).map(|r| {
                    serde_json::json!({
                        "start_time": start_of_utc_day(d).unix_timestamp(),
                        "results": r,
                    })
                })
            })
            .collect();
    serde_json::json!({"data": data, "has_more": false}).to_string()
}

/// A usage report that verifiably has no usage. `{"data":[]}` would leave every day open: it does
/// not say whether the days were empty or missing.
async fn openai_empty_usage(Query(q): Query<HashMap<String, String>>) -> String {
    openai_page(&q, |_| Some(serde_json::json!([])))
}

/// Everything a run may change for `source`, without the columns that report a failed attempt.
async fn stored_state(owner: &Client, source: &str) -> Vec<String> {
    let mut rows = Vec::new();
    for sql in [
        "SELECT o::text FROM activity.observation o WHERE source = $1 ORDER BY 1",
        "SELECT c::text FROM activity.coverage c WHERE source = $1 ORDER BY 1",
        "SELECT e::text FROM activity.event e WHERE source = $1 ORDER BY 1",
        "SELECT (to_jsonb(s) - '{last_attempt_at,last_failure_at,next_attempt_at,last_error_kind,last_error_status,last_error}'::text[])::text \
         FROM activity.source s WHERE id = $1",
    ] {
        rows.extend(
            owner
                .query(sql, &[&source])
                .await
                .unwrap()
                .iter()
                .map(|r| r.get::<_, String>(0)),
        );
    }
    rows
}

/// One text value, or `None` for SQL NULL or no row.
async fn text(owner: &Client, sql: &str) -> Option<String> {
    owner
        .query_opt(sql, &[])
        .await
        .unwrap()
        .and_then(|r| r.get(0))
}

/// Capturing tracing writer for asserting no secrets or DB URLs ever reach logs.
#[derive(Clone, Default)]
struct LogBuffer(Arc<Mutex<Vec<u8>>>);

struct LogBufferWriter(Arc<Mutex<Vec<u8>>>);

impl Write for LogBufferWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> MakeWriter<'a> for LogBuffer {
    type Writer = LogBufferWriter;
    fn make_writer(&'a self) -> Self::Writer {
        LogBufferWriter(self.0.clone())
    }
}

impl LogBuffer {
    fn contents(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
    }
}

fn fixture_config_toml(dir: &TempDir, include_secrets: bool) -> String {
    let gh_tok = if include_secrets {
        write_secret(dir, "github", "opaque_gh_fixture_secret_771")
    } else {
        dir.path()
            .join("missing_github")
            .to_string_lossy()
            .into_owned()
    };
    let ant_tok = write_secret(dir, "anthropic", "opaque_ant_fixture_secret_772");
    let oai_tok = write_secret(dir, "openai", "opaque_oai_fixture_secret_773");
    let or_tok = write_secret(dir, "openrouter", "opaque_or_fixture_secret_774");
    let aws_creds = write_secret(
        dir,
        "aws",
        "access_key_id = AKIAFIXTURE123\nsecret_access_key = OPAQUE_AWS_FIXTURE_775\n",
    );

    format!(
        r#"
local_utc_offset = "+08:00"

[github]
enabled = true
actor = "fixture"
pinned_repos = ["fixture/penatia", "fixture/conol", "fixture/homelab", "fixture/daikin-ir", "fixture/dotfiles"]

[[github.owner]]
login = "fixture"
token_file = "{gh_tok}"
repos = ["penatia", "conol", "homelab", "daikin-ir", "dotfiles", "scratch"]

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

[[budget]]
scope = "anthropic"
effective_from = "2026-01-01"
amount = "350.00"
ccy = "USD"

[[budget]]
scope = "openai"
effective_from = "2026-01-01"
amount = "120.00"
ccy = "USD"

[[budget]]
scope = "openrouter"
effective_from = "2026-01-01"
amount = "40.00"
ccy = "USD"

[[budget]]
scope = "aws"
effective_from = "2026-01-01"
amount = "25.00"
ccy = "USD"

[[budget]]
scope = "fixed"
effective_from = "2026-01-01"
amount = "165.00"
ccy = "USD"

[[budget]]
scope = "personal"
effective_from = "2026-01-01"
amount = "3400.00"
ccy = "SGD"

[[bill]]
id = "github"
name = "GitHub"
starts_on = "2026-01-01"
amount = "4.00"
ccy = "USD"
interval = "monthly"
day_of_month = 1

[[bill]]
id = "claude-max"
name = "Claude Max"
starts_on = "2026-01-01"
amount = "100.00"
ccy = "USD"
interval = "monthly"
day_of_month = 5

[[bill]]
id = "chatgpt-plus"
name = "ChatGPT Plus"
starts_on = "2026-01-01"
amount = "20.00"
ccy = "USD"
interval = "monthly"
day_of_month = 12

[[account]]
id = "dbs"
name = "DBS savings"
sort = 1

[[account]]
id = "brokerage"
name = "Brokerage"
sort = 2

[[account]]
id = "crypto"
name = "Crypto wallet"
sort = 3

[[holding]]
id = "sgd"
account_id = "dbs"
name = "SGD cash"
class = "cash"
ccy = "SGD"
liquid = true
kind = "manual"
sort = 1
opened_on = "2025-12-23"

[[holding]]
id = "dbs"
account_id = "brokerage"
name = "DBS"
class = "equities"
ccy = "SGD"
liquid = true
kind = "market"
symbol = "D05.SI"
price_source = "yahoo"
sort = 2
opened_on = "2025-12-23"

[[holding]]
id = "qqq"
account_id = "brokerage"
name = "QQQ"
class = "equities"
ccy = "USD"
liquid = true
kind = "market"
symbol = "QQQ"
price_source = "yahoo"
sort = 3
opened_on = "2025-12-23"

[[holding]]
id = "eth"
account_id = "crypto"
name = "ETH"
class = "crypto"
ccy = "USD"
liquid = true
kind = "market"
symbol = "ethereum"
price_source = "coingecko"
sort = 4
opened_on = "2025-12-23"

[[position]]
holding_id = "dbs"
as_of = "2025-12-23"
quantity = "300"
cost_total = "12360.00"

[[position]]
holding_id = "qqq"
as_of = "2025-12-23"
quantity = "13"
cost_total = "6475.30"

[[position]]
holding_id = "eth"
as_of = "2025-12-23"
quantity = "13.3"
cost_total = "24100.00"
"#
    )
}

async fn assert_sqlstate(client: &Client, sql: &str, expected_state: &str, label: &str) {
    let err = client.batch_execute(sql).await.expect_err(&format!(
        "expected failure ({expected_state}) for {label}: {sql}"
    ));
    let actual_state = err
        .as_db_error()
        .map(|d| d.code().code())
        .unwrap_or("<no-sqlstate>");
    assert_eq!(
        actual_state, expected_state,
        "wrong SQLSTATE for {label}: got {actual_state} ({err:?})"
    );
}

#[tokio::test]
async fn privilege_matrix_schema_checks_and_canonical_event_links() {
    with_test_db("privs", true, |db, _ctl| async move {
        let cfg_client = pg_connect(&db.config_url()).await;
        let col_client = pg_connect(&db.collector_url()).await;
        let owner = db.connect_owner().await;

        // 1. Positive insights_config operations (§3.2).
        cfg_client
            .batch_execute(
                "INSERT INTO activity.repo (id, name, slot, hidden, added_at)
                 VALUES ('fixture/penatia', 'penatia', 1, false, '2025-12-01T00:00:00Z');
                 INSERT INTO activity.budget (scope, effective_from, amount, ccy)
                 VALUES ('aws', '2026-01-01', 25.00, 'USD');
                 INSERT INTO activity.setting (key, value) VALUES ('local_utc_offset_minutes', '480')
                 ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value;
                 INSERT INTO activity.bill (id, starts_on, name, amount, ccy, interval, day_of_month, month_of_year, ends_on)
                 VALUES ('future-b', '2027-01-01', 'Future', 10.00, 'USD', 'monthly', 5, NULL, NULL);
                 SELECT set_config('penatia.bill_today', '2026-12-28', false);
                 DELETE FROM activity.bill WHERE id = 'future-b' AND starts_on = '2027-01-01';
                 UPDATE activity.source SET configured = true WHERE id = 'github';
                 INSERT INTO wealth.account (id, name, sort) VALUES ('b', 'Brokerage', 1);
                 INSERT INTO wealth.holding (id, account_id, name, class, ccy, liquid, kind, symbol, price_source, sort, opened_on)
                 VALUES ('qqq', 'b', 'QQQ', 'equities', 'USD', true, 'market', 'QQQ', 'yahoo', 1, '2025-12-23');
                 INSERT INTO wealth.position (holding_id, as_of, quantity, cost_total)
                 VALUES ('qqq', '2025-12-23', 13, 6475.30);
                 SELECT wealth.refresh_after_config('2026-12-28');",
            )
            .await
            .unwrap();

        // 2. Denied insights_config operations (exact SQLSTATE 42501, Astra #14).
        for (sql, label) in [
            ("SELECT * FROM ledger.transaction", "config->ledger.transaction"),
            ("SELECT * FROM ledger.category", "config->ledger.category"),
            ("SELECT * FROM wealth.valuation", "config->SELECT valuation"),
            ("INSERT INTO wealth.valuation VALUES ('px:QQQ','USD','2026-12-24','yahoo',1,'2026-12-28T00:00:00Z')", "config->INSERT valuation"),
            ("UPDATE wealth.valuation SET value = 1", "config->UPDATE valuation"),
            ("DELETE FROM wealth.valuation", "config->DELETE valuation"),
            ("SELECT * FROM wealth.snapshot", "config->SELECT snapshot"),
            ("INSERT INTO wealth.snapshot VALUES ('2026-12-28','qqq',1,'USD',NULL,NULL,NULL,'ok')", "config->INSERT snapshot"),
            ("UPDATE wealth.snapshot SET value_native = 1", "config->UPDATE snapshot"),
            ("DELETE FROM wealth.snapshot", "config->DELETE snapshot"),
            ("SELECT * FROM activity.observation", "config->SELECT observation"),
            ("INSERT INTO activity.observation VALUES ('github','commits','fixture/penatia','2026-12-27',1,'count',false,'2026-12-28T01:05:00Z')", "config->INSERT observation"),
            ("SELECT * FROM activity.coverage", "config->SELECT coverage"),
            ("SELECT * FROM activity.event", "config->SELECT event"),
            ("UPDATE activity.source SET cursor = '{}' WHERE id = 'github'", "config->source.cursor"),
            ("SELECT wealth.set_manual_balance('qqq','2026-12-28',1,'2026-12-28','2026-12-28T00:00:00Z')", "config->set_manual_balance"),
            ("SELECT wealth.set_manual_price('qqq','2026-12-28',1,'2026-12-28','2026-12-28T00:00:00Z')", "config->set_manual_price"),
            ("SELECT wealth.put_price('QQQ','2026-12-24','yahoo',677.26,'USD','2026-12-28T00:00:00Z')", "config->put_price"),
            ("SELECT wealth.rebuild_snapshots('2026-12-28','2026-12-28')", "config->rebuild_snapshots"),
            ("SELECT wealth.ensure_snapshots('2026-12-28')", "config->ensure_snapshots"),
            ("SELECT * FROM activity.bill_schedule('2026-12-01','2026-12-31')", "config->bill_schedule"),
        ] {
            assert_sqlstate(&cfg_client, sql, "42501", label).await;
        }

        // 3. Explicit schema USAGE & routine EXECUTE metadata probes (Astra #14).
        let priv_checks: &[(&str, bool)] = &[
            ("SELECT has_schema_privilege('insights_config', 'ledger', 'USAGE')", false),
            ("SELECT has_schema_privilege('insights_collector', 'ledger', 'USAGE')", false),
            ("SELECT has_function_privilege('insights_config', 'wealth.refresh_after_config(date)', 'EXECUTE')", true),
            ("SELECT has_function_privilege('insights_config', 'wealth.put_price(text,date,text,numeric,text,timestamptz)', 'EXECUTE')", false),
            ("SELECT has_function_privilege('insights_config', 'wealth.rebuild_snapshots(date,date)', 'EXECUTE')", false),
            ("SELECT has_function_privilege('insights_config', 'wealth.ensure_snapshots(date)', 'EXECUTE')", false),
            ("SELECT has_function_privilege('insights_config', 'wealth.set_manual_balance(text,date,numeric,date,timestamptz)', 'EXECUTE')", false),
            ("SELECT has_function_privilege('insights_config', 'wealth.set_manual_price(text,date,numeric,date,timestamptz)', 'EXECUTE')", false),
            ("SELECT has_function_privilege('insights_config', 'activity.bill_schedule(date,date)', 'EXECUTE')", false),
            ("SELECT has_function_privilege('insights_config', 'activity.bill_due_dates(date,date,text,int,int,date,date)', 'EXECUTE')", false),
            ("SELECT has_function_privilege('insights_config', 'activity.event_link(text,text,text,text,jsonb)', 'EXECUTE')", false),
            ("SELECT has_function_privilege('insights_collector', 'wealth.put_price(text,date,text,numeric,text,timestamptz)', 'EXECUTE')", true),
            ("SELECT has_function_privilege('insights_collector', 'wealth.rebuild_snapshots(date,date)', 'EXECUTE')", true),
            ("SELECT has_function_privilege('insights_collector', 'activity.bill_schedule(date,date)', 'EXECUTE')", true),
            ("SELECT has_function_privilege('insights_collector', 'wealth.refresh_after_config(date)', 'EXECUTE')", false),
            ("SELECT has_function_privilege('insights_collector', 'wealth.ensure_snapshots(date)', 'EXECUTE')", false),
            ("SELECT has_function_privilege('insights_collector', 'wealth.set_manual_balance(text,date,numeric,date,timestamptz)', 'EXECUTE')", false),
            ("SELECT has_function_privilege('insights_collector', 'wealth.set_manual_price(text,date,numeric,date,timestamptz)', 'EXECUTE')", false),
        ];
        for &(sql, expected) in priv_checks {
            let got: bool = owner.query_one(sql, &[]).await.unwrap().get(0);
            assert_eq!(got, expected, "privilege metadata check failed: {sql}");
        }

        // 4. Positive + denied insights_collector operations (SQLSTATE 42501).
        col_client
            .batch_execute(
                "INSERT INTO activity.observation (source, metric, entity, day, value, unit, estimated, fetched_at)
                 VALUES ('github', 'commits', 'fixture/penatia', '2026-12-27', 2, 'count', false, '2026-12-28T01:05:00Z');
                 INSERT INTO activity.coverage (source, day, state, reason, fetched_at)
                 VALUES ('github', '2026-12-27', 'complete', NULL, '2026-12-28T01:05:00Z');
                 INSERT INTO activity.event (source, external_id, kind, entity, occurred_at, title, url, attrs, fetched_at)
                 VALUES ('github', 'pr:F101', 'pull_request', 'fixture/penatia', '2026-12-27T10:00:00Z', 'PR 101',
                         'https://github.com/fixture/penatia/pull/101', '{\"number\":101,\"state\":\"open\"}', '2026-12-28T01:05:00Z');
                 INSERT INTO activity.event (source, external_id, kind, entity, occurred_at, title, url, attrs, fetched_at)
                 VALUES ('github', 'run:7300000000', 'ci_run', 'fixture/penatia', '2026-12-27T12:00:00Z', 'web',
                         'https://github.com/fixture/penatia/actions/runs/7300000000', '{\"workflow\":\"web\",\"run_number\":41000,\"conclusion\":\"success\"}', '2026-12-28T01:05:00Z');
                 UPDATE activity.source SET last_attempt_at = '2026-12-28T01:05:00Z' WHERE id = 'github';
                 SELECT wealth.put_price('QQQ', '2026-12-24', 'yahoo', 677.26, 'USD', '2026-12-27T23:00:00Z');
                 SELECT wealth.rebuild_snapshots('2026-12-24', '2026-12-28');",
            )
            .await
            .unwrap();

        // The two pure helper functions belong to the web and collector roles only (§3.2).
        for (sql, label) in [
            ("SELECT * FROM activity.bill_due_dates('2026-01-01', NULL, 'monthly', 1, NULL, '2026-01-01', '2026-02-01')", "config->bill_due_dates"),
            ("SELECT activity.event_link('github', 'fixture/penatia', 'pull_request', 'pr:F101', '{\"number\":101}')", "config->event_link"),
        ] {
            assert_sqlstate(&cfg_client, sql, "42501", label).await;
            col_client.batch_execute(sql).await.unwrap();
        }
        // The collector reads positions and may not write them.
        col_client
            .batch_execute("SELECT * FROM wealth.position; SELECT * FROM wealth.holding;")
            .await
            .unwrap();
        assert_sqlstate(
            &col_client,
            "INSERT INTO wealth.position (holding_id, as_of, quantity) VALUES ('qqq', '2026-12-28', 1)",
            "42501",
            "collector->INSERT position",
        )
        .await;

        for (sql, label) in [
            ("SELECT * FROM ledger.transaction", "collector->ledger"),
            ("SELECT * FROM wealth.valuation", "collector->SELECT valuation"),
            ("INSERT INTO wealth.valuation VALUES ('px:QQQ','USD','2026-12-24','yahoo',1,'2026-12-28T00:00:00Z')", "collector->INSERT valuation"),
            ("UPDATE wealth.valuation SET value = 1", "collector->UPDATE valuation"),
            ("DELETE FROM wealth.valuation", "collector->DELETE valuation"),
            ("SELECT * FROM wealth.snapshot", "collector->SELECT snapshot"),
            ("INSERT INTO wealth.snapshot VALUES ('2026-12-28','qqq',1,'USD',NULL,NULL,NULL,'ok')", "collector->INSERT snapshot"),
            ("UPDATE wealth.snapshot SET value_native = 1", "collector->UPDATE snapshot"),
            ("DELETE FROM wealth.snapshot", "collector->DELETE snapshot"),
            ("SELECT wealth.set_manual_balance('qqq','2026-12-28',1,'2026-12-28','2026-12-28T00:00:00Z')", "collector->set_manual_balance"),
            ("SELECT wealth.set_manual_price('qqq','2026-12-28',1,'2026-12-28','2026-12-28T00:00:00Z')", "collector->set_manual_price"),
            ("SELECT wealth.ensure_snapshots('2026-12-28')", "collector->ensure_snapshots"),
            ("SELECT wealth.refresh_after_config('2026-12-28')", "collector->refresh_after_config"),
            ("INSERT INTO activity.repo VALUES ('a/b','b',NULL,false,'2026-12-28T00:00:00Z')", "collector->INSERT repo"),
            ("INSERT INTO activity.bill VALUES ('x','2026-01-01','X',1,'USD','monthly',1,NULL,NULL)", "collector->INSERT bill"),
            ("INSERT INTO activity.budget VALUES ('aws','2026-02-01',10,'USD')", "collector->INSERT budget"),
            ("UPDATE activity.source SET configured = false WHERE id = 'github'", "collector->source.configured"),
            ("INSERT INTO wealth.holding VALUES ('x','b','X','cash','SGD',true,'manual',NULL,NULL,2,'2026-01-01',NULL)", "collector->INSERT holding"),
        ] {
            assert_sqlstate(&col_client, sql, "42501", label).await;
        }

        // put_price refuses manual source and bal: subject.
        assert!(
            col_client
                .batch_execute("SELECT wealth.put_price('QQQ','2026-12-24','manual',677.26,'USD','2026-12-28T00:00:00Z')")
                .await
                .is_err()
        );
        assert!(
            col_client
                .batch_execute("SELECT wealth.put_price('bal:sgd','2026-12-24','yahoo',100.00,'SGD','2026-12-28T00:00:00Z')")
                .await
                .is_err()
        );

        // 5. Event link CHECK (SQLSTATE 23514) for BOTH pull_request AND ci_run (Astra #14).
        for bad_pr_url in [
            "https://evil.example/fixture/penatia/pull/101",
            "https://github.com/fixture/penatia/issues/101",
            "https://github.com/fixture/other/pull/101",
            "https://github.com/fixture/penatia/pull/102",
            "https://github.com/fixture/penatia/pull/0",
            "https://user:pass@github.com/fixture/penatia/pull/101",
            "https://github.com/fixture/penatia/pull/101?token=abc",
            "https://github.com/fixture/penatia/pull/101#frag",
        ] {
            let err = col_client
                .execute(
                    "INSERT INTO activity.event (source, external_id, kind, entity, occurred_at, title, url, attrs, fetched_at)
                     VALUES ('github', 'pr:BAD', 'pull_request', 'fixture/penatia', '2026-12-27T10:00:00Z', 'Bad',
                             $1, '{\"number\":101}', '2026-12-28T01:05:00Z')",
                    &[&bad_pr_url],
                )
                .await
                .unwrap_err();
            assert_eq!(err.as_db_error().unwrap().code().code(), "23514");
        }
        for bad_ci_url in [
            "https://evil.example/fixture/penatia/actions/runs/7300000000",
            "https://github.com/fixture/penatia/pull/7300000000",
            "https://github.com/fixture/other/actions/runs/7300000000",
            "https://github.com/fixture/penatia/actions/runs/41000", // display number, not run id!
            "https://github.com/fixture/penatia/actions/runs/0",
            "https://github.com/fixture/penatia/actions/runs/7300000000?a=1",
            "https://github.com/fixture/penatia/actions/runs/7300000000#frag",
        ] {
            let err = col_client
                .execute(
                    "INSERT INTO activity.event (source, external_id, kind, entity, occurred_at, title, url, attrs, fetched_at)
                     VALUES ('github', 'run:7300000000', 'ci_run', 'fixture/penatia', '2026-12-27T12:00:00Z', 'BadCI',
                             $1, '{\"workflow\":\"web\",\"run_number\":41000,\"conclusion\":\"success\"}', '2026-12-28T01:05:00Z')",
                    &[&bad_ci_url],
                )
                .await
                .unwrap_err();
            assert_eq!(err.as_db_error().unwrap().code().code(), "23514");
        }

        // 6. Schema CHECK tightness (SQLSTATE 23514, Astra #14).
        assert_sqlstate(
            &col_client,
            "INSERT INTO activity.coverage VALUES ('github', '2026-12-26', 'partial', NULL, '2026-12-28T01:05:00Z')",
            "23514",
            "coverage partial with NULL reason",
        )
        .await;
        assert_sqlstate(
            &cfg_client,
            "INSERT INTO activity.bill (id, starts_on, name, amount, ccy, interval, day_of_month, month_of_year)
             VALUES ('bad-yearly', '2026-01-01', 'Y', 10.00, 'USD', 'yearly', 1, NULL)",
            "23514",
            "yearly bill with NULL month_of_year",
        )
        .await;
        assert_sqlstate(
            &cfg_client,
            "INSERT INTO wealth.holding (id, account_id, name, class, ccy, liquid, kind, symbol, price_source, sort, opened_on)
             VALUES ('bad-mkt', 'b', 'Bad', 'equities', 'USD', true, 'market', 'SPY', NULL, 2, '2025-12-23')",
            "23514",
            "market holding with NULL price_source",
        )
        .await;
        assert_sqlstate(
            &cfg_client,
            "INSERT INTO activity.budget (scope, effective_from, amount, ccy) VALUES ('bogus', '2026-01-01', 10.00, 'USD')",
            "23514",
            "budget invalid scope",
        )
        .await;
        assert_sqlstate(
            &col_client,
            "INSERT INTO activity.observation (source, metric, entity, day, value, unit, estimated, fetched_at)
             VALUES ('aws', 'cost', 'S3', '2026-12-27', 10.001, 'USD', true, '2026-12-28T01:00:00Z')",
            "23514",
            "cost observation with a third decimal",
        )
        .await;

        let snap_val: String = owner
            .query_one(
                "SELECT value_native::text FROM wealth.snapshot WHERE day = '2026-12-28' AND holding_id = 'qqq'",
                &[],
            )
            .await
            .unwrap()
            .get(0);
        assert_eq!(snap_val, "8804.38");
    })
    .await;
}

#[derive(Deserialize)]
struct VectorsFile {
    due_dates: Vec<DueCase>,
    version_sets: Vec<VersionSetCase>,
}

#[derive(Deserialize)]
struct DueCase {
    name: String,
    starts_on: String,
    ends_on: Option<String>,
    interval: String,
    day_of_month: i32,
    month_of_year: Option<i32>,
    from: String,
    to: String,
    expect: Vec<String>,
}

#[derive(Deserialize)]
struct VersionEntry {
    starts_on: String,
    ends_on: Option<String>,
    interval: String,
    day_of_month: i16,
    month_of_year: Option<i16>,
}

#[derive(Deserialize)]
struct VersionSetCase {
    name: String,
    versions: Vec<VersionEntry>,
    accept: bool,
}

#[tokio::test]
async fn sql_bill_vectors_guards_and_true_overlapping_concurrency_races() {
    with_test_db("bills", true, |db, _ctl| async move {
        let vectors: VectorsFile =
            serde_json::from_str(include_str!("fixtures/bill_vectors.json")).unwrap();
        let col = pg_connect(&db.collector_url()).await;
        let cfg = pg_connect(&db.config_url()).await;
        let owner = db.connect_owner().await;

        // 1. Shared SQL vectors.
        for c in &vectors.due_dates {
            let rows = col
                .query(
                    "SELECT d::text FROM activity.bill_due_dates($1::text::date, $2::text::date, $3, $4, $5, $6::text::date, $7::text::date) AS d ORDER BY d",
                    &[
                        &c.starts_on,
                        &c.ends_on,
                        &c.interval,
                        &c.day_of_month,
                        &c.month_of_year,
                        &c.from,
                        &c.to,
                    ],
                )
                .await
                .unwrap();
            let got: Vec<String> = rows.into_iter().map(|r| r.get(0)).collect();
            assert_eq!(got, c.expect, "SQL due_dates vector '{}' failed", c.name);
        }

        for (idx, vs) in vectors.version_sets.iter().enumerate() {
            let bid = format!("vec-{idx}");
            let mut all_ok = true;
            for v in &vs.versions {
                let res = cfg
                    .execute(
                        "INSERT INTO activity.bill (id, starts_on, name, amount, ccy, interval, day_of_month, month_of_year, ends_on)
                         VALUES ($1, $2::text::date, 'Vec', 10.00, 'USD', $3, $4, $5, $6::text::date)",
                        &[&bid, &v.starts_on, &v.interval, &v.day_of_month, &v.month_of_year, &v.ends_on],
                    )
                    .await;
                if res.is_err() {
                    all_ok = false;
                    break;
                }
            }
            assert_eq!(all_ok, vs.accept, "SQL version_sets '{}' failed", vs.name);
        }

        owner.batch_execute("TRUNCATE activity.bill").await.unwrap();

        // 2. TRUE overlapping concurrent races in BOTH lock orders (Astra #15).
        // Use a holder connection holding `pg_advisory_lock(BILL_ADVISORY_LOCK_KEY)` so we
        // explicitly observe the second operation blocked on the advisory lock before releasing!
        let at_dec28 = parse_rfc3339("2026-12-28T00:00:00Z").unwrap();
        let next_slot = compute_next_slot(SourceId::Fixed, at_dec28, 480, 0);
        let race_initial = r#"
[fixed]
enabled = true

[[bill]]
id = "race-bill"
name = "Race Bill"
starts_on = "2026-12-01"
amount = "10.00"
ccy = "USD"
interval = "monthly"
day_of_month = 5
"#;
        let race_edit = race_initial.replace("10.00", "12.00");

        // Order A: posting acquires lock first, edit overlaps and waits on lock -> edit MUST fail!
        let mut cfg_store = ConfigStore::connect(&db.config_url(), fast_startup())
            .await
            .unwrap();
        cfg_store
            .sync_config(&InsightsConfig::parse_and_validate(race_initial).unwrap().0, at_dec28)
            .await
            .unwrap();

        let mut blocker = pg_connect(&db.collector_url()).await;
        let blocker_tx = blocker.transaction().await.unwrap();
        blocker_tx
            .execute("SELECT pg_advisory_xact_lock($1)", &[&BILL_ADVISORY_LOCK_KEY])
            .await
            .unwrap();

        // Start sync_config (edit 10->12) concurrently while blocker holds the bill lock and posts!
        let cfg_url_a = db.config_url();
        let edit_cfg_a = InsightsConfig::parse_and_validate(&race_edit).unwrap().0;
        let edit_task = tokio::spawn(async move {
            let mut cs = ConfigStore::connect(&cfg_url_a, fast_startup()).await.unwrap();
            cs.sync_config(&edit_cfg_a, at_dec28).await
        });

        // Wait until edit_task is actively waiting on the advisory lock in PostgreSQL!
        let mut saw_waiter = false;
        for _ in 0..40 {
            let waiting: i64 = owner
                .query_one(
                    "SELECT count(*) FROM pg_stat_activity WHERE datname = current_database() AND wait_event = 'advisory'",
                    &[],
                )
                .await
                .unwrap()
                .get(0);
            if waiting > 0 {
                saw_waiter = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(saw_waiter, "Order A: edit_task must overlap and wait on BILL_ADVISORY_LOCK_KEY");

        // Blocker inserts the posted charge under the lock and commits.
        blocker_tx
            .execute(
                "INSERT INTO activity.observation (source, metric, entity, day, value, unit, estimated, fetched_at)
                 VALUES ('fixed', 'cost', 'race-bill', '2026-12-05', 10.00, 'USD', false, '2026-12-28T00:00:00Z')
                 ON CONFLICT DO NOTHING",
                &[],
            )
            .await
            .unwrap();
        blocker_tx.commit().await.unwrap();

        // Now edit_task unblocks, sees the posted charge, and MUST fail!
        let edit_res = edit_task.await.unwrap();
        assert!(edit_res.is_err(), "Order A: overlapping amount edit after posting must fail");

        // Order B: edit acquires lock first, posting overlaps and waits -> posting inserts 1 row at 12.00!
        owner
            .batch_execute("TRUNCATE activity.observation, activity.coverage, activity.bill;")
            .await
            .unwrap();
        cfg_store
            .sync_config(&InsightsConfig::parse_and_validate(race_initial).unwrap().0, at_dec28)
            .await
            .unwrap();

        let mut cfg_blocker = pg_connect(&db.config_url()).await;
        let cfg_tx = cfg_blocker.transaction().await.unwrap();
        cfg_tx
            .execute("SELECT pg_advisory_xact_lock($1)", &[&BILL_ADVISORY_LOCK_KEY])
            .await
            .unwrap();
        cfg_tx
            .execute(
                "UPDATE activity.bill SET amount = 12.00 WHERE id = 'race-bill' AND starts_on = '2026-12-01'",
                &[],
            )
            .await
            .unwrap();

        let col_url_b = db.collector_url();
        let post_task = tokio::spawn(async move {
            let mut cs = CollectorStore::connect(&col_url_b, fast_startup())
                .await
                .unwrap();
            cs.post_fixed_bills(at_dec28, next_slot, None).await
        });

        let mut saw_post_waiter = false;
        for _ in 0..40 {
            let waiting: i64 = owner
                .query_one(
                    "SELECT count(*) FROM pg_stat_activity WHERE datname = current_database() AND wait_event = 'advisory'",
                    &[],
                )
                .await
                .unwrap()
                .get(0);
            if waiting > 0 {
                saw_post_waiter = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(saw_post_waiter, "Order B: post_task must overlap and wait on BILL_ADVISORY_LOCK_KEY");

        cfg_tx.commit().await.unwrap();
        let inserted = post_task.await.unwrap().unwrap();
        assert_eq!(inserted, 1);
        let posted_amt: String = owner
            .query_one(
                "SELECT value::text FROM activity.observation WHERE source = 'fixed' AND entity = 'race-bill' AND day = '2026-12-05'",
                &[],
            )
            .await
            .unwrap()
            .get(0);
        assert_eq!(posted_amt, "12.00");
    })
    .await;
}

#[tokio::test]
async fn run_outcomes_redaction_stale_config_write_errors_and_incomplete_protection() {
    with_test_db("outcomes", true, |db, _ctl| async move {
        let dir = TempDir::new().unwrap();
        let http = build_offline_client(Duration::from_secs(5)).unwrap();
        let (_tx, cancel) = watch::channel(false);
        let mut cfg_store = ConfigStore::connect(&db.config_url(), fast_startup())
            .await
            .unwrap();
        let mut col_store = CollectorStore::connect(&db.collector_url(), fast_startup())
            .await
            .unwrap();
        let owner = db.connect_owner().await;

        let missing_gh_toml = fixture_config_toml(&dir, false);
        let cfg_missing = InsightsConfig::parse_and_validate(&missing_gh_toml)
            .unwrap()
            .0;
        let t0 = parse_rfc3339("2025-12-01T00:00:00Z").unwrap();
        cfg_store.sync_config(&cfg_missing, t0).await.unwrap();

        // 1. Locally disabled source (yahoo.enabled = false while DB configured = true) -> 0 HTTP! (Astra #4)
        let yahoo_hits = Arc::new(AtomicUsize::new(0));
        let yh_c = yahoo_hits.clone();
        let yahoo_stub = spawn_stub(Router::new().fallback(move || {
            let h = yh_c.clone();
            async move {
                h.fetch_add(1, Ordering::SeqCst);
                StatusCode::OK
            }
        }))
        .await;
        let mut ep = ProviderEndpoints::offline_unconfigured();
        ep.set_loopback_override(SourceId::Yahoo, &yahoo_stub).unwrap();
        let mut cfg_yahoo_off = cfg_missing.clone();
        cfg_yahoo_off.yahoo.enabled = false;
        assert!(col_store.load_source(SourceId::Yahoo).await.unwrap().configured);
        assert_eq!(
            run_once(
                &mut col_store,
                &http,
                &cfg_yahoo_off,
                &ep,
                &FixedClock(parse_rfc3339("2026-12-27T23:00:00Z").unwrap()),
                test_runner_opts(),
                SourceId::Yahoo,
                &cancel,
            )
            .await
            .unwrap(),
            RunOutcome::SkippedUnconfigured
        );
        assert_eq!(yahoo_hits.load(Ordering::SeqCst), 0);

        // 2. Opaque mounted token in malformed OpenRouter amount -> NEVER enters DB last_error or logs! (Astra #1)
        let opaque_or = "opaque_or_fixture_secret_774";
        let poisoned_or = spawn_stub(Router::new().route(
            "/api/v1/activity",
            get(move || async move {
                format!(
                    r#"{{"data":[{{"date":"2026-12-27","model":"m","usage":"{opaque_or}"}}]}}"#
                )
            }),
        ))
        .await;
        ep.set_loopback_override(SourceId::OpenRouter, &poisoned_or)
            .unwrap();
        let log_buf = LogBuffer::default();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(log_buf.clone())
            .without_time()
            .finish();
        let _guard = tracing::subscriber::set_default(subscriber);

        let t_run = parse_rfc3339("2026-12-28T01:00:00Z").unwrap();
        assert_eq!(
            run_once(
                &mut col_store,
                &http,
                &cfg_missing,
                &ep,
                &FixedClock(t_run),
                test_runner_opts(),
                SourceId::OpenRouter,
                &cancel,
            )
            .await
            .unwrap(),
            RunOutcome::Failed
        );
        let or_err: String = owner
            .query_one(
                "SELECT last_error FROM activity.source WHERE id = 'openrouter'",
                &[],
            )
            .await
            .unwrap()
            .get(0);
        assert!(!or_err.contains(opaque_or), "opaque token leaked in last_error: {or_err}");
        assert!(!log_buf.contents().contains(opaque_or), "opaque token leaked in captured logs");

        // 3. Failed Anthropic page (with group_by[]=... in request URL) -> NO ?, &, = in last_error! (Fable #7)
        let ant_err_stub = spawn_stub(Router::new().route(
            "/v1/organizations/cost_report",
            get(|| async { (StatusCode::BAD_GATEWAY, "upstream bad gateway") }),
        ))
        .await;
        ep.set_loopback_override(SourceId::Anthropic, &ant_err_stub)
            .unwrap();
        assert_eq!(
            run_once(
                &mut col_store,
                &http,
                &cfg_missing,
                &ep,
                &FixedClock(parse_rfc3339("2026-12-28T01:02:00Z").unwrap()),
                test_runner_opts(),
                SourceId::Anthropic,
                &cancel,
            )
            .await
            .unwrap(),
            RunOutcome::Failed
        );
        let ant_last_err: String = owner
            .query_one(
                "SELECT last_error FROM activity.source WHERE id = 'anthropic'",
                &[],
            )
            .await
            .unwrap()
            .get(0);
        assert!(!ant_last_err.contains('?'), "query char '?' in last_error: {ant_last_err}");
        assert!(!ant_last_err.contains('&'), "query char '&' in last_error: {ant_last_err}");
        assert!(!ant_last_err.contains('='), "query char '=' in last_error: {ant_last_err}");

        // 4. Prior-good complete day + non-null cursor + data_as_of survive:
        //    (a) page-2 500 failure, (b) has_more without next_page, (c) missing bucket, (d) credential loss (0 reqs).
        let oai_mode = Arc::new(AtomicUsize::new(0));
        let om_c = oai_mode.clone();
        let oai_hits = Arc::new(AtomicUsize::new(0));
        let oh_c = oai_hits.clone();
        let oai_stub = spawn_stub(
            Router::new()
                .route(
                    "/v1/organization/costs",
                    get(move |Query(q): Query<HashMap<String, String>>| {
                        let m = om_c.load(Ordering::SeqCst);
                        let h = oh_c.clone();
                        async move {
                            h.fetch_add(1, Ordering::SeqCst);
                            let st: i64 = q.get("start_time").unwrap().parse().unwrap();
                            let en: i64 = q.get("end_time").unwrap().parse().unwrap();
                            let start = time::OffsetDateTime::from_unix_timestamp(st).unwrap().date();
                            let end = sub_days(
                                time::OffsetDateTime::from_unix_timestamp(en).unwrap().date(),
                                1,
                            );
                            match m {
                                // Mode 0: valid complete window with 27 Dec = 5.00, 28 Dec = empty (open 0.00).
                                0 => {
                                    let mut data = Vec::new();
                                    for d in date_range_inclusive(start, end) {
                                        let res = if format_date(d) == "2026-12-27" {
                                            serde_json::json!([{"amount":{"value":5.00,"currency":"usd"},"line_item":"gpt-5, input"}])
                                        } else {
                                            serde_json::json!([])
                                        };
                                        data.push(serde_json::json!({"start_time": start_of_utc_day(d).unix_timestamp(), "results": res}));
                                    }
                                    (StatusCode::OK, serde_json::to_string(&serde_json::json!({"data": data, "has_more": false})).unwrap()).into_response()
                                }
                                // Mode 1: page 2 fails with 500.
                                1 => {
                                    if q.get("page").map(String::as_str) == Some("p2") {
                                        (StatusCode::INTERNAL_SERVER_ERROR, "page 2 died").into_response()
                                    } else {
                                        (StatusCode::OK, r#"{"has_more":true,"next_page":"p2","data":[]}"#).into_response()
                                    }
                                }
                                // Mode 2: has_more: true without next_page (Astra #3, Fable #4).
                                2 => (StatusCode::OK, r#"{"has_more":true,"data":[]}"#).into_response(),
                                // Mode 3: omits 27 Dec bucket (only returns 28 Dec).
                                _ => {
                                    let d28 = start_of_utc_day(parse_date("2026-12-28").unwrap()).unix_timestamp();
                                    (StatusCode::OK, format!(r#"{{"has_more":false,"data":[{{"start_time":{d28},"results":[]}}]}}"#)).into_response()
                                }
                            }
                        }
                    }),
                )
                .route("/v1/organization/usage/completions", get(openai_empty_usage))
                .route("/v1/organization/usage/embeddings", get(openai_empty_usage)),
        )
        .await;
        ep.set_loopback_override(SourceId::OpenAi, &oai_stub).unwrap();

        // Seed prior cursor on 2026-12-26 so initial run fetches just 2026-12-26..=2026-12-28.
        owner
            .execute(
                "UPDATE activity.source SET last_success_at = '2026-12-27T01:02:00Z', cursor = '{\"last_day\":\"2026-12-26\"}', covered_through = '2026-12-26' WHERE id = 'openai'",
                &[],
            )
            .await
            .unwrap();
        let t_ok = parse_rfc3339("2026-12-28T01:02:00Z").unwrap();
        assert_eq!(
            run_once(&mut col_store, &http, &cfg_missing, &ep, &FixedClock(t_ok), test_runner_opts(), SourceId::OpenAi, &cancel)
                .await
                .unwrap(),
            RunOutcome::Succeeded
        );
        let good_row = col_store.load_source(SourceId::OpenAi).await.unwrap();
        assert!(good_row.cursor.is_some());
        assert_eq!(good_row.last_success_at, Some(t_ok));

        // Verify explicit 0.00 on open 28 Dec was stored in DB (Fable #12).
        let open_zero: String = owner
            .query_one(
                "SELECT value::text FROM activity.observation WHERE source = 'openai' AND day = '2026-12-28' AND metric = 'cost'",
                &[],
            )
            .await
            .unwrap()
            .get(0);
        assert_eq!(open_zero, "0.00");

        // Isolated gap day 2026-12-10 has NO coverage row and stays without coverage (Fable #12).
        let gap_cov: i64 = owner
            .query_one(
                "SELECT count(*) FROM activity.coverage WHERE source = 'openai' AND day = '2026-12-10'",
                &[],
            )
            .await
            .unwrap()
            .get(0);
        assert_eq!(gap_cov, 0);

        let good_state = stored_state(&owner, "openai").await;
        assert!(good_state.len() > 5);

        // (a) Page-2 failure preserves cursor, data_as_of, covered_through, and 27 Dec = 5.00.
        oai_mode.store(1, Ordering::SeqCst);
        let t_p2 = parse_rfc3339("2026-12-28T02:02:00Z").unwrap();
        assert_eq!(
            run_once(&mut col_store, &http, &cfg_missing, &ep, &FixedClock(t_p2), test_runner_opts(), SourceId::OpenAi, &cancel)
                .await
                .unwrap(),
            RunOutcome::Failed
        );
        let after_p2 = col_store.load_source(SourceId::OpenAi).await.unwrap();
        assert_eq!(after_p2.cursor, good_row.cursor);
        assert_eq!(after_p2.data_as_of, good_row.data_as_of);
        assert_eq!(after_p2.covered_through, good_row.covered_through);
        assert_eq!(stored_state(&owner, "openai").await, good_state);

        // (b) has_more without next_page -> Parse failure, 27 Dec = 5.00 and cursor untouched!
        oai_mode.store(2, Ordering::SeqCst);
        assert_eq!(
            run_once(&mut col_store, &http, &cfg_missing, &ep, &FixedClock(t_p2), test_runner_opts(), SourceId::OpenAi, &cancel)
                .await
                .unwrap(),
            RunOutcome::Failed
        );
        let val_27: String = owner
            .query_one(
                "SELECT value::text FROM activity.observation WHERE source = 'openai' AND entity = 'gpt-5' AND day = '2026-12-27'",
                &[],
            )
            .await
            .unwrap()
            .get(0);
        assert_eq!(val_27, "5.00");

        // (c) Missing 27 Dec bucket -> Incomplete outcome, existing `complete` 27 Dec = 5.00 SURVIVES!
        oai_mode.store(3, Ordering::SeqCst);
        assert_eq!(
            run_once(&mut col_store, &http, &cfg_missing, &ep, &FixedClock(t_p2), test_runner_opts(), SourceId::OpenAi, &cancel)
                .await
                .unwrap(),
            RunOutcome::Incomplete
        );
        let val_27_still: String = owner
            .query_one(
                "SELECT value::text FROM activity.observation WHERE source = 'openai' AND entity = 'gpt-5' AND day = '2026-12-27'",
                &[],
            )
            .await
            .unwrap()
            .get(0);
        assert_eq!(val_27_still, "5.00");

        let before_write_failure = stored_state(&owner, "openai").await;

        // (d) Write failure after successful fetch records failure + next_attempt_at so next tick sends 0 reqs! (Fable #3)
        oai_mode.store(0, Ordering::SeqCst);
        owner
            .batch_execute(
                "CREATE OR REPLACE FUNCTION activity.fail_openai_write() RETURNS trigger LANGUAGE plpgsql AS $$
                 BEGIN IF NEW.source = 'openai' AND NEW.day = '2026-12-28' THEN RAISE EXCEPTION 'simulated constraint violation' USING ERRCODE = '23514'; END IF; RETURN NEW; END; $$;
                 CREATE TRIGGER trg_fail_oai BEFORE INSERT ON activity.observation FOR EACH ROW EXECUTE FUNCTION activity.fail_openai_write();",
            )
            .await
            .unwrap();
        let t_wfail = parse_rfc3339("2026-12-28T03:02:00Z").unwrap();
        assert_eq!(
            run_once(&mut col_store, &http, &cfg_missing, &ep, &FixedClock(t_wfail), test_runner_opts(), SourceId::OpenAi, &cancel)
                .await
                .unwrap(),
            RunOutcome::Failed
        );
        // The earlier days of the batch were already replaced inside the transaction: all undone.
        assert_eq!(stored_state(&owner, "openai").await, before_write_failure);
        let after_wfail = col_store.load_source(SourceId::OpenAi).await.unwrap();
        assert_eq!(after_wfail.last_failure_at, Some(t_wfail));
        assert!(after_wfail.next_attempt_at.unwrap() > t_wfail + time::Duration::seconds(60));
        // Next 60 s tick MUST NOT select openai as due (0 requests!).
        let due_60s = due_sources(&[after_wfail], t_wfail + time::Duration::seconds(60));
        assert!(!due_60s.contains(&SourceId::OpenAi));
        owner
            .batch_execute("DROP TRIGGER trg_fail_oai ON activity.observation; DROP FUNCTION activity.fail_openai_write();")
            .await
            .unwrap();

        // (e) Credential loss after activation -> auth failure with ZERO HTTP requests! (Fable #12)
        fs::remove_file(dir.path().join("openai")).unwrap();
        let hits_before_loss = oai_hits.load(Ordering::SeqCst);
        assert_eq!(
            run_once(&mut col_store, &http, &cfg_missing, &ep, &FixedClock(t_wfail), test_runner_opts(), SourceId::OpenAi, &cancel)
                .await
                .unwrap(),
            RunOutcome::Failed
        );
        assert_eq!(
            oai_hits.load(Ordering::SeqCst),
            hits_before_loss,
            "credential loss must send ZERO HTTP requests"
        );

        // 5. Concurrent sync-config adding a repo mid-fetch -> commit aborted with StoreError::StaleConfig! (Astra #4)
        let gh_tok = write_secret(&dir, "gh_conc", "opaque_gh_conc_secret");
        let gh_v1 = format!(
            "[github]\nenabled = true\nactor = \"fixture\"\n[[github.owner]]\nlogin = \"fixture\"\ntoken_file = \"{gh_tok}\"\nrepos = [\"penatia\"]\n"
        );
        let gh_v2 = format!(
            "[github]\nenabled = true\nactor = \"fixture\"\n[[github.owner]]\nlogin = \"fixture\"\ntoken_file = \"{gh_tok}\"\nrepos = [\"penatia\", \"newrepo\"]\n"
        );
        let cfg_v1 = InsightsConfig::parse_and_validate(&gh_v1).unwrap().0;
        let cfg_v2 = InsightsConfig::parse_and_validate(&gh_v2).unwrap().0;
        cfg_store
            .sync_config(&cfg_v1, parse_rfc3339("2025-12-01T00:00:00Z").unwrap())
            .await
            .unwrap();
        owner
            .execute(
                "UPDATE activity.source SET last_success_at = '2026-12-27T01:05:00Z', cursor = '{\"last_day\":\"2026-12-27\"}', covered_through = '2026-12-27' WHERE id = 'github'",
                &[],
            )
            .await
            .unwrap();

        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let ent_c = entered.clone();
        let rel_c = release.clone();
        let blocked_once = Arc::new(AtomicBool::new(false));
        let bo_c = blocked_once.clone();
        let gh_conc_stub = spawn_stub(
            Router::new()
                .route(
                    "/repos/fixture/penatia/commits",
                    get(move || {
                        let e = ent_c.clone();
                        let r = rel_c.clone();
                        let b = bo_c.clone();
                        async move {
                            if !b.swap(true, Ordering::SeqCst) {
                                e.notify_one();
                                r.notified().await;
                            }
                            "[]"
                        }
                    }),
                )
                .route("/repos/fixture/penatia/pulls", get(|| async { "[]" }))
                .route(
                    "/repos/fixture/penatia/actions/runs",
                    get(|| async { r#"{"total_count":0,"incomplete_results":false,"workflow_runs":[]}"# }),
                ),
        )
        .await;
        ep.set_loopback_override(SourceId::Github, &gh_conc_stub).unwrap();

        let col_url_conc = db.collector_url();
        let ep_conc = ep.clone();
        let cfg_v1_c = cfg_v1.clone();
        let cancel_c = cancel.clone();
        let fetch_task = tokio::spawn(async move {
            let mut cs = CollectorStore::connect(&col_url_conc, fast_startup())
                .await
                .unwrap();
            let h = build_offline_client(Duration::from_secs(5)).unwrap();
            run_once(
                &mut cs,
                &h,
                &cfg_v1_c,
                &ep_conc,
                &FixedClock(parse_rfc3339("2026-12-28T01:05:00Z").unwrap()),
                test_runner_opts(),
                SourceId::Github,
                &cancel_c,
            )
            .await
        });

        entered.notified().await;
        // Concurrently sync v2 adding `fixture/newrepo` while fetch_task is mid-fetch!
        cfg_store
            .sync_config(&cfg_v2, parse_rfc3339("2026-12-28T01:04:00Z").unwrap())
            .await
            .unwrap();
        release.notify_one();

        let fetch_res = fetch_task.await.unwrap();
        assert!(
            matches!(fetch_res, Err(StoreError::StaleConfig(_))),
            "concurrent repo addition must abort commit with StaleConfig, got {fetch_res:?}"
        );
        // StaleConfig refusal must also be visibly recorded in activity.source (R2-4).
        let stale_row = col_store.load_source(SourceId::Github).await.unwrap();
        assert!(
            stale_row.last_failure_at.is_some(),
            "StaleConfig refusal must record last_failure_at in activity.source"
        );
        let stale_last_err: Option<String> = owner
            .query_one("SELECT last_error FROM activity.source WHERE id = 'github'", &[])
            .await
            .unwrap()
            .get(0);
        assert!(
            stale_last_err.as_deref().is_some_and(|e| e.contains("changed")),
            "StaleConfig refusal must record a clear last_error in activity.source, got: {stale_last_err:?}"
        );

        // Stale v1 config invoked AFTER v2 sync must also be refused before fetching!
        let stale_err = run_once(
            &mut col_store,
            &http,
            &cfg_v1,
            &ep,
            &FixedClock(parse_rfc3339("2026-12-28T01:05:00Z").unwrap()),
            test_runner_opts(),
            SourceId::Github,
            &cancel,
        )
        .await;
        assert!(matches!(stale_err, Err(StoreError::StaleConfig(_))));

        // `added_at` is written on insert only (§6.2 step 4): showing a hidden repository again
        // keeps it, and the hidden interval is repaired with an explicit backfill.
        cfg_store
            .sync_config(&cfg_v1, parse_rfc3339("2026-12-28T02:00:00Z").unwrap())
            .await
            .unwrap();
        let hidden_flag: bool = owner
            .query_one("SELECT hidden FROM activity.repo WHERE id = 'fixture/newrepo'", &[])
            .await
            .unwrap()
            .get(0);
        assert!(hidden_flag);
        cfg_store
            .sync_config(&cfg_v2, parse_rfc3339("2026-12-28T05:00:00Z").unwrap())
            .await
            .unwrap();
        let readded_at: String = owner
            .query_one(
                "SELECT to_char(added_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"') FROM activity.repo WHERE id = 'fixture/newrepo'",
                &[],
            )
            .await
            .unwrap()
            .get(0);
        assert_eq!(readded_at, "2026-12-28T01:04:00Z");
        assert_eq!(
            text(&owner, "SELECT hidden::text FROM activity.repo WHERE id = 'fixture/newrepo'")
                .await
                .as_deref(),
            Some("false")
        );
    })
    .await;
}

#[tokio::test]
async fn backfill_scoped_checkpoints_downtime_catchup_and_bounded_stale_repo_refetch() {
    with_test_db("progress", true, |db, _ctl| async move {
        let dir = TempDir::new().unwrap();
        let http = build_offline_client(Duration::from_secs(5)).unwrap();
        let (_tx, cancel) = watch::channel(false);
        let mut cfg_store = ConfigStore::connect(&db.config_url(), fast_startup())
            .await
            .unwrap();
        let mut col_store = CollectorStore::connect(&db.collector_url(), fast_startup())
            .await
            .unwrap();
        let owner = db.connect_owner().await;

        let gh_tok = write_secret(&dir, "gh_bf", "opaque_gh_bf_secret");
        let gh_v1 = format!(
            "[github]\nenabled = true\nactor = \"fixture\"\n[[github.owner]]\nlogin = \"fixture\"\ntoken_file = \"{gh_tok}\"\nrepos = [\"penatia\"]\n[fx]\nenabled = true\n"
        );
        let cfg1 = InsightsConfig::parse_and_validate(&gh_v1).unwrap().0;
        cfg_store
            .sync_config(&cfg1, parse_rfc3339("2025-12-01T00:00:00Z").unwrap())
            .await
            .unwrap();

        // 1. Backfill incomplete first chunk stops immediately and does NOT advance past uncertified day (Astra #6).
        let fail_mode = Arc::new(AtomicUsize::new(0));
        let fm_c = fail_mode.clone();
        let seen_chunks = Arc::new(Mutex::new(Vec::<String>::new()));
        let sc_c = seen_chunks.clone();
        let gh_bf_stub = spawn_stub(
            Router::new()
                .route(
                    "/repos/fixture/{repo}/commits",
                    get(move |Query(q): Query<HashMap<String, String>>| {
                        let m = fm_c.load(Ordering::SeqCst);
                        let sc = sc_c.clone();
                        async move {
                            let since = q.get("since").cloned().unwrap_or_default();
                            sc.lock().unwrap().push(since.clone());
                            // Mode 2: 429 on chunk 2 (starting 2026-11-08)
                            if m == 2 && since.starts_with("2026-11-08") {
                                return (StatusCode::TOO_MANY_REQUESTS, [("Retry-After", "120")], "rate limited").into_response();
                            }
                            (StatusCode::OK, "[]").into_response()
                        }
                    }),
                )
                .route("/repos/fixture/{repo}/pulls", get(|| async { "[]" }))
                .route(
                    "/repos/fixture/{repo}/actions/runs",
                    get({
                        let fm2 = fail_mode.clone();
                        move || {
                            let m = fm2.load(Ordering::SeqCst);
                            async move {
                                if m == 1 {
                                    // Incomplete first chunk!
                                    r#"{"total_count":1500,"incomplete_results":true,"workflow_runs":[]}"#
                                } else {
                                    r#"{"total_count":0,"incomplete_results":false,"workflow_runs":[]}"#
                                }
                            }
                        }
                    }),
                ),
        )
        .await;
        let mut ep = ProviderEndpoints::offline_unconfigured();
        ep.set_loopback_override(SourceId::Github, &gh_bf_stub).unwrap();

        let clock = FixedClock(parse_rfc3339("2026-12-28T01:05:00Z").unwrap());
        fail_mode.store(1, Ordering::SeqCst);
        let inc_res = run_backfill(
            &mut col_store,
            &http,
            &cfg1,
            &ep,
            &clock,
            test_runner_opts(),
            SourceId::Github,
            parse_date("2026-11-01").unwrap(),
            parse_date("2026-11-20").unwrap(),
            &cancel,
        )
        .await;
        assert!(matches!(inc_res, Err(StoreError::Incomplete(_))));
        assert_eq!(
            seen_chunks.lock().unwrap().len(),
            1,
            "backfill must stop at first incomplete chunk without advancing to chunk 2"
        );

        // 2. Backfill fails with 429 on chunk 2 -> preserves chunk 1 checkpoint; restart resumes at chunk 2 and clears cursor on finish!
        seen_chunks.lock().unwrap().clear();
        fail_mode.store(2, Ordering::SeqCst);
        let rl_res = run_backfill(
            &mut col_store,
            &http,
            &cfg1,
            &ep,
            &clock,
            test_runner_opts(),
            SourceId::Github,
            parse_date("2026-11-01").unwrap(),
            parse_date("2026-11-20").unwrap(),
            &cancel,
        )
        .await;
        assert!(rl_res.is_err());
        let mid_row = col_store.load_source(SourceId::Github).await.unwrap();
        assert_eq!(
            mid_row.backfill_cursor.as_ref().unwrap()["last_day"],
            "2026-11-07"
        );

        // Resume same range: must skip chunk 1 (already checkpointed) and finish chunks 2 & 3, clearing backfill_cursor!
        seen_chunks.lock().unwrap().clear();
        fail_mode.store(0, Ordering::SeqCst);
        run_backfill(
            &mut col_store,
            &http,
            &cfg1,
            &ep,
            &clock,
            test_runner_opts(),
            SourceId::Github,
            parse_date("2026-11-01").unwrap(),
            parse_date("2026-11-20").unwrap(),
            &cancel,
        )
        .await
        .unwrap();
        let resumed = seen_chunks.lock().unwrap().clone();
        assert!(
            !resumed.iter().any(|s| s.starts_with("2026-11-01")),
            "resumed backfill should skip already completed chunk 1"
        );
        assert!(resumed.iter().any(|s| s.starts_with("2026-11-08")));
        assert!(
            col_store
                .load_source(SourceId::Github)
                .await
                .unwrap()
                .backfill_cursor
                .is_none(),
            "finished backfill must clear backfill_cursor to NULL"
        );

        // 3. Wider second request does NOT skip prefix even if an old cursor lies inside range (Fable #10, Astra #6).
        owner
            .execute(
                "UPDATE activity.source SET backfill_cursor = '{\"from\":\"2026-01-01\",\"to\":\"2026-06-30\",\"last_day\":\"2026-06-30\"}' WHERE id = 'github'",
                &[],
            )
            .await
            .unwrap();
        seen_chunks.lock().unwrap().clear();
        run_backfill(
            &mut col_store,
            &http,
            &cfg1,
            &ep,
            &clock,
            test_runner_opts(),
            SourceId::Github,
            parse_date("2026-06-25").unwrap(),
            parse_date("2026-07-05").unwrap(),
            &cancel,
        )
        .await
        .unwrap();
        assert!(
            seen_chunks
                .lock()
                .unwrap()
                .iter()
                .any(|s| s.starts_with("2026-06-25")),
            "wider/different range must NOT skip prefix before old cursor"
        );

        // 4. Downtime longer than re-fetch window (live cursor 20 days old) catches up via live cursor! (Astra #6)
        owner
            .execute(
                "UPDATE activity.source SET last_success_at = '2026-12-08T01:05:00Z', cursor = '{\"last_day\":\"2026-12-08\"}', covered_through = '2026-12-08' WHERE id = 'github'",
                &[],
            )
            .await
            .unwrap();
        seen_chunks.lock().unwrap().clear();
        assert_eq!(
            run_once(&mut col_store, &http, &cfg1, &ep, &clock, test_runner_opts(), SourceId::Github, &cancel)
                .await
                .unwrap(),
            RunOutcome::Succeeded
        );
        assert!(
            seen_chunks
                .lock()
                .unwrap()
                .iter()
                .any(|s| s.starts_with("2026-12-09")),
            "live run must resume from cursor.last_day + 1 after downtime longer than refetch_days"
        );

        // 5. Bounded stale-repo catch-up with 15 stale days (>7 per run!) + isolated gap day untouched (Fable #11).
        owner
            .batch_execute(
                "TRUNCATE activity.coverage, activity.observation;
                 INSERT INTO activity.coverage (source, day, state, reason, fetched_at)
                 SELECT 'github', g::date, 'complete', NULL, '2026-12-20T01:05:00Z'
                 FROM generate_series('2026-12-01'::date, '2026-12-16'::date, interval '1 day') AS g
                 WHERE g::date <> '2026-12-05'::date; -- 15 stale days, 2026-12-05 is an isolated gap day!
                 UPDATE activity.source SET cursor = '{\"last_day\":\"2026-12-27\"}', covered_through = '2026-12-27' WHERE id = 'github';",
            )
            .await
            .unwrap();
        let gh_v2 = format!(
            "[github]\nenabled = true\nactor = \"fixture\"\n[[github.owner]]\nlogin = \"fixture\"\ntoken_file = \"{gh_tok}\"\nrepos = [\"penatia\", \"newrepo\"]\n[fx]\nenabled = true\n"
        );
        let cfg2 = InsightsConfig::parse_and_validate(&gh_v2).unwrap().0;
        cfg_store
            .sync_config(&cfg2, parse_rfc3339("2026-12-28T01:00:00Z").unwrap())
            .await
            .unwrap();
        assert_eq!(col_store.stale_github_days_for_new_repos().await.unwrap().len(), 15);

        // Run 1: commits live window + oldest 7 stale days -> 8 stale days remain!
        run_once(&mut col_store, &http, &cfg2, &ep, &clock, test_runner_opts(), SourceId::Github, &cancel)
            .await
            .unwrap();
        assert_eq!(col_store.stale_github_days_for_new_repos().await.unwrap().len(), 8);
        // Isolated gap day 2026-12-05 MUST still have NO coverage row!
        let gap_c: i64 = owner
            .query_one("SELECT count(*) FROM activity.coverage WHERE source = 'github' AND day = '2026-12-05'", &[])
            .await
            .unwrap()
            .get(0);
        assert_eq!(gap_c, 0);

        // Run 2: catches up next 7 -> 1 stale day remains!
        run_once(&mut col_store, &http, &cfg2, &ep, &clock, test_runner_opts(), SourceId::Github, &cancel)
            .await
            .unwrap();
        assert_eq!(col_store.stale_github_days_for_new_repos().await.unwrap().len(), 1);

        // Run 3: finishes last stale day -> 0 remain!
        run_once(&mut col_store, &http, &cfg2, &ep, &clock, test_runner_opts(), SourceId::Github, &cancel)
            .await
            .unwrap();
        assert_eq!(col_store.stale_github_days_for_new_repos().await.unwrap().len(), 0);
    })
    .await;
}

#[tokio::test]
async fn market_rollover_removed_fx_rate_and_non_default_offset() {
    with_test_db("market", true, |db, _ctl| async move {
        let http = build_offline_client(Duration::from_secs(5)).unwrap();
        let (_tx, cancel) = watch::channel(false);
        let mut cfg_store = ConfigStore::connect(&db.config_url(), fast_startup())
            .await
            .unwrap();
        let mut col_store = CollectorStore::connect(&db.collector_url(), fast_startup())
            .await
            .unwrap();
        let owner = db.connect_owner().await;

        let cfg_toml = r#"
local_utc_offset = "-05:00"

[fx]
enabled = true

[coingecko]
enabled = true

[[account]]
id = "c"
name = "Crypto"
sort = 1

[[holding]]
id = "eth"
account_id = "c"
name = "ETH"
class = "crypto"
ccy = "USD"
liquid = true
kind = "market"
symbol = "ethereum"
price_source = "coingecko"
sort = 1
opened_on = "2026-12-20"

[[position]]
holding_id = "eth"
as_of = "2026-12-20"
quantity = "2"
"#;
        let cfg = InsightsConfig::parse_and_validate(cfg_toml).unwrap().0;
        cfg_store
            .sync_config(&cfg, parse_rfc3339("2026-12-20T00:00:00Z").unwrap())
            .await
            .unwrap();

        // 1. CoinGecko rollover: day 1 leaves 2026-12-27 partial/open; day 2 closes 2026-12-27 to complete! (Astra #11)
        let cg_stub = spawn_stub(
            Router::new()
                .route("/api/v3/simple/price", get(|| async { r#"{"ethereum":{"usd":1522.92}}"# }))
                .route(
                    "/api/v3/coins/ethereum/market_chart/range",
                    get(|| async {
                        let ts_ms = (start_of_utc_day(parse_date("2026-12-27").unwrap()).unix_timestamp() + 18 * 3600) * 1000;
                        format!(r#"{{"prices":[[{ts_ms}, 1525.42]]}}"#)
                    }),
                ),
        )
        .await;
        let mut ep = ProviderEndpoints::offline_unconfigured();
        ep.set_loopback_override(SourceId::CoinGecko, &cg_stub).unwrap();

        // Day 1: 2026-12-27T12:00:00Z = 2026-12-27 07:00 EST (-05:00).
        assert_eq!(
            run_once(
                &mut col_store,
                &http,
                &cfg,
                &ep,
                &FixedClock(parse_rfc3339("2026-12-27T12:00:00Z").unwrap()),
                test_runner_opts(),
                SourceId::CoinGecko,
                &cancel,
            )
            .await
            .unwrap(),
            RunOutcome::Succeeded
        );
        // Verify non-default -05:00 offset anchored next_attempt_at to 2026-12-28T12:00:00Z (07:00 EST)!
        let cg_row = col_store.load_source(SourceId::CoinGecko).await.unwrap();
        assert_eq!(
            cg_row.next_attempt_at,
            Some(parse_rfc3339("2026-12-28T12:00:00Z").unwrap())
        );

        // Day 2: 2026-12-28T12:00:00Z -> closes 2026-12-27 to `complete` with real price 1525.42!
        assert_eq!(
            run_once(
                &mut col_store,
                &http,
                &cfg,
                &ep,
                &FixedClock(parse_rfc3339("2026-12-28T12:00:00Z").unwrap()),
                test_runner_opts(),
                SourceId::CoinGecko,
                &cancel,
            )
            .await
            .unwrap(),
            RunOutcome::Succeeded
        );
        let d27_state: String = owner
            .query_one("SELECT state FROM activity.coverage WHERE source = 'coingecko' AND day = '2026-12-27'", &[])
            .await
            .unwrap()
            .get(0);
        assert_eq!(d27_state, "complete", "yesterday's open CoinGecko row must close to complete on rollover");

        // 2. Removed earlier FX rate triggers snapshot rebuild from the deleted day! (Astra #11)
        let fx_mode = Arc::new(AtomicUsize::new(0));
        let fxm_c = fx_mode.clone();
        let fx_stub = spawn_stub(Router::new().route(
            "/v1/{range}",
            get(move || {
                let m = fxm_c.load(Ordering::SeqCst);
                async move {
                    if m == 0 {
                        r#"{"base":"USD","rates":{"2026-12-23":{"SGD":1.30000},"2026-12-24":{"SGD":1.35000}}}"#
                    } else {
                        // 24 Dec rate was corrected/removed; only 23 Dec remains!
                        r#"{"base":"USD","rates":{"2026-12-23":{"SGD":1.30000}}}"#
                    }
                }
            }),
        ))
        .await;
        ep.set_loopback_override(SourceId::Fx, &fx_stub).unwrap();
        owner
            .execute(
                "UPDATE activity.source SET last_success_at = '2026-12-27T11:30:00Z', cursor = '{\"last_day\":\"2026-12-27\"}', covered_through = '2026-12-27' WHERE id = 'fx'",
                &[],
            )
            .await
            .unwrap();
        let fx_clock = FixedClock(parse_rfc3339("2026-12-28T11:30:00Z").unwrap());
        run_once(&mut col_store, &http, &cfg, &ep, &fx_clock, test_runner_opts(), SourceId::Fx, &cancel)
            .await
            .unwrap();
        let fx_before: String = owner
            .query_one("SELECT round(usd_sgd, 5)::text FROM wealth.snapshot WHERE day = '2026-12-28' AND holding_id = 'eth'", &[])
            .await
            .unwrap()
            .get(0);
        assert_eq!(fx_before, "1.35000");

        // Now remove 24 Dec rate: snapshot MUST rebuild from 24 Dec and switch to 1.30000 (23 Dec)!
        fx_mode.store(1, Ordering::SeqCst);
        run_once(&mut col_store, &http, &cfg, &ep, &fx_clock, test_runner_opts(), SourceId::Fx, &cancel)
            .await
            .unwrap();
        let fx_after: String = owner
            .query_one("SELECT round(usd_sgd, 5)::text FROM wealth.snapshot WHERE day = '2026-12-28' AND holding_id = 'eth'", &[])
            .await
            .unwrap()
            .get(0);
        assert_eq!(fx_after, "1.30000", "deleted FX rate must trigger wealth snapshot rebuild");
    })
    .await;
}

#[tokio::test]
async fn startup_pre_connect_role_rejection_no_url_in_logs_and_cli_checks() {
    with_test_db("startup", false, |db, ctl| async move {
        // 1. Pre-connect role rejection: bind raw TCP listener and prove ZERO connections accepted! (Astra #5)
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let accepted = Arc::new(AtomicUsize::new(0));
        let acc_c = accepted.clone();
        let accept_task = tokio::spawn(async move {
            while let Ok((_sock, _)) = listener.accept().await {
                acc_c.fetch_add(1, Ordering::SeqCst);
            }
        });
        let owner_probe_url =
            format!("postgres://penatia:secret_owner_pw@127.0.0.1:{port}/penatia");
        let err = CollectorStore::connect(&owner_probe_url, fast_startup())
            .await
            .err()
            .expect("owner role must be rejected before TCP connect");
        assert!(matches!(err, StoreError::WrongRole { .. }));
        assert_eq!(
            accepted.load(Ordering::SeqCst),
            0,
            "wrong role must be rejected BEFORE any TCP connection"
        );
        accept_task.abort();

        // 2. Empty password / empty URL rejected immediately.
        assert!(validate_database_url("", "PENATIA_INSIGHTS_DATABASE_URL").is_err());
        assert!(
            validate_database_url(
                "postgres://insights_collector@127.0.0.1:15439/db",
                "PENATIA_INSIGHTS_DATABASE_URL"
            )
            .is_err()
        );
        assert!(
            validate_database_url(
                "postgres://insights_collector:@127.0.0.1:15439/db",
                "PENATIA_INSIGHTS_DATABASE_URL"
            )
            .is_err()
        );

        // 3. Startup logs NEVER print DB URL or password (Astra #5).
        let log_buf = LogBuffer::default();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(log_buf.clone())
            .without_time()
            .finish();
        let _guard = tracing::subscriber::set_default(subscriber);

        let owner = db.connect_owner().await;
        owner.batch_execute(INSIGHTS_MIGRATION).await.unwrap();
        ctl.disable_all_logins().await.unwrap();
        let nologin_err = CollectorStore::connect(&db.collector_url(), fast_startup())
            .await
            .err()
            .expect("NOLOGIN must fail");
        assert!(matches!(nologin_err, StoreError::StartupTimeout { .. }));
        let logs = log_buf.contents();
        assert!(
            !logs.contains("postgres://"),
            "DB URL leaked in startup logs: {logs}"
        );
        assert!(
            !logs.contains(COLLECTOR_PW),
            "DB password leaked in startup logs: {logs}"
        );

        // 4. Wrong password & wrong Insights role.
        ctl.enable_test_logins().await;
        let wrong_pw = "SUPER_WRONG_PW_NEVER_LOG";
        let bad_pw_err = CollectorStore::connect(
            &role_url(&db.owner_url, "insights_collector", wrong_pw),
            fast_startup(),
        )
        .await
        .err()
        .unwrap();
        assert!(!bad_pw_err.to_string().contains(wrong_pw));
        assert!(!log_buf.contents().contains(wrong_pw));

        assert!(matches!(
            CollectorStore::connect(&db.config_url(), fast_startup())
                .await
                .err()
                .unwrap(),
            StoreError::WrongRole { .. }
        ));

        // 5. CLI checks: missing settings fail cleanly AND `rebuild-snapshots` works WITHOUT `--config` (Fable #18).
        let bin = env!("CARGO_BIN_EXE_penatia-insights-collector");
        let missing_cfg = Command::new(bin)
            .args(["check-config"])
            .env_remove("PENATIA_INSIGHTS_CONFIG")
            .output()
            .unwrap();
        assert!(!missing_cfg.status.success());

        let rebuild_ok = Command::new(bin)
            .args([
                "rebuild-snapshots",
                "--from",
                "2026-12-27",
                "--to",
                "2026-12-28",
            ])
            .env("PENATIA_INSIGHTS_DATABASE_URL", db.collector_url())
            .env_remove("PENATIA_INSIGHTS_CONFIG")
            .output()
            .unwrap();
        assert!(
            rebuild_ok.status.success(),
            "rebuild-snapshots must NOT require --config; stderr: {}",
            String::from_utf8_lossy(&rebuild_ok.stderr)
        );
    })
    .await;
}

async fn run_cmd(
    bin: std::path::PathBuf,
    args: Vec<String>,
    envs: Vec<(String, String)>,
) -> std::process::Output {
    tokio::task::spawn_blocking(move || {
        let mut cmd = Command::new(bin);
        cmd.args(&args);
        for (k, v) in &envs {
            cmd.env(k, v);
        }
        cmd.output().unwrap()
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn fresh_install_depths_and_testbed_binary_section8_replay() {
    // Part A: Fresh-install automatic initial collection depths on a separate empty DB (Astra #7, Fable #9).
    with_test_db("fresh", true, |db, _ctl| async move {
        let dir = TempDir::new().unwrap();
        let cfg_path = dir.path().join("insights.toml");
        fs::write(&cfg_path, fixture_config_toml(&dir, true)).unwrap();
        let (cfg, _) = InsightsConfig::load_file(&cfg_path).unwrap();

        let ds = Arc::new(common::fixture_gen::FixtureDataset::generate());
        let stub = spawn_stub(common::fixture_gen::build_section8_router(ds.clone())).await;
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
            ep.set_loopback_override(src, &stub).unwrap();
        }

        let mut cfg_store = ConfigStore::connect(&db.config_url(), fast_startup())
            .await
            .unwrap();
        cfg_store
            .sync_config(&cfg, parse_rfc3339("2025-12-01T00:00:00Z").unwrap())
            .await
            .unwrap();
        let mut col_store = CollectorStore::connect(&db.collector_url(), fast_startup())
            .await
            .unwrap();
        let http = build_offline_client(Duration::from_secs(10)).unwrap();
        let (_tx, cancel) = watch::channel(false);

        for (src, at) in [
            (SourceId::Github, "2026-12-28T01:05:00Z"),
            (SourceId::Anthropic, "2026-12-28T01:02:00Z"),
            (SourceId::OpenRouter, "2026-12-28T01:00:00Z"),
            (SourceId::Aws, "2026-12-28T01:00:00Z"),
            (SourceId::CoinGecko, "2026-12-27T23:00:00Z"),
        ] {
            let out = run_once(
                &mut col_store,
                &http,
                &cfg,
                &ep,
                &FixedClock(parse_rfc3339(at).unwrap()),
                test_runner_opts(),
                src,
                &cancel,
            )
            .await
            .unwrap();
            assert_eq!(out, RunOutcome::Succeeded, "fresh install failed for {src}");
        }

        let owner = db.connect_owner().await;
        for (src, exp_min, exp_max, exp_count) in [
            ("github", "2025-12-29", "2026-12-28", 365i64),
            ("anthropic", "2026-01-01", "2026-12-28", 362i64), // 2026-01-01 floor!
            ("openrouter", "2026-11-28", "2026-12-28", 31i64), // 30 published + 1 pending
            ("aws", "2026-09-30", "2026-12-28", 90i64),        // 90 days inclusive
            ("coingecko", "2026-12-28", "2026-12-28", 1i64),   // from first run
        ] {
            let row = owner
                .query_one(
                    "SELECT min(day)::text, max(day)::text, count(*) FROM activity.coverage WHERE source = $1",
                    &[&src],
                )
                .await
                .unwrap();
            let min_d: String = row.get(0);
            let max_d: String = row.get(1);
            let cnt: i64 = row.get(2);
            assert_eq!((min_d.as_str(), max_d.as_str(), cnt), (exp_min, exp_max, exp_count), "fresh depth mismatch for {src}");
        }
        assert_eq!(
            ds.aws_requests.load(Ordering::SeqCst),
            1,
            "fresh 90-day AWS initial collection must use exactly 1 Cost Explorer request"
        );
        assert_eq!(
            ds.github_search_requests.load(Ordering::SeqCst),
            0,
            "fresh 365-day GitHub collection must make 0 Search API calls"
        );
    })
    .await;

    // Part B: Execute the ACTUAL compiled `examples/testbed` binary for §8.2 timed replay (Astra #15, Fable #12).
    with_test_db("testbed_bin", true, |db, _ctl| async move {
        let dir = TempDir::new().unwrap();
        let cfg_path = dir.path().join("insights.toml");
        fs::write(&cfg_path, fixture_config_toml(&dir, true)).unwrap();

        let ds = Arc::new(common::fixture_gen::FixtureDataset::generate());
        let stub = spawn_stub(common::fixture_gen::build_section8_router(ds.clone())).await;

        let bin = env!("CARGO_BIN_EXE_penatia-insights-collector");
        let testbed_bin = std::path::Path::new(bin)
            .parent()
            .unwrap()
            .join("examples")
            .join("testbed");
        assert!(
            testbed_bin.exists(),
            "examples/testbed binary must be built before running collector_db tests (run `cargo build -p penatia-insights-collector --example testbed`)"
        );

        // 1. testbed sync-config at 2025-12-01T00:00:00Z
        let sync_out = run_cmd(
            testbed_bin.clone(),
            vec![
                "sync-config".to_owned(),
                "--config".to_owned(),
                cfg_path.to_string_lossy().into_owned(),
                "--at".to_owned(),
                "2025-12-01T00:00:00Z".to_owned(),
            ],
            vec![("PENATIA_INSIGHTS_CONFIG_DATABASE_URL".to_owned(), db.config_url())],
        )
        .await;
        assert!(
            sync_out.status.success(),
            "testbed sync-config failed: {}",
            String::from_utf8_lossy(&sync_out.stderr)
        );

        // 2. testbed replay-fixed 2026-01-01..=2026-12-28 (362 calls)
        let fixed_out = run_cmd(
            testbed_bin.clone(),
            vec![
                "replay-fixed".to_owned(),
                "--from".to_owned(),
                "2026-01-01".to_owned(),
                "--to".to_owned(),
                "2026-12-28".to_owned(),
            ],
            vec![("PENATIA_INSIGHTS_DATABASE_URL".to_owned(), db.collector_url())],
        )
        .await;
        assert!(
            fixed_out.status.success(),
            "testbed replay-fixed failed: {}",
            String::from_utf8_lossy(&fixed_out.stderr)
        );

        // 3. testbed collect for all 8 fetched sources at their EXACT §8.2 slots with --evaluate-at T.
        let slots = [
            ("github", "--github-url", "2026-12-28T01:05:00Z"),
            ("anthropic", "--anthropic-url", "2026-12-28T01:02:00Z"),
            ("openai", "--openai-url", "2026-12-28T01:02:00Z"),
            ("openrouter", "--openrouter-url", "2026-12-28T01:00:00Z"),
            ("aws", "--aws-url", "2026-12-28T01:00:00Z"),
            ("fx", "--fx-url", "2026-12-27T22:30:00Z"),
            ("yahoo", "--yahoo-url", "2026-12-27T23:00:00Z"),
            ("coingecko", "--coingecko-url", "2026-12-27T23:00:00Z"),
        ];
        for (src, flag, at) in slots {
            let out = run_cmd(
                testbed_bin.clone(),
                vec![
                    "collect".to_owned(),
                    "--config".to_owned(),
                    cfg_path.to_string_lossy().into_owned(),
                    "--source".to_owned(),
                    src.to_owned(),
                    "--at".to_owned(),
                    at.to_owned(),
                    "--evaluate-at".to_owned(),
                    "2026-12-28T01:12:00Z".to_owned(),
                    flag.to_owned(),
                    stub.clone(),
                ],
                vec![("PENATIA_INSIGHTS_DATABASE_URL".to_owned(), db.collector_url())],
            )
            .await;
            assert!(
                out.status.success(),
                "testbed collect {src} failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            // Age at the evaluation clock T, as §8.2 states it.
            let stdout = String::from_utf8_lossy(&out.stdout);
            let age = (parse_rfc3339("2026-12-28T01:12:00Z").unwrap() - parse_rfc3339(at).unwrap())
                .whole_seconds();
            assert!(
                stdout.contains(&format!(
                    "evaluate_at=2026-12-28T01:12:00Z outcome=Succeeded age_s=Some({age})"
                )),
                "{stdout}"
            );
        }

        // Verify ALL 9 exact §8.2 last_success_at timestamps!
        let owner = db.connect_owner().await;
        let expected_ts = [
            ("github", "2026-12-28T01:05:00Z"),
            ("anthropic", "2026-12-28T01:02:00Z"),
            ("openai", "2026-12-28T01:02:00Z"),
            ("openrouter", "2026-12-28T01:00:00Z"),
            ("aws", "2026-12-28T01:00:00Z"),
            ("fixed", "2026-12-28T00:00:00Z"),
            ("fx", "2026-12-27T22:30:00Z"),
            ("yahoo", "2026-12-27T23:00:00Z"),
            ("coingecko", "2026-12-27T23:00:00Z"),
        ];
        for (src, exp) in expected_ts {
            let row = owner
                .query_one(
                    "SELECT to_char(last_success_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'), covered_through::text
                     FROM activity.source WHERE id = $1",
                    &[&src],
                )
                .await
                .unwrap();
            let got_ts: String = row.get(0);
            let cov: String = row.get(1);
            assert_eq!(got_ts, exp, "last_success_at mismatch for {src}");
            assert_eq!(cov, "2026-12-28", "covered_through mismatch for {src}");
        }

        // §8.2: freshness and the coverage of 27 and 28 Dec for every source.
        for (src, data_as_of, dec27, dec28) in [
            ("github", "2026-12-28T01:05:00Z", "complete", "open"),
            ("anthropic", "2026-12-27T21:00:00Z", "complete", "settling"),
            ("openai", "2026-12-28T01:02:00Z", "complete", "open"),
            ("openrouter", "2026-12-28T01:00:00Z", "complete", "pending"),
            ("aws", "2026-12-28T01:00:00Z", "complete", "open"),
            ("fixed", "2026-12-28T00:00:00Z", "complete", "complete"),
            ("fx", "2026-12-24T15:59:59Z", "complete", "open"),
            ("yahoo", "2026-12-24T15:59:59Z", "complete", "open"),
            ("coingecko", "2026-12-27T23:00:00Z", "", "open"),
        ] {
            assert_eq!(
                text(&owner, &format!("SELECT to_char(data_as_of AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"') FROM activity.source WHERE id = '{src}'"))
                    .await
                    .as_deref(),
                Some(data_as_of),
                "data_as_of of {src}"
            );
            for (day, state) in [("2026-12-27", dec27), ("2026-12-28", dec28)] {
                assert_eq!(
                    text(&owner, &format!("SELECT COALESCE(reason, state) FROM activity.coverage WHERE source = '{src}' AND day = '{day}'"))
                        .await
                        .unwrap_or_default(),
                    state,
                    "coverage of {src} on {day}"
                );
            }
        }

        // §8.2/§8.4 flags: only AWS is estimated.
        assert_eq!(
            text(&owner, "SELECT string_agg(DISTINCT source, ',') FROM activity.observation WHERE estimated").await.as_deref(),
            Some("aws")
        );
        assert_eq!(
            text(&owner, "SELECT count(*)::text FROM activity.observation WHERE source = 'aws' AND NOT estimated").await.as_deref(),
            Some("0")
        );

        // §8.4 usage: 2,700 tokens per opus cent, for every stored December day.
        let opus = owner
            .query(
                "SELECT day::text, value::text FROM activity.observation
                 WHERE source = 'anthropic' AND metric = 'usage' AND entity = 'claude-opus' AND day >= '2026-12-01'",
                &[],
            )
            .await
            .unwrap();
        assert_eq!(opus.len(), 28);
        for row in opus {
            let day: String = row.get(0);
            let cents = common::fixture_gen::anthropic_cents(parse_date(&day).unwrap())[0];
            assert_eq!(row.get::<_, String>(1), (cents * 2700).to_string(), "{day}");
        }

        // §8.3 events: identity, title, time, link and state of every pull request and CI run.
        let mut expected = std::collections::BTreeSet::new();
        for (repo, prs) in &ds.prs_by_repo {
            for pr in prs {
                let state = if pr.merged_at.is_some() { "merged" } else { &pr.state };
                expected.insert(format!(
                    "pr:{}|pull_request|fixture/{repo}|{}|{}|https://github.com/fixture/{repo}/pull/{}|{state}|{}",
                    pr.node_id, format_rfc3339(pr.created_at), pr.title, pr.number, pr.reviewed
                ));
            }
        }
        for (repo, runs) in &ds.runs_by_repo {
            for run in runs {
                expected.insert(format!(
                    "run:{}|ci_run|fixture/{repo}|{}|{}|https://github.com/fixture/{repo}/actions/runs/{}|{}|{}",
                    run.run_id, format_rfc3339(run.finished_at), run.workflow, run.run_id, run.conclusion,
                    (run.finished_at - run.started_at).whole_seconds()
                ));
            }
        }
        let stored: std::collections::BTreeSet<String> = owner
            .query(
                "SELECT concat_ws('|', external_id, kind, entity,
                                  to_char(occurred_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'), title, url,
                                  COALESCE(attrs->>'state', attrs->>'conclusion'),
                                  COALESCE(attrs->>'reviewed', attrs->>'duration_s'))
                 FROM activity.event WHERE source = 'github'",
                &[],
            )
            .await
            .unwrap()
            .iter()
            .map(|r| r.get(0))
            .collect();
        // Runs that finished on 28 Dec 2025, the day before the first collected day, stay out.
        let missing: Vec<_> = expected.difference(&stored).collect();
        let extra: Vec<_> = stored.difference(&expected).collect();
        assert!(missing.is_empty() && extra.is_empty(), "missing {missing:?}, extra {extra:?}");

        // Verify §8.3 GitHub 28 Dec commits = [4, 1, 0, 0, 0, 0] and 15 Dec true zero!
        let dec28_expected = [
            ("fixture/penatia", "4"),
            ("fixture/conol", "1"),
            ("fixture/homelab", "0"),
            ("fixture/daikin-ir", "0"),
            ("fixture/dotfiles", "0"),
            ("fixture/scratch", "0"),
        ];
        for (repo, exp_val) in dec28_expected {
            let got: String = owner
                .query_one(
                    "SELECT value::text FROM activity.observation WHERE source = 'github' AND metric = 'commits' AND entity = $1 AND day = '2026-12-28'",
                    &[&repo],
                )
                .await
                .unwrap()
                .get(0);
            assert_eq!(got, exp_val, "28 Dec commits mismatch for {repo}");
        }
        let dec15_commits: i64 = owner
            .query_one(
                "SELECT count(*) FROM activity.observation WHERE source = 'github' AND metric = 'commits' AND day = '2026-12-15'",
                &[],
            )
            .await
            .unwrap()
            .get(0);
        assert_eq!(dec15_commits, 0, "15 Dec must be a true zero (0 commit rows)");
        // It is a zero because the day was verified, not because it is missing.
        assert_eq!(
            text(&owner, "SELECT state FROM activity.coverage WHERE source = 'github' AND day = '2026-12-15'").await.as_deref(),
            Some("complete")
        );

        // Verify §8.3 daily commit sums 22–28 Dec = [6, 3, 5, 6, 1, 1, 5]!
        let daily_sums: Vec<i64> = owner
            .query(
                "SELECT COALESCE(sum(value)::bigint, 0) FROM generate_series('2026-12-22'::date, '2026-12-28'::date, interval '1 day') g
                 LEFT JOIN activity.observation o ON o.source = 'github' AND o.metric = 'commits' AND o.day = g::date
                 GROUP BY g ORDER BY g",
                &[],
            )
            .await
            .unwrap()
            .into_iter()
            .map(|r| r.get(0))
            .collect();
        assert_eq!(daily_sums, vec![6, 3, 5, 6, 1, 1, 5]);

        // Verify §8.4 December Work spend totals match the contract table to the cent!
        for (src, exp_sum) in [
            ("anthropic", "256.50"),
            ("openai", "59.12"),
            ("openrouter", "20.37"),
            ("aws", "28.30"),
            ("fixed", "124.00"),
        ] {
            let sum_str: String = owner
                .query_one(
                    "SELECT sum(value)::text FROM activity.observation WHERE source = $1 AND metric = 'cost' AND day BETWEEN '2026-12-01' AND '2026-12-28'",
                    &[&src],
                )
                .await
                .unwrap()
                .get(0);
            assert_eq!(sum_str, exp_sum, "§8.4 December spend mismatch for {src}");
        }

        // Verify fixed bill charge fetched_at is 00:00:00Z of its charge date (§8.1).
        let fixed_ts: String = owner
            .query_one(
                "SELECT to_char(fetched_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"')
                 FROM activity.observation WHERE source = 'fixed' AND entity = 'claude-max' AND day = '2026-12-05'",
                &[],
            )
            .await
            .unwrap()
            .get(0);
        assert_eq!(fixed_ts, "2026-12-05T00:00:00Z");

        // 12 months x 3 bills; every source activated and none failed; no invented balance.
        assert_eq!(
            text(&owner, "SELECT count(*)::text FROM activity.observation WHERE source = 'fixed'").await.as_deref(),
            Some("36")
        );
        assert_eq!(
            text(&owner, "SELECT count(*)::text FROM activity.source WHERE configured AND last_failure_at IS NULL").await.as_deref(),
            Some("9")
        );
        assert_eq!(
            text(&owner, "SELECT state FROM wealth.snapshot WHERE day = '2026-12-28' AND holding_id = 'sgd'").await.as_deref(),
            Some("no_balance")
        );

        // `check-config` works offline, prints the bills and never a token.
        let check = run_cmd(
            bin.into(),
            vec!["check-config".to_owned(), "--config".to_owned(), cfg_path.to_string_lossy().into_owned()],
            Vec::new(),
        )
        .await;
        assert!(check.status.success(), "{check:?}");
        let check_stdout = String::from_utf8_lossy(&check.stdout);
        assert!(check_stdout.contains("Configuration OK"));
        assert!(check_stdout.contains("claude-max"));
        assert!(!check_stdout.contains("opaque_gh_fixture_secret_771"));

        // Verify §8.6 wealth snapshots on 2026-12-28!
        for (hid, exp_native) in [("dbs", "18252.00"), ("qqq", "8804.38"), ("eth", "20254.84")] {
            let row = owner
                .query_one(
                    "SELECT value_native::text, usd_sgd::text, fx_day::text FROM wealth.snapshot WHERE day = '2026-12-28' AND holding_id = $1",
                    &[&hid],
                )
                .await
                .unwrap();
            let val: String = row.get(0);
            let fx: String = row.get(1);
            let fx_d: String = row.get(2);
            assert_eq!(val, exp_native, "wealth snapshot native mismatch for {hid}");
            assert_eq!(fx, "1.30025");
            assert_eq!(fx_d, "2026-12-24");
        }
    })
    .await;
}

/// R2-1 (Fable Round 2 experiment): a single old uncertified day (2026-03-10) must NEVER
/// stop newer collection (including today), must NOT promote `last_success_at`, must record
/// the gap in source status (`last_incomplete_at` + `last_error`), must throttle retries of
/// the stuck historical chunk to at most once per day, and must complete + promote
/// `last_success_at` once the gap heals.
#[tokio::test]
async fn old_uncertified_day_never_blocks_current_collection_and_throttles_daily_retry() {
    with_test_db("r2_gap", true, |db, _ctl| async move {
        let dir = TempDir::new().unwrap();
        let oai_tok = write_secret(&dir, "openai", "opaque_oai_r2_gap_secret");
        let cfg_toml = format!(
            r#"
local_utc_offset = "+08:00"
[openai]
enabled = true
token_file = "{oai_tok}"
"#
        );
        let cfg = InsightsConfig::parse_and_validate(&cfg_toml).unwrap().0;

        let mut cfg_store = ConfigStore::connect(&db.config_url(), fast_startup())
            .await
            .unwrap();
        cfg_store
            .sync_config(&cfg, parse_rfc3339("2026-01-01T00:00:00Z").unwrap())
            .await
            .unwrap();
        let mut col_store = CollectorStore::connect(&db.collector_url(), fast_startup())
            .await
            .unwrap();
        let owner = db.connect_owner().await;

        let heal_gap = Arc::new(AtomicBool::new(false));
        let hg_c = heal_gap.clone();
        let march_hits = Arc::new(AtomicUsize::new(0));
        let ranges = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
        let rg_c = ranges.clone();
        let mh_c = march_hits.clone();
        let stub = spawn_stub(
            Router::new()
                .route(
                    "/v1/organization/costs",
                    get(move |Query(q): Query<HashMap<String, String>>| {
                        let heal = hg_c.load(Ordering::SeqCst);
                        let mh = mh_c.clone();
                        let rg = rg_c.clone();
                        async move {
                            let st: i64 = q.get("start_time").unwrap().parse().unwrap();
                            let en: i64 = q.get("end_time").unwrap().parse().unwrap();
                            let start = time::OffsetDateTime::from_unix_timestamp(st)
                                .unwrap()
                                .date();
                            let end = sub_days(
                                time::OffsetDateTime::from_unix_timestamp(en)
                                    .unwrap()
                                    .date(),
                                1,
                            );
                            rg.lock().unwrap().push((format_date(start), format_date(end)));
                            let bad_day = parse_date("2026-03-10").unwrap();
                            if start <= bad_day && bad_day <= end {
                                mh.fetch_add(1, Ordering::SeqCst);
                            }
                            let mut data = Vec::new();
                            for d in
                                date_range_inclusive(start, end)
                            {
                                if d == bad_day && !heal {
                                    // Deliberately omit 2026-03-10 bucket!
                                    continue;
                                }
                                data.push(serde_json::json!({
                                    "start_time": start_of_utc_day(d).unix_timestamp(),
                                    "results": [{"amount":{"value":1.50,"currency":"usd"},"line_item":"gpt-5, input"}]
                                }));
                            }
                            (
                                StatusCode::OK,
                                serde_json::to_string(
                                    &serde_json::json!({"data": data, "has_more": false}),
                                )
                                .unwrap(),
                            )
                        }
                    }),
                )
                .route(
                    "/v1/organization/usage/completions",
                    get(openai_empty_usage),
                )
                .route(
                    "/v1/organization/usage/embeddings",
                    get(openai_empty_usage),
                ),
        )
        .await;

        let mut ep = ProviderEndpoints::offline_unconfigured();
        ep.set_loopback_override(SourceId::OpenAi, &stub).unwrap();
        let http = build_offline_client(Duration::from_secs(5)).unwrap();
        let (_tx, cancel) = watch::channel(false);

        // Five runs spread across 18 days (2026-12-28 through 2027-01-15), reproducing Fable's experiment!
        let run_instants = [
            ("2026-12-28T01:02:00Z", "2026-12-28", "2026-12-27"),
            ("2026-12-29T01:02:00Z", "2026-12-29", "2026-12-28"),
            ("2027-01-03T01:02:00Z", "2027-01-03", "2027-01-02"),
            ("2027-01-09T01:02:00Z", "2027-01-09", "2027-01-08"),
            ("2027-01-15T01:02:00Z", "2027-01-15", "2027-01-14"),
        ];

        for (idx, (at_str, today_str, yesterday_str)) in run_instants.iter().enumerate() {
            let at = parse_rfc3339(at_str).unwrap();
            ranges.lock().unwrap().clear();
            let outcome = run_once(
                &mut col_store,
                &http,
                &cfg,
                &ep,
                &FixedClock(at),
                test_runner_opts(),
                SourceId::OpenAi,
                &cancel,
            )
            .await
            .unwrap();
            assert_eq!(
                outcome,
                RunOutcome::Incomplete,
                "run {idx} at {at_str} must report Incomplete while 2026-03-10 is uncertified"
            );

            // Months behind the gap are collected in the first run, and later runs ask only for the
            // gap and its neighbours, never for the certified months again.
            for day in ["2026-06-15", "2026-12-10"] {
                assert_eq!(
                    text(&owner, &format!("SELECT state FROM activity.coverage WHERE source = 'openai' AND day = '{day}'"))
                        .await
                        .as_deref(),
                    Some("complete"),
                    "{day} lies behind the gap"
                );
            }
            if idx > 0 {
                let seen = ranges.lock().unwrap().clone();
                assert!(
                    seen.contains(&("2026-03-09".to_owned(), "2026-03-11".to_owned())),
                    "{seen:?}"
                );
                assert!(
                    seen.iter().all(|(from, to)| to.as_str() <= "2026-03-11"
                        || from.as_str() >= "2026-12-26"),
                    "{seen:?}"
                );
            }

            // Today's coverage row and yesterday's complete cost MUST be stored!
            let today_state: String = owner
                .query_one(
                    "SELECT state FROM activity.coverage WHERE source = 'openai' AND day = $1::text::date",
                    &[today_str],
                )
                .await
                .unwrap()
                .get(0);
            assert_eq!(today_state, "partial");

            let yest_cost: String = owner
                .query_one(
                    "SELECT value::text FROM activity.observation WHERE source = 'openai' AND metric = 'cost' AND day = $1::text::date",
                    &[yesterday_str],
                )
                .await
                .unwrap()
                .get(0);
            assert_eq!(yest_cost, "1.50");

            // 2026-03-10 must be recorded honestly as partial/incomplete.
            let gap_row = owner
                .query_one(
                    "SELECT state, reason FROM activity.coverage WHERE source = 'openai' AND day = '2026-03-10'",
                    &[],
                )
                .await
                .unwrap();
            let gap_state: String = gap_row.get(0);
            let gap_reason: Option<String> = gap_row.get(1);
            assert_eq!(gap_state, "partial");
            assert_eq!(gap_reason.as_deref(), Some("incomplete"));

            // Source status: last_incomplete_at updated, last_error explains gap, last_success_at stays NULL!
            let src = col_store.load_source(SourceId::OpenAi).await.unwrap();
            assert_eq!(src.last_incomplete_at, Some(at));
            // §3.3 #4: a run that ends incomplete does not move `data_as_of`. (An earlier version of
            // this test expected it to move with the current window, against that rule.)
            assert_eq!(src.data_as_of, None, "freshness moves only with a complete run");
            assert_eq!(
                src.last_success_at, None,
                "last_success_at must NOT advance when overall run ends incomplete"
            );
            let oai_last_err: Option<String> = owner
                .query_one("SELECT last_error FROM activity.source WHERE id = 'openai'", &[])
                .await
                .unwrap()
                .get(0);
            assert!(
                oai_last_err.as_deref().is_some_and(|e| e.contains("uncertified")),
                "source status must report open gap in last_error, got: {oai_last_err:?}"
            );
            assert_eq!(src.covered_through.map(format_date).as_deref(), Some(*today_str));

            // After run 0, run a SECOND hourly pass on the SAME UTC day (2026-12-28T02:02:00Z):
            // it MUST refresh today's live window WITHOUT re-fetching the stuck March chunk!
            if idx == 0 {
                let hits_before = march_hits.load(Ordering::SeqCst);
                let at_same_day = parse_rfc3339("2026-12-28T02:02:00Z").unwrap();
                let outcome2 = run_once(
                    &mut col_store,
                    &http,
                    &cfg,
                    &ep,
                    &FixedClock(at_same_day),
                    test_runner_opts(),
                    SourceId::OpenAi,
                    &cancel,
                )
                .await
                .unwrap();
                assert_eq!(outcome2, RunOutcome::Incomplete);
                assert_eq!(
                    march_hits.load(Ordering::SeqCst),
                    hits_before,
                    "hourly run on same UTC day must NOT re-fetch stuck historical March chunk"
                );
                assert_eq!(
                    col_store
                        .load_source(SourceId::OpenAi)
                        .await
                        .unwrap()
                        .last_success_at,
                    None
                );
            }
        }

        // Now heal 2026-03-10 on the next day (2027-01-16): catch-up finishes and promotes last_success_at!
        heal_gap.store(true, Ordering::SeqCst);
        let at_heal = parse_rfc3339("2027-01-16T01:02:00Z").unwrap();
        let healed = run_once(
            &mut col_store,
            &http,
            &cfg,
            &ep,
            &FixedClock(at_heal),
            test_runner_opts(),
            SourceId::OpenAi,
            &cancel,
        )
        .await
        .unwrap();
        assert_eq!(healed, RunOutcome::Succeeded);
        let gap_fixed: String = owner
            .query_one(
                "SELECT state FROM activity.coverage WHERE source = 'openai' AND day = '2026-03-10'",
                &[],
            )
            .await
            .unwrap()
            .get(0);
        assert_eq!(gap_fixed, "complete");
        let src_done = col_store.load_source(SourceId::OpenAi).await.unwrap();
        assert_eq!(src_done.last_success_at, Some(at_heal));
        let done_last_err: Option<String> = owner
            .query_one("SELECT last_error FROM activity.source WHERE id = 'openai'", &[])
            .await
            .unwrap()
            .get(0);
        assert_eq!(done_last_err, None);
    })
    .await;
}

/// R2-1 (item 4): when a fresh 90-day AWS Cost Explorer response is paged (`NextPageToken`),
/// fall back to the 7-day live window so recent days are stored immediately, without following
/// `NextPageToken` and without advancing `last_success_at`.
#[tokio::test]
async fn aws_fresh_paged_90d_falls_back_to_7d_live_window_without_promoting_last_success() {
    with_test_db("r2_aws90", true, |db, _ctl| async move {
        let dir = TempDir::new().unwrap();
        let aws_creds = write_secret(
            &dir,
            "aws",
            "access_key_id = AKIAEXAMPLE123456789\nsecret_access_key = OPAQUE_AWS_R2_SECRET_99\n",
        );
        let cfg_toml = format!(
            r#"
local_utc_offset = "+08:00"
[aws]
enabled = true
credentials_file = "{aws_creds}"
region = "us-east-1"
"#
        );
        let cfg = InsightsConfig::parse_and_validate(&cfg_toml).unwrap().0;
        let mut cfg_store = ConfigStore::connect(&db.config_url(), fast_startup())
            .await
            .unwrap();
        cfg_store
            .sync_config(&cfg, parse_rfc3339("2026-01-01T00:00:00Z").unwrap())
            .await
            .unwrap();
        let mut col_store = CollectorStore::connect(&db.collector_url(), fast_startup())
            .await
            .unwrap();
        let owner = db.connect_owner().await;

        let aws_hits = Arc::new(AtomicUsize::new(0));
        let ah_c = aws_hits.clone();
        let aws_stub = spawn_stub(Router::new().route(
            "/",
            post(move |body: String| {
                let ah = ah_c.clone();
                async move {
                    ah.fetch_add(1, Ordering::SeqCst);
                    let parsed: serde_json::Value = serde_json::from_str(&body).unwrap();
                    let start = parse_date(parsed["TimePeriod"]["Start"].as_str().unwrap()).unwrap();
                    let end_excl = parse_date(parsed["TimePeriod"]["End"].as_str().unwrap()).unwrap();
                    let span_days = (end_excl - start).whole_days();
                    if span_days > 10 {
                        // 90-day request is paged (returns first page + NextPageToken)!
                        let next_d = start.next_day().unwrap();
                        return serde_json::to_string(&serde_json::json!({
                            "NextPageToken": "page2",
                            "ResultsByTime": [{
                                "TimePeriod": {"Start": format_date(start), "End": format_date(next_d)},
                                "Estimated": false,
                                "Groups": []
                            }]
                        }))
                        .unwrap();
                    }
                    // 7-day fallback returns clean unpaged buckets!
                    let end_incl = sub_days(end_excl, 1);
                    let results: Vec<serde_json::Value> =
                        date_range_inclusive(start, end_incl)
                            .into_iter()
                            .map(|d| {
                                let next_d = d.next_day().unwrap();
                                serde_json::json!({
                                    "TimePeriod": {"Start": format_date(d), "End": format_date(next_d)},
                                    "Estimated": false,
                                    "Groups": [{
                                        "Keys": ["Amazon S3"],
                                        "Metrics": {"UnblendedCost": {"Amount": "2.50", "Unit": "USD"}}
                                    }]
                                })
                            })
                            .collect();
                    serde_json::to_string(&serde_json::json!({"ResultsByTime": results})).unwrap()
                }
            }),
        ))
        .await;

        let mut ep = ProviderEndpoints::offline_unconfigured();
        ep.set_loopback_override(SourceId::Aws, &aws_stub).unwrap();
        let http = build_offline_client(Duration::from_secs(5)).unwrap();
        let (_tx, cancel) = watch::channel(false);
        // Every run sends exactly one billed request (§6.2). The paged 90-day answer stores nothing
        // and schedules the 7-day live window five minutes later; older weeks follow one by one.
        // (An earlier version of this test expected two requests in the first run.)
        let mut at = parse_rfc3339("2026-12-28T01:00:00Z").unwrap();
        let mut outcomes = Vec::new();
        for run in 1..=14 {
            let outcome = run_once(
                &mut col_store,
                &http,
                &cfg,
                &ep,
                &FixedClock(at),
                test_runner_opts(),
                SourceId::Aws,
                &cancel,
            )
            .await
            .unwrap();
            outcomes.push(outcome);
            assert_eq!(aws_hits.load(Ordering::SeqCst), run, "one request per run");
            let src = col_store.load_source(SourceId::Aws).await.unwrap();
            let recent: i64 = owner
                .query_one(
                    "SELECT count(*) FROM activity.coverage WHERE source = 'aws' AND day BETWEEN '2026-12-22' AND '2026-12-28'",
                    &[],
                )
                .await
                .unwrap()
                .get(0);
            assert_eq!(recent, if run == 1 { 0 } else { 7 }, "recent days come first");
            if outcome == RunOutcome::Succeeded {
                assert_eq!(src.last_success_at, Some(at));
                break;
            }
            assert_eq!(outcome, RunOutcome::Incomplete);
            assert_eq!(src.last_incomplete_at, Some(at));
            assert_eq!(src.last_success_at, None);
            let next = at + time::Duration::minutes(5);
            assert_eq!(src.next_attempt_at, Some(next));
            at = next;
        }
        assert_eq!(outcomes.last(), Some(&RunOutcome::Succeeded));
        assert_eq!(
            text(&owner, "SELECT count(*)::text FROM activity.coverage WHERE source = 'aws'")
                .await
                .as_deref(),
            Some("90")
        );
        let src = col_store.load_source(SourceId::Aws).await.unwrap();
        assert_eq!(
            src.covered_through.map(format_date).as_deref(),
            Some("2026-12-28")
        );
    })
    .await;
}

/// R2-4: non-blocking advisory lock skip (`RunOutcome::SkippedLocked`),
/// `MergeIncompleteEntities` preserving existing `complete` coverage, and real
/// `penatia-insights-collector run` binary startup + SIGTERM lifecycle test
/// (with optional Docker image verification when `PENATIA_TEST_COLLECTOR_IMAGE` is set).
#[tokio::test]
async fn advisory_lock_skip_merge_coverage_preservation_and_collector_startup_lifecycle() {
    with_test_db("r2_ops", true, |db, _ctl| async move {
        let dir = TempDir::new().unwrap();
        let gh_tok = write_secret(&dir, "gh", "opaque_gh_r2_ops_secret");
        let or_tok = write_secret(&dir, "or", "opaque_or_r2_ops_secret");
        let cfg_v1_toml = format!(
            r#"
local_utc_offset = "+08:00"
[github]
enabled = true
actor = "fixture"
[[github.owner]]
login = "fixture"
token_file = "{gh_tok}"
repos = ["penatia"]
[openrouter]
enabled = true
token_file = "{or_tok}"
"#
        );
        let cfg_v1 = InsightsConfig::parse_and_validate(&cfg_v1_toml).unwrap().0;
        let cfg_path = dir.path().join("insights.toml");
        fs::write(&cfg_path, &cfg_v1_toml).unwrap();

        let mut cfg_store = ConfigStore::connect(&db.config_url(), fast_startup())
            .await
            .unwrap();
        cfg_store
            .sync_config(&cfg_v1, parse_rfc3339("2026-01-01T00:00:00Z").unwrap())
            .await
            .unwrap();
        let mut col_store = CollectorStore::connect(&db.collector_url(), fast_startup())
            .await
            .unwrap();
        let owner = db.connect_owner().await;

        // 1. Non-blocking advisory lock skip (R2-4).
        let locker = pg_connect(&db.collector_url()).await;
        let got_lock: bool = locker
            .query_one(
                "SELECT pg_try_advisory_lock($1)",
                &[&SourceId::OpenRouter.advisory_lock_key()],
            )
            .await
            .unwrap()
            .get(0);
        assert!(got_lock);

        let or_hits = Arc::new(AtomicUsize::new(0));
        let oh_c = or_hits.clone();
        let or_stub = spawn_stub(Router::new().route(
            "/api/v1/activity",
            get(move || {
                let h = oh_c.clone();
                async move {
                    h.fetch_add(1, Ordering::SeqCst);
                    r#"{"data":[]}"#
                }
            }),
        ))
        .await;
        let mut ep = ProviderEndpoints::offline_unconfigured();
        ep.set_loopback_override(SourceId::OpenRouter, &or_stub)
            .unwrap();
        let http = build_offline_client(Duration::from_secs(5)).unwrap();
        let (_tx, cancel) = watch::channel(false);

        let locked_outcome = run_once(
            &mut col_store,
            &http,
            &cfg_v1,
            &ep,
            &FixedClock(parse_rfc3339("2026-12-28T01:00:00Z").unwrap()),
            test_runner_opts(),
            SourceId::OpenRouter,
            &cancel,
        )
        .await
        .unwrap();
        assert_eq!(locked_outcome, RunOutcome::SkippedLocked);
        assert_eq!(or_hits.load(Ordering::SeqCst), 0);
        locker
            .execute(
                "SELECT pg_advisory_unlock($1)",
                &[&SourceId::OpenRouter.advisory_lock_key()],
            )
            .await
            .unwrap();

        // 2. MergeIncompleteEntities preserves existing `complete` coverage row on stale day
        //    and throttles stuck stale-repo retries to once per day (R2-4).
        owner
            .batch_execute(
                "INSERT INTO activity.coverage (source, day, state, reason, fetched_at)
                 VALUES ('github', '2026-12-10', 'complete', NULL, '2026-12-15T01:05:00Z');
                 INSERT INTO activity.observation (source, metric, entity, day, value, unit, estimated, fetched_at)
                 VALUES ('github', 'commits', 'fixture/penatia', '2026-12-10', 3, 'count', false, '2026-12-15T01:05:00Z');
                 UPDATE activity.source SET last_success_at = '2026-12-27T01:05:00Z', cursor = '{\"last_day\":\"2026-12-27\"}', covered_through = '2026-12-27' WHERE id = 'github';",
            )
            .await
            .unwrap();

        let cfg_v2_toml = format!(
            r#"
local_utc_offset = "+08:00"
[github]
enabled = true
actor = "fixture"
[[github.owner]]
login = "fixture"
token_file = "{gh_tok}"
repos = ["penatia", "newrepo"]
[openrouter]
enabled = true
token_file = "{or_tok}"
"#
        );
        let cfg_v2 = InsightsConfig::parse_and_validate(&cfg_v2_toml).unwrap().0;
        cfg_store
            .sync_config(&cfg_v2, parse_rfc3339("2026-12-28T01:00:00Z").unwrap())
            .await
            .unwrap();

        let newrepo_stale_hits = Arc::new(AtomicUsize::new(0));
        let nsh_c = newrepo_stale_hits.clone();
        let gh_stub = spawn_stub(
            Router::new()
                .route("/repos/fixture/{repo}/commits", get(|| async { "[]" }))
                .route("/repos/fixture/{repo}/pulls", get(|| async { "[]" }))
                .route(
                    "/repos/fixture/penatia/actions/runs",
                    get(|| async { r#"{"total_count":0,"workflow_runs":[]}"# }),
                )
                .route(
                    "/repos/fixture/newrepo/actions/runs",
                    get(move |Query(q): Query<HashMap<String, String>>| {
                        let nsh = nsh_c.clone();
                        async move {
                            let created = q.get("created").cloned().unwrap_or_default();
                            if created.contains("2026-12-10") {
                                nsh.fetch_add(1, Ordering::SeqCst);
                                // Overflowing CI runs on the old stale day -> Incomplete!
                                r#"{"total_count":1500,"workflow_runs":[]}"#
                            } else {
                                r#"{"total_count":0,"workflow_runs":[]}"#
                            }
                        }
                    }),
                ),
        )
        .await;
        ep.set_loopback_override(SourceId::Github, &gh_stub)
            .unwrap();

        let at1 = parse_rfc3339("2026-12-28T01:05:00Z").unwrap();
        let res1 = run_once(
            &mut col_store,
            &http,
            &cfg_v2,
            &ep,
            &FixedClock(at1),
            test_runner_opts(),
            SourceId::Github,
            &cancel,
        )
        .await
        .unwrap();
        assert_eq!(res1, RunOutcome::Incomplete);

        // 2026-12-10 MUST retain `complete` coverage and `fixture/penatia` commits = 3!
        let cov10: String = owner
            .query_one(
                "SELECT state FROM activity.coverage WHERE source = 'github' AND day = '2026-12-10'",
                &[],
            )
            .await
            .unwrap()
            .get(0);
        assert_eq!(
            cov10, "complete",
            "incomplete new-repo merge must NOT downgrade existing complete coverage row"
        );
        let pen_commits: String = owner
            .query_one(
                "SELECT value::text FROM activity.observation WHERE source = 'github' AND metric = 'commits' AND entity = 'fixture/penatia' AND day = '2026-12-10'",
                &[],
            )
            .await
            .unwrap()
            .get(0);
        assert_eq!(pen_commits, "3");

        // Second run same UTC day skips retrying the stuck stale repo day!
        let hits_after_first = newrepo_stale_hits.load(Ordering::SeqCst);
        let at2 = parse_rfc3339("2026-12-28T02:05:00Z").unwrap();
        let res2 = run_once(
            &mut col_store,
            &http,
            &cfg_v2,
            &ep,
            &FixedClock(at2),
            test_runner_opts(),
            SourceId::Github,
            &cancel,
        )
        .await
        .unwrap();
        assert_eq!(res2, RunOutcome::Incomplete);
        assert_eq!(
            newrepo_stale_hits.load(Ordering::SeqCst),
            hits_after_first,
            "stuck stale-repo day must be throttled to at most once per UTC day"
        );

        // 3. Real `penatia-insights-collector run` binary startup + SIGTERM lifecycle test (Fable R1-12a).
        let bin = env!("CARGO_BIN_EXE_penatia-insights-collector");

        // (a) Empty DB password -> exits non-zero immediately.
        let empty_pw_out = run_cmd(
            bin.into(),
            vec![
                "run".to_owned(),
                "--config".to_owned(),
                cfg_path.to_string_lossy().into_owned(),
            ],
            vec![(
                "PENATIA_INSIGHTS_DATABASE_URL".to_owned(),
                "postgres://insights_collector:@127.0.0.1:15439/postgres".to_owned(),
            )],
        )
        .await;
        assert!(!empty_pw_out.status.success());

        // (b) Missing config file -> exits non-zero immediately.
        let missing_cfg_out = run_cmd(
            bin.into(),
            vec![
                "run".to_owned(),
                "--config".to_owned(),
                dir.path()
                    .join("does-not-exist.toml")
                    .to_string_lossy()
                    .into_owned(),
            ],
            vec![("PENATIA_INSIGHTS_DATABASE_URL".to_owned(), db.collector_url())],
        )
        .await;
        assert!(!missing_cfg_out.status.success());

        // (c) Owner database URL -> exits non-zero immediately (refused before connect).
        let owner_url_out = run_cmd(
            bin.into(),
            vec![
                "run".to_owned(),
                "--config".to_owned(),
                cfg_path.to_string_lossy().into_owned(),
            ],
            vec![("PENATIA_INSIGHTS_DATABASE_URL".to_owned(), db.owner_url.clone())],
        )
        .await;
        assert!(!owner_url_out.status.success());
        let owner_stderr = String::from_utf8_lossy(&owner_url_out.stderr);
        assert!(
            !owner_stderr.contains("postgres://"),
            "startup error must never log DB URL"
        );

        // (d) Valid collector URL + disabled sources (so no outbound network) -> starts cleanly
        //     and exits with code 0 upon SIGTERM!
        let idle_cfg_path = dir.path().join("idle.toml");
        fs::write(&idle_cfg_path, "local_utc_offset = \"+08:00\"\n").unwrap();
        // Set all sources unconfigured so the scheduler sleeps cleanly on the poll loop.
        owner
            .execute("UPDATE activity.source SET configured = false", &[])
            .await
            .unwrap();
        let bin_owned = std::path::PathBuf::from(bin);
        let idle_cfg_str = idle_cfg_path.to_string_lossy().into_owned();
        let col_url_for_bin = db.collector_url();
        let (exit_ok, stderr_str) = tokio::task::spawn_blocking(move || {
            let mut child = Command::new(&bin_owned)
                .args(["run", "--config", &idle_cfg_str])
                .env("PENATIA_INSIGHTS_DATABASE_URL", &col_url_for_bin)
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            // Wait for the log line of the established connection. A deadline stops the program, so
            // a missing line fails the test instead of blocking it.
            let mut stderr = std::io::BufReader::new(child.stderr.take().unwrap());
            let (line_tx, line_rx) = std::sync::mpsc::channel();
            let reader = std::thread::spawn(move || {
                let mut text = String::new();
                while std::io::BufRead::read_line(&mut stderr, &mut text).unwrap() > 0 {
                    let _ = line_tx.send(text.contains("connected to Insights database"));
                }
                text
            });
            let connected = std::iter::from_fn(|| line_rx.recv_timeout(Duration::from_secs(30)).ok())
                .any(|seen| seen);
            let alive = child.try_wait().unwrap().is_none();
            let pid = child.id().to_string();
            let _ = Command::new("kill").args(["-TERM", &pid]).status();
            let output = child.wait_with_output().unwrap();
            let log = reader.join().unwrap();
            assert!(connected && alive, "collector must stay connected until SIGTERM: {log}");
            (output.status.success(), log)
        })
        .await
        .unwrap();
        assert!(
            exit_ok,
            "collector run must exit 0 cleanly on SIGTERM; stderr: {stderr_str}"
        );
        assert!(
            !stderr_str.contains("postgres://") && !stderr_str.contains(COLLECTOR_PW),
            "collector stderr must never contain DB URL or password"
        );
    })
    .await;
}

/// The collector as the program of a container: it exits at once with a clear message when the
/// database password is empty or the configuration is missing.
///
/// Runs the image named by `PENATIA_TEST_COLLECTOR_IMAGE`. Without it, the binary of this build is
/// mounted into the stock `postgres:17` image; nothing is built or pulled.
#[tokio::test]
async fn container_exits_at_once_without_password_or_config() {
    let image = std::env::var("PENATIA_TEST_COLLECTOR_IMAGE")
        .ok()
        .filter(|name| !name.trim().is_empty());
    let mount = image.is_none();
    let image = image.unwrap_or_else(|| "postgres:17".to_owned());
    let wanted = image.clone();
    let present = tokio::task::spawn_blocking(move || {
        Command::new("docker")
            .args(["image", "inspect", &wanted])
            .output()
            .is_ok_and(|out| out.status.success())
    })
    .await
    .unwrap();
    if !present {
        eprintln!("skipped: container start-up check, no Docker or no local image {image}");
        return;
    }
    let dir = TempDir::new().unwrap();
    let config = write_secret(&dir, "insights.toml", "local_utc_offset = \"+08:00\"\n");
    let run = async |config_in_container: &str| {
        let mut args: Vec<String> = ["run", "--rm", "--network", "none", "-v"]
            .map(str::to_owned)
            .into();
        args.push(format!("{config}:/insights.toml:ro"));
        args.push("-e".to_owned());
        args.push(
            "PENATIA_INSIGHTS_DATABASE_URL=postgres://insights_collector:@127.0.0.1:5432/penatia"
                .to_owned(),
        );
        if mount {
            args.push("-v".to_owned());
            args.push(format!(
                "{}:/collector:ro",
                env!("CARGO_BIN_EXE_penatia-insights-collector")
            ));
            args.push("--entrypoint".to_owned());
            args.push("/collector".to_owned());
        }
        args.extend([
            image.clone(),
            "run".to_owned(),
            "--config".to_owned(),
            config_in_container.to_owned(),
        ]);
        let started = std::time::Instant::now();
        let out = run_cmd("docker".into(), args, Vec::new()).await;
        assert!(started.elapsed() < Duration::from_secs(60));
        assert!(!out.status.success());
        String::from_utf8_lossy(&out.stderr).into_owned()
    };
    let empty_password = run("/insights.toml").await;
    assert!(
        empty_password.contains("password") && !empty_password.contains("postgres://"),
        "{empty_password}"
    );
    let no_config = run("/missing.toml").await;
    assert!(no_config.contains("config"), "{no_config}");
}
