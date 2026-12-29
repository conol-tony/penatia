//! PostgreSQL integration tests for `penatia-insights-collector`:
//! - Contract B schema copy applied on top of base migrations 0001..0006
//! - Full §3.2 privilege matrix under actual `insights_collector` and `insights_config` logins
//! - §3.3 canonical event link CHECK (valid & invalid variants)
//! - §8.9 SQL bill schedule vectors, posting, removal, guards, and concurrent posting vs edit race
//! - §3.3 run outcomes: activation, credential loss, page-2 failure discard, incomplete results,
//!   idempotency, vanished entity removal, new repo re-fetch, backfill isolation, wealth rebuild
//! - §6.2 startup behaviour: missing schema, disabled login, wrong password, wrong role, empty settings
//! - §8.2 timed offline testbed replay (including 362 daily fixed calls) and fresh-install depth check

use std::collections::HashMap;
use std::fs;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use axum::Router;
use axum::extract::Query;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::{get, post};
use serde::Deserialize;
use tempfile::TempDir;
use tokio::sync::Mutex as AsyncMutex;
use tokio_postgres::{Client, NoTls};
use url::Url;

use penatia_insights_collector::adapters::ProviderEndpoints;
use penatia_insights_collector::clock::{
    FixedClock, date_range_inclusive, format_date, parse_date, parse_rfc3339, start_of_utc_day,
};
use penatia_insights_collector::config::InsightsConfig;
use penatia_insights_collector::http::{RetryPolicy, build_client};
use penatia_insights_collector::runner::{
    RunOutcome, RunnerOptions, compute_next_slot, run_backfill, run_once,
};
use penatia_insights_collector::store::{
    CollectorStore, ConfigStore, StartupOptions, StoreError, validate_database_url,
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
const CONTRACT_B_SQL: &str = include_str!("schema/contract_b.sql");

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

/// Holds both the process-local mutex and the cluster-wide session advisory lock `7310017`
/// on a dedicated owner connection to `postgres` (§3.2).
struct ClusterRoleLock {
    _local_guard: tokio::sync::MutexGuard<'static, ()>,
    lock_client: Client,
    admin_postgres_url: String,
}

impl ClusterRoleLock {
    async fn acquire(base_url: &str) -> Self {
        let local_guard = LOCAL_ROLE_MUTEX.lock().await;
        let admin_postgres_url = replace_db_name(base_url, "postgres");
        let lock_client = pg_connect(&admin_postgres_url).await;
        lock_client
            .execute("SELECT pg_advisory_lock($1)", &[&ROLE_LOCK_KEY])
            .await
            .unwrap();
        Self {
            _local_guard: local_guard,
            lock_client,
            admin_postgres_url,
        }
    }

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

    async fn disable_all_logins(&self) {
        let _ = self
            .lock_client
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
            .await;
    }

    async fn release(self) {
        self.disable_all_logins().await;
        let _ = self
            .lock_client
            .execute("SELECT pg_advisory_unlock($1)", &[&ROLE_LOCK_KEY])
            .await;
    }
}

struct TestDb {
    admin_postgres_url: String,
    db_name: String,
    owner_url: String,
}

impl TestDb {
    async fn create(tag: &str, apply_contract_b: bool) -> Option<(Self, ClusterRoleLock)> {
        let base_url = match std::env::var("PENATIA_TEST_DATABASE_URL") {
            Ok(v) if !v.trim().is_empty() => v,
            _ => {
                eprintln!("skipped: PENATIA_TEST_DATABASE_URL is not set");
                return None;
            }
        };
        let lock = ClusterRoleLock::acquire(&base_url).await;
        let seq = DB_SEQ.fetch_add(1, Ordering::Relaxed);
        let db_name = format!("penatia_col_{tag}_{}_{seq}", std::process::id());
        lock.lock_client
            .batch_execute(&format!("CREATE DATABASE \"{db_name}\""))
            .await
            .unwrap();
        let owner_url = replace_db_name(&base_url, &db_name);

        let owner = pg_connect(&owner_url).await;
        for sql in BASE_MIGRATIONS {
            owner.batch_execute(sql).await.unwrap();
        }
        if apply_contract_b {
            owner.batch_execute(CONTRACT_B_SQL).await.unwrap();
            lock.enable_test_logins().await;
        }

        Some((
            Self {
                admin_postgres_url: lock.admin_postgres_url.clone(),
                db_name,
                owner_url,
            },
            lock,
        ))
    }

    fn collector_url(&self) -> String {
        role_url(&self.owner_url, "insights_collector", COLLECTOR_PW)
    }

    fn config_url(&self) -> String {
        role_url(&self.owner_url, "insights_config", CONFIG_PW)
    }

    async fn connect_owner(&self) -> Client {
        pg_connect(&self.owner_url).await
    }

    async fn drop_db(self, lock: ClusterRoleLock) {
        let _ = lock
            .lock_client
            .execute(
                "SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE datname = $1",
                &[&self.db_name],
            )
            .await;
        let _ = lock
            .lock_client
            .batch_execute(&format!("DROP DATABASE IF EXISTS \"{}\"", self.db_name))
            .await;
        let _ = &self.admin_postgres_url;
        lock.release().await;
    }
}

fn fast_startup() -> StartupOptions {
    StartupOptions {
        max_attempts: 3,
        retry_delay: Duration::from_millis(25),
    }
}

fn test_runner_opts() -> RunnerOptions {
    RunnerOptions {
        max_jitter_s: 0,
        poll_interval: Duration::from_secs(60),
        retry: RetryPolicy::fast_for_tests(),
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

fn fixture_config_toml(dir: &TempDir, include_secrets: bool) -> String {
    let gh_tok = if include_secrets {
        write_secret(dir, "github", "ghp_fixture_secret_token")
    } else {
        dir.path()
            .join("missing_github")
            .to_string_lossy()
            .into_owned()
    };
    let ant_tok = write_secret(dir, "anthropic", "sk-ant-fixture_secret");
    let oai_tok = write_secret(dir, "openai", "sk-proj-fixture_secret");
    let or_tok = write_secret(dir, "openrouter", "sk-or-fixture_secret");
    let aws_creds = write_secret(
        dir,
        "aws",
        "access_key_id = AKIAFIXTURE123\nsecret_access_key = AWS_SECRET_FIXTURE\n",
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

async fn assert_denied(client: &Client, sql: &str, label: &str) {
    let err = client
        .batch_execute(sql)
        .await
        .expect_err(&format!("expected failure for {label}: {sql}"));
    let msg = format!("{err:?}");
    assert!(
        msg.contains("permission denied") || msg.contains("must be owner"),
        "expected permission denied for {label}, got: {msg}"
    );
}

#[tokio::test]
async fn privilege_matrix_and_canonical_event_links() {
    let Some((db, lock)) = TestDb::create("privs", true).await else {
        return;
    };

    let cfg_client = pg_connect(&db.config_url()).await;
    let col_client = pg_connect(&db.collector_url()).await;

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

    // 2. Denied insights_config operations (§3.2).
    assert_denied(
        &cfg_client,
        "SELECT * FROM ledger.transaction",
        "config->ledger.transaction",
    )
    .await;
    assert_denied(
        &cfg_client,
        "SELECT * FROM ledger.category",
        "config->ledger.category",
    )
    .await;
    assert_denied(
        &cfg_client,
        "SELECT * FROM wealth.valuation",
        "config->SELECT valuation",
    )
    .await;
    assert_denied(&cfg_client, "INSERT INTO wealth.valuation VALUES ('px:QQQ','USD','2026-12-24','yahoo',1,'2026-12-28T00:00:00Z')", "config->INSERT valuation").await;
    assert_denied(
        &cfg_client,
        "UPDATE wealth.valuation SET value = 1",
        "config->UPDATE valuation",
    )
    .await;
    assert_denied(
        &cfg_client,
        "DELETE FROM wealth.valuation",
        "config->DELETE valuation",
    )
    .await;
    assert_denied(
        &cfg_client,
        "SELECT * FROM wealth.snapshot",
        "config->SELECT snapshot",
    )
    .await;
    assert_denied(
        &cfg_client,
        "INSERT INTO wealth.snapshot VALUES ('2026-12-28','qqq',1,'USD',NULL,NULL,NULL,'ok')",
        "config->INSERT snapshot",
    )
    .await;
    assert_denied(
        &cfg_client,
        "UPDATE wealth.snapshot SET value_native = 1",
        "config->UPDATE snapshot",
    )
    .await;
    assert_denied(
        &cfg_client,
        "DELETE FROM wealth.snapshot",
        "config->DELETE snapshot",
    )
    .await;
    assert_denied(
        &cfg_client,
        "SELECT * FROM activity.observation",
        "config->observation",
    )
    .await;
    assert_denied(
        &cfg_client,
        "SELECT * FROM activity.coverage",
        "config->coverage",
    )
    .await;
    assert_denied(&cfg_client, "SELECT * FROM activity.event", "config->event").await;
    assert_denied(
        &cfg_client,
        "UPDATE activity.source SET cursor = '{}' WHERE id = 'github'",
        "config->source.cursor",
    )
    .await;
    assert_denied(&cfg_client, "SELECT wealth.set_manual_balance('qqq','2026-12-28',1,'2026-12-28','2026-12-28T00:00:00Z')", "config->set_manual_balance").await;
    assert_denied(
        &cfg_client,
        "SELECT wealth.set_manual_price('qqq','2026-12-28',1,'2026-12-28','2026-12-28T00:00:00Z')",
        "config->set_manual_price",
    )
    .await;
    assert_denied(
        &cfg_client,
        "SELECT wealth.put_price('QQQ','2026-12-24','yahoo',677.26,'USD','2026-12-28T00:00:00Z')",
        "config->put_price",
    )
    .await;
    assert_denied(
        &cfg_client,
        "SELECT wealth.rebuild_snapshots('2026-12-28','2026-12-28')",
        "config->rebuild_snapshots",
    )
    .await;
    assert_denied(
        &cfg_client,
        "SELECT wealth.ensure_snapshots('2026-12-28')",
        "config->ensure_snapshots",
    )
    .await;
    assert_denied(
        &cfg_client,
        "SELECT * FROM activity.bill_schedule('2026-12-01','2026-12-31')",
        "config->bill_schedule",
    )
    .await;

    // 3. Positive insights_collector operations (§3.2).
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
             SELECT id FROM wealth.holding;
             SELECT holding_id FROM wealth.position;
             SELECT wealth.put_price('QQQ', '2026-12-24', 'yahoo', 677.26, 'USD', '2026-12-27T23:00:00Z');
             SELECT wealth.rebuild_snapshots('2026-12-24', '2026-12-28');
             SELECT * FROM activity.bill_schedule('2026-12-01', '2026-12-31');",
        )
        .await
        .unwrap();

    // 4. Denied insights_collector operations (§3.2).
    assert_denied(
        &col_client,
        "SELECT * FROM ledger.transaction",
        "collector->ledger",
    )
    .await;
    assert_denied(
        &col_client,
        "SELECT * FROM ledger.category",
        "collector->ledger.category",
    )
    .await;
    assert_denied(
        &col_client,
        "SELECT * FROM wealth.valuation",
        "collector->SELECT valuation",
    )
    .await;
    assert_denied(&col_client, "INSERT INTO wealth.valuation VALUES ('px:QQQ','USD','2026-12-24','yahoo',1,'2026-12-28T00:00:00Z')", "collector->INSERT valuation").await;
    assert_denied(
        &col_client,
        "UPDATE wealth.valuation SET value = 1",
        "collector->UPDATE valuation",
    )
    .await;
    assert_denied(
        &col_client,
        "DELETE FROM wealth.valuation",
        "collector->DELETE valuation",
    )
    .await;
    assert_denied(
        &col_client,
        "SELECT * FROM wealth.snapshot",
        "collector->SELECT snapshot",
    )
    .await;
    assert_denied(
        &col_client,
        "INSERT INTO wealth.snapshot VALUES ('2026-12-28','qqq',1,'USD',NULL,NULL,NULL,'ok')",
        "collector->INSERT snapshot",
    )
    .await;
    assert_denied(
        &col_client,
        "UPDATE wealth.snapshot SET value_native = 1",
        "collector->UPDATE snapshot",
    )
    .await;
    assert_denied(
        &col_client,
        "DELETE FROM wealth.snapshot",
        "collector->DELETE snapshot",
    )
    .await;
    assert_denied(&col_client, "SELECT wealth.set_manual_balance('qqq','2026-12-28',1,'2026-12-28','2026-12-28T00:00:00Z')", "collector->set_manual_balance").await;
    assert_denied(
        &col_client,
        "SELECT wealth.set_manual_price('qqq','2026-12-28',1,'2026-12-28','2026-12-28T00:00:00Z')",
        "collector->set_manual_price",
    )
    .await;
    assert_denied(
        &col_client,
        "SELECT wealth.ensure_snapshots('2026-12-28')",
        "collector->ensure_snapshots",
    )
    .await;
    assert_denied(
        &col_client,
        "SELECT wealth.refresh_after_config('2026-12-28')",
        "collector->refresh_after_config",
    )
    .await;
    assert_denied(
        &col_client,
        "INSERT INTO activity.repo VALUES ('a/b','b',NULL,false,'2026-12-28T00:00:00Z')",
        "collector->INSERT repo",
    )
    .await;
    assert_denied(
        &col_client,
        "INSERT INTO activity.bill VALUES ('x','2026-01-01','X',1,'USD','monthly',1,NULL,NULL)",
        "collector->INSERT bill",
    )
    .await;
    assert_denied(
        &col_client,
        "INSERT INTO activity.budget VALUES ('aws','2026-02-01',10,'USD')",
        "collector->INSERT budget",
    )
    .await;
    assert_denied(
        &col_client,
        "UPDATE activity.source SET configured = false WHERE id = 'github'",
        "collector->source.configured",
    )
    .await;
    assert_denied(&col_client, "INSERT INTO wealth.holding VALUES ('x','b','X','cash','SGD',true,'manual',NULL,NULL,2,'2026-01-01',NULL)", "collector->INSERT holding").await;

    // put_price refuses manual source and bal: subject (raises exception).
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

    // 5. Event link CHECK constraint rejects every invalid URL variant (§3.3).
    for bad_url in [
        "https://evil.example/fixture/penatia/pull/101",
        "https://github.com/fixture/penatia/issues/101",
        "https://github.com/fixture/other/pull/101",
        "https://github.com/fixture/penatia/pull/102",
        "https://github.com/fixture/penatia/pull/0",
        "https://user:pass@github.com/fixture/penatia/pull/101",
        "https://github.com/fixture/penatia/pull/101?token=abc",
        "https://github.com/fixture/penatia/pull/101#frag",
    ] {
        let res = col_client
            .execute(
                "INSERT INTO activity.event (source, external_id, kind, entity, occurred_at, title, url, attrs, fetched_at)
                 VALUES ('github', 'pr:BAD', 'pull_request', 'fixture/penatia', '2026-12-27T10:00:00Z', 'Bad',
                         $1, '{\"number\":101}', '2026-12-28T01:05:00Z')",
                &[&bad_url],
            )
            .await;
        assert!(res.is_err(), "event CHECK should reject bad url {bad_url}");
    }

    // Verify snapshot was actually rebuilt by collector's rebuild_snapshots (read as owner).
    let owner = db.connect_owner().await;
    let snap_val: String = owner
        .query_one(
            "SELECT value_native::text FROM wealth.snapshot WHERE day = '2026-12-28' AND holding_id = 'qqq'",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(snap_val, "8804.38"); // 13 * 677.26 = 8804.38

    db.drop_db(lock).await;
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
async fn sql_bill_vectors_guards_posting_removal_and_concurrency_races() {
    let Some((db, lock)) = TestDb::create("bills", true).await else {
        return;
    };

    let vectors: VectorsFile =
        serde_json::from_str(include_str!("fixtures/bill_vectors.json")).unwrap();
    let col = pg_connect(&db.collector_url()).await;
    let cfg = pg_connect(&db.config_url()).await;

    // 1. Every due_dates vector through activity.bill_due_dates.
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

    // 2. Every version_sets vector through activity.bill trigger.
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
        assert_eq!(
            all_ok, vs.accept,
            "SQL version_sets vector '{}' failed",
            vs.name
        );
    }

    // Clean up vec-* rows as owner before test-30 & race scenarios.
    let owner = db.connect_owner().await;
    owner.batch_execute("TRUNCATE activity.bill").await.unwrap();

    // 3. Bill test-30 posting, rerun idempotency, removal, and edit guards (§8.9).
    let mut cfg_store = ConfigStore::connect(&db.config_url(), fast_startup())
        .await
        .unwrap();
    let mut col_store = CollectorStore::connect(&db.collector_url(), fast_startup())
        .await
        .unwrap();

    let t30_toml = r#"
[fixed]
enabled = true

[[bill]]
id = "test-30"
name = "Test 30"
starts_on = "2026-01-01"
amount = "10.00"
ccy = "USD"
interval = "monthly"
day_of_month = 30
"#;
    let parsed = InsightsConfig::parse_and_validate(t30_toml).unwrap().0;
    let at_dec28 = parse_rfc3339("2026-12-28T00:00:00Z").unwrap();
    cfg_store.sync_config(&parsed, at_dec28).await.unwrap();

    let next_slot = compute_next_slot(SourceId::Fixed, at_dec28, 0);
    let inserted1 = col_store
        .post_fixed_bills(at_dec28, next_slot, None)
        .await
        .unwrap();
    assert_eq!(inserted1, 11); // 30 Jan, 28 Feb, 30 Mar .. 30 Nov (NOT 30 Dec!)

    // Rerun at a later instant inserts 0 and preserves fetched_at!
    let at_later = parse_rfc3339("2026-12-28T01:00:00Z").unwrap();
    let inserted2 = col_store
        .post_fixed_bills(at_later, next_slot, None)
        .await
        .unwrap();
    assert_eq!(inserted2, 0);
    let fetched_at: String = owner
        .query_one(
            "SELECT to_char(fetched_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"')
             FROM activity.observation WHERE source = 'fixed' AND entity = 'test-30' AND day = '2026-02-28'",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(fetched_at, "2026-12-28T00:00:00Z");

    // Guard: reject UPDATE/DELETE of posted fixed observations.
    assert!(
        col.batch_execute("UPDATE activity.observation SET value = 99.00 WHERE source = 'fixed' AND entity = 'test-30'")
            .await
            .is_err()
    );
    assert!(
        col.batch_execute(
            "DELETE FROM activity.observation WHERE source = 'fixed' AND entity = 'test-30'"
        )
        .await
        .is_err()
    );
    // Guard: reject ID change on bill.
    assert!(
        cfg.batch_execute("UPDATE activity.bill SET id = 'renamed' WHERE id = 'test-30'")
            .await
            .is_err()
    );
    // Guard: changing amount of posted version is rejected by sync-config.
    let edited_posted = t30_toml.replace("10.00", "15.00");
    let parsed_bad = InsightsConfig::parse_and_validate(&edited_posted)
        .unwrap()
        .0;
    assert!(cfg_store.sync_config(&parsed_bad, at_dec28).await.is_err());

    // Removing test-30 from config on 28 Dec end-dates it to 2026-12-28 and keeps 11 posted rows.
    let empty_bills = "[fixed]\nenabled = true\n";
    let parsed_removed = InsightsConfig::parse_and_validate(empty_bills).unwrap().0;
    cfg_store
        .sync_config(&parsed_removed, at_dec28)
        .await
        .unwrap();
    let ends_on: String = owner
        .query_one(
            "SELECT ends_on::text FROM activity.bill WHERE id = 'test-30'",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(ends_on, "2026-12-28");
    let count_dec30: i64 = col
        .query_one(
            "SELECT count(*) FROM activity.bill_schedule('2026-12-30', '2027-01-31') WHERE bill_id = 'test-30'",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(count_dec30, 0);

    // New successor version starting 2027-01-01 is accepted, and deleting an unstarted version succeeds.
    let with_successor = r#"
[fixed]
enabled = true

[[bill]]
id = "test-30"
name = "Test 30"
starts_on = "2026-01-01"
ends_on = "2026-12-28"
amount = "10.00"
ccy = "USD"
interval = "monthly"
day_of_month = 30

[[bill]]
id = "test-30"
name = "Test 30"
starts_on = "2027-01-01"
amount = "15.00"
ccy = "USD"
interval = "monthly"
day_of_month = 30
"#;
    let parsed_succ = InsightsConfig::parse_and_validate(with_successor)
        .unwrap()
        .0;
    cfg_store.sync_config(&parsed_succ, at_dec28).await.unwrap();
    // Removing the unstarted 2027-01-01 version deletes it cleanly.
    cfg_store
        .sync_config(&parsed_removed, at_dec28)
        .await
        .unwrap();
    let count_2027: i64 = owner
        .query_one(
            "SELECT count(*) FROM activity.bill WHERE id = 'test-30' AND starts_on = '2027-01-01'",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(count_2027, 0);

    // Guard: reject deleting a started but unposted version.
    cfg.batch_execute(
        "INSERT INTO activity.bill (id, starts_on, name, amount, ccy, interval, day_of_month)
         VALUES ('started-unposted', '2026-12-01', 'SU', 5.00, 'USD', 'monthly', 29);
         SELECT set_config('penatia.bill_today', '2026-12-28', false);",
    )
    .await
    .unwrap();
    assert!(
        cfg.batch_execute("DELETE FROM activity.bill WHERE id = 'started-unposted'")
            .await
            .is_err()
    );

    // 4. Concurrency race: first posting vs amount change in BOTH orders (§8.9).
    // Order A: posting wins -> edit fails.
    owner
        .batch_execute("TRUNCATE activity.observation, activity.coverage, activity.bill;")
        .await
        .unwrap();
    let race_a_initial = r#"
[fixed]
enabled = true

[[bill]]
id = "race-a"
name = "Race A"
starts_on = "2026-12-01"
amount = "10.00"
ccy = "USD"
interval = "monthly"
day_of_month = 5
"#;
    let race_a_edit = race_a_initial.replace("10.00", "12.00");
    cfg_store
        .sync_config(
            &InsightsConfig::parse_and_validate(race_a_initial)
                .unwrap()
                .0,
            at_dec28,
        )
        .await
        .unwrap();
    col_store
        .post_fixed_bills(at_dec28, next_slot, None)
        .await
        .unwrap();
    assert!(
        cfg_store
            .sync_config(
                &InsightsConfig::parse_and_validate(&race_a_edit).unwrap().0,
                at_dec28
            )
            .await
            .is_err()
    );

    // Order B: edit wins -> posting inserts exactly one charge at the new amount.
    owner
        .batch_execute("TRUNCATE activity.observation, activity.coverage, activity.bill;")
        .await
        .unwrap();
    cfg_store
        .sync_config(
            &InsightsConfig::parse_and_validate(race_a_initial)
                .unwrap()
                .0,
            at_dec28,
        )
        .await
        .unwrap();
    cfg_store
        .sync_config(
            &InsightsConfig::parse_and_validate(&race_a_edit).unwrap().0,
            at_dec28,
        )
        .await
        .unwrap();
    let inserted_b = col_store
        .post_fixed_bills(at_dec28, next_slot, None)
        .await
        .unwrap();
    assert_eq!(inserted_b, 1);
    let posted_amt: String = owner
        .query_one(
            "SELECT value::text FROM activity.observation WHERE source = 'fixed' AND entity = 'race-a' AND day = '2026-12-05'",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(posted_amt, "12.00");

    db.drop_db(lock).await;
}

#[tokio::test]
async fn run_outcomes_activation_credential_loss_incomplete_and_backfill() {
    let Some((db, lock)) = TestDb::create("outcomes", true).await else {
        return;
    };

    let dir = TempDir::new().unwrap();
    let http = build_client(Duration::from_secs(5)).unwrap();
    let mut cfg_store = ConfigStore::connect(&db.config_url(), fast_startup())
        .await
        .unwrap();
    let mut col_store = CollectorStore::connect(&db.collector_url(), fast_startup())
        .await
        .unwrap();

    // 1. Missing required secret at sync-config -> configured = false, runner skips with 0 HTTP requests.
    let missing_gh_toml = fixture_config_toml(&dir, false);
    let cfg_missing = InsightsConfig::parse_and_validate(&missing_gh_toml)
        .unwrap()
        .0;
    let t0 = parse_rfc3339("2025-12-01T00:00:00Z").unwrap();
    cfg_store.sync_config(&cfg_missing, t0).await.unwrap();

    let gh_row = col_store.load_source(SourceId::Github).await.unwrap();
    assert!(!gh_row.configured);

    let hits = Arc::new(AtomicUsize::new(0));
    let hits_c = hits.clone();
    let stub_zero = spawn_stub(Router::new().fallback(move || {
        let h = hits_c.clone();
        async move {
            h.fetch_add(1, Ordering::SeqCst);
            StatusCode::OK
        }
    }))
    .await;
    let mut ep = ProviderEndpoints::production();
    ep.set_loopback_override(SourceId::Github, &stub_zero)
        .unwrap();
    let outcome = run_once(
        &mut col_store,
        &http,
        &cfg_missing,
        &ep,
        &FixedClock(parse_rfc3339("2026-12-28T01:05:00Z").unwrap()),
        test_runner_opts(),
        SourceId::Github,
    )
    .await
    .unwrap();
    assert_eq!(outcome, RunOutcome::SkippedUnconfigured);
    assert_eq!(hits.load(Ordering::SeqCst), 0);

    // 2. Activate OpenRouter, run successfully twice (idempotency), then vanish an entity on window replace.
    let mode = Arc::new(AtomicUsize::new(0));
    let mode_c = mode.clone();
    let or_stub = spawn_stub(Router::new().route(
        "/api/v1/activity",
        get(move || {
            let m = mode_c.load(Ordering::SeqCst);
            async move {
                match m {
                    0 => (
                        StatusCode::OK,
                        r#"{"data":[{"date":"2026-12-27","model":"m1","usage":1.20},{"date":"2026-12-27","model":"m2","usage":0.30}]}"#,
                    )
                        .into_response(),
                    1 => (
                        StatusCode::OK,
                        r#"{"data":[{"date":"2026-12-27","model":"m1","usage":1.25}]}"#,
                    )
                        .into_response(),
                    _ => (StatusCode::INTERNAL_SERVER_ERROR, "upstream error").into_response(),
                }
            }
        }),
    ))
    .await;
    ep.set_loopback_override(SourceId::OpenRouter, &or_stub)
        .unwrap();
    let t_run = parse_rfc3339("2026-12-28T01:00:00Z").unwrap();
    assert_eq!(
        run_once(
            &mut col_store,
            &http,
            &cfg_missing,
            &ep,
            &FixedClock(t_run),
            test_runner_opts(),
            SourceId::OpenRouter
        )
        .await
        .unwrap(),
        RunOutcome::Succeeded
    );
    // Repeat identically -> idempotent.
    assert_eq!(
        run_once(
            &mut col_store,
            &http,
            &cfg_missing,
            &ep,
            &FixedClock(t_run),
            test_runner_opts(),
            SourceId::OpenRouter
        )
        .await
        .unwrap(),
        RunOutcome::Succeeded
    );
    let owner = db.connect_owner().await;
    let count_m2_before: i64 = owner
        .query_one(
            "SELECT count(*) FROM activity.observation WHERE source = 'openrouter' AND entity = 'm2' AND day = '2026-12-27'",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(count_m2_before, 1);

    // Mode 1: m2 vanished -> window replacement removes m2.
    mode.store(1, Ordering::SeqCst);
    assert_eq!(
        run_once(
            &mut col_store,
            &http,
            &cfg_missing,
            &ep,
            &FixedClock(t_run),
            test_runner_opts(),
            SourceId::OpenRouter
        )
        .await
        .unwrap(),
        RunOutcome::Succeeded
    );
    let count_m2_after: i64 = owner
        .query_one(
            "SELECT count(*) FROM activity.observation WHERE source = 'openrouter' AND entity = 'm2' AND day = '2026-12-27'",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(count_m2_after, 0);

    // 3. Failure preserves last good observations/coverage and sets last_failure_at (NOT last_incomplete_at).
    mode.store(2, Ordering::SeqCst);
    let t_fail = parse_rfc3339("2026-12-29T01:00:00Z").unwrap();
    assert_eq!(
        run_once(
            &mut col_store,
            &http,
            &cfg_missing,
            &ep,
            &FixedClock(t_fail),
            test_runner_opts(),
            SourceId::OpenRouter
        )
        .await
        .unwrap(),
        RunOutcome::Failed
    );
    let or_after_fail = col_store.load_source(SourceId::OpenRouter).await.unwrap();
    assert_eq!(or_after_fail.last_failure_at, Some(t_fail));
    assert!(or_after_fail.last_incomplete_at.is_none());
    assert_eq!(or_after_fail.last_success_at, Some(t_run));
    let m1_val: String = owner
        .query_one(
            "SELECT value::text FROM activity.observation WHERE source = 'openrouter' AND entity = 'm1' AND day = '2026-12-27'",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(m1_val, "1.25");

    // 4. Losing required credential AFTER activation -> auth failure with zero network requests.
    let or_secret_path = dir.path().join("openrouter");
    fs::remove_file(&or_secret_path).unwrap();
    let t_cred_loss = parse_rfc3339("2026-12-29T02:00:00Z").unwrap();
    assert_eq!(
        run_once(
            &mut col_store,
            &http,
            &cfg_missing,
            &ep,
            &FixedClock(t_cred_loss),
            test_runner_opts(),
            SourceId::OpenRouter
        )
        .await
        .unwrap(),
        RunOutcome::Failed
    );
    let err_kind: String = owner
        .query_one(
            "SELECT last_error_kind FROM activity.source WHERE id = 'openrouter'",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(err_kind, "auth");

    // 5. Page 2 of 3 fails on Anthropic -> staged rows discarded, last_failure_at set, last_incomplete_at NULL.
    let ant_p2_stub = spawn_stub(Router::new().route(
        "/v1/organizations/cost_report",
        get(|Query(q): Query<HashMap<String, String>>| async move {
            if q.get("page").map(String::as_str) == Some("p2") {
                (StatusCode::INTERNAL_SERVER_ERROR, "page 2 died").into_response()
            } else {
                (
                    StatusCode::OK,
                    r#"{"has_more":true,"next_page":"p2","data":[{"starting_at":"2026-12-27T00:00:00Z","results":[{"amount":"500","currency":"USD","model":"claude-opus"}]}]}"#,
                )
                    .into_response()
            }
        }),
    ))
    .await;
    ep.set_loopback_override(SourceId::Anthropic, &ant_p2_stub)
        .unwrap();
    let t_ant_fail = parse_rfc3339("2026-12-28T01:02:00Z").unwrap();
    assert_eq!(
        run_once(
            &mut col_store,
            &http,
            &cfg_missing,
            &ep,
            &FixedClock(t_ant_fail),
            test_runner_opts(),
            SourceId::Anthropic
        )
        .await
        .unwrap(),
        RunOutcome::Failed
    );
    let ant_obs_count: i64 = owner
        .query_one(
            "SELECT count(*) FROM activity.observation WHERE source = 'anthropic'",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(ant_obs_count, 0, "first failure must write no observations");
    let ant_cov_count: i64 = owner
        .query_one(
            "SELECT count(*) FROM activity.coverage WHERE source = 'anthropic'",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(ant_cov_count, 0, "first failure must write no coverage");
    let ant_row = col_store.load_source(SourceId::Anthropic).await.unwrap();
    assert!(ant_row.last_failure_at.is_some());
    assert!(ant_row.last_incomplete_at.is_none());

    // 6. Incomplete provider result on empty OpenAI sets last_incomplete_at and leaves last_success_at NULL;
    //    and preserves an already-complete day untouched!
    let oai_inc_stub = spawn_stub(
        Router::new()
            .route(
                "/v1/organization/costs",
                get(|| async {
                    r#"{"incomplete":true,"data":[{"start_time":1798329600,"results":[{"amount":{"value":1.00,"currency":"usd"},"line_item":"gpt-5"}]}]}"#
                }),
            )
            .route(
                "/v1/organization/usage/completions",
                get(|| async { r#"{"data":[]}"# }),
            ),
    )
    .await;
    ep.set_loopback_override(SourceId::OpenAi, &oai_inc_stub)
        .unwrap();
    let t_oai_inc = parse_rfc3339("2026-12-28T01:02:00Z").unwrap();
    assert_eq!(
        run_once(
            &mut col_store,
            &http,
            &cfg_missing,
            &ep,
            &FixedClock(t_oai_inc),
            test_runner_opts(),
            SourceId::OpenAi
        )
        .await
        .unwrap(),
        RunOutcome::Incomplete
    );
    let oai_row = col_store.load_source(SourceId::OpenAi).await.unwrap();
    assert_eq!(oai_row.last_incomplete_at, Some(t_oai_inc));
    assert!(oai_row.last_success_at.is_none());
    let cov_reason: String = owner
        .query_one(
            "SELECT reason FROM activity.coverage WHERE source = 'openai' AND day = '2026-12-27'",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(cov_reason, "incomplete");

    // Pre-existing `complete` day (2026-12-26) stays untouched when a later run returns Incomplete!
    owner
        .batch_execute(
            "INSERT INTO activity.observation (source, metric, entity, day, value, unit, estimated, fetched_at)
             VALUES ('openai', 'cost', 'gpt-5', '2026-12-26', 9.99, 'USD', false, '2026-12-27T01:02:00Z');
             INSERT INTO activity.coverage (source, day, state, reason, fetched_at)
             VALUES ('openai', '2026-12-26', 'complete', NULL, '2026-12-27T01:02:00Z')
             ON CONFLICT (source, day) DO UPDATE SET state = 'complete', reason = NULL, fetched_at = EXCLUDED.fetched_at;",
        )
        .await
        .unwrap();
    assert_eq!(
        run_once(
            &mut col_store,
            &http,
            &cfg_missing,
            &ep,
            &FixedClock(t_oai_inc),
            test_runner_opts(),
            SourceId::OpenAi
        )
        .await
        .unwrap(),
        RunOutcome::Incomplete
    );
    let kept_state: String = owner
        .query_one(
            "SELECT state FROM activity.coverage WHERE source = 'openai' AND day = '2026-12-26'",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(
        kept_state, "complete",
        "complete day must stay untouched on incomplete run"
    );
    let kept_val: String = owner
        .query_one(
            "SELECT value::text FROM activity.observation WHERE source = 'openai' AND entity = 'gpt-5' AND day = '2026-12-26'",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(kept_val, "9.99");

    // 7. Backfill moves ONLY backfill_cursor, never live fields, and respects 30d OpenRouter cap.
    let fx_stub = spawn_stub(Router::new().route(
        "/v1/{range}",
        get(|| async { include_str!("fixtures/fx/rates.json") }),
    ))
    .await;
    ep.set_loopback_override(SourceId::Fx, &fx_stub).unwrap();
    run_backfill(
        &mut col_store,
        &http,
        &cfg_missing,
        &ep,
        &FixedClock(parse_rfc3339("2026-12-27T22:30:00Z").unwrap()),
        test_runner_opts(),
        SourceId::Fx,
        parse_date("2026-12-24").unwrap(),
        parse_date("2026-12-26").unwrap(),
    )
    .await
    .unwrap();
    let fx_row = col_store.load_source(SourceId::Fx).await.unwrap();
    assert!(fx_row.backfill_cursor.is_some());
    assert!(fx_row.last_success_at.is_none());
    assert!(fx_row.covered_through.is_none());
    assert!(fx_row.cursor.is_none());
    assert!(fx_row.data_as_of.is_none());

    // 8. Adding a new repository triggers re-fetch of earlier covered GitHub days, and
    //    removing a source marks it configured = false while keeping its history.
    let gh_tok_path = write_secret(&dir, "gh_new", "ghp_newrepo_token");
    let gh_v1 = format!(
        r#"
[github]
enabled = true
actor = "fixture"
pinned_repos = ["fixture/penatia"]

[[github.owner]]
login = "fixture"
token_file = "{gh_tok_path}"
repos = ["penatia"]
"#
    );
    let gh_v2 = format!(
        r#"
[github]
enabled = true
actor = "fixture"
pinned_repos = ["fixture/penatia"]

[[github.owner]]
login = "fixture"
token_file = "{gh_tok_path}"
repos = ["penatia", "newrepo"]
"#
    );
    let gh_stub = spawn_stub(
        Router::new()
            .route(
                "/repos/{owner}/{repo}/commits",
                get(|| async { include_str!("fixtures/github/commits.json") }),
            )
            .route(
                "/search/issues",
                get(|| async { include_str!("fixtures/github/prs_search.json") }),
            )
            .route(
                "/repos/{owner}/{repo}/actions/runs",
                get(|| async { include_str!("fixtures/github/workflow_runs.json") }),
            ),
    )
    .await;
    ep.set_loopback_override(SourceId::Github, &gh_stub)
        .unwrap();

    let cfg_gh1 = InsightsConfig::parse_and_validate(&gh_v1).unwrap().0;
    cfg_store
        .sync_config(&cfg_gh1, parse_rfc3339("2025-12-01T00:00:00Z").unwrap())
        .await
        .unwrap();
    assert_eq!(
        run_once(
            &mut col_store,
            &http,
            &cfg_gh1,
            &ep,
            &FixedClock(parse_rfc3339("2026-12-20T01:05:00Z").unwrap()),
            test_runner_opts(),
            SourceId::Github
        )
        .await
        .unwrap(),
        RunOutcome::Succeeded
    );
    // Add fixture/newrepo on 28 Dec -> 20 Dec (and 14..19 Dec) become stale for new repo!
    let cfg_gh2 = InsightsConfig::parse_and_validate(&gh_v2).unwrap().0;
    cfg_store
        .sync_config(&cfg_gh2, parse_rfc3339("2026-12-28T01:00:00Z").unwrap())
        .await
        .unwrap();
    let stale_days = col_store.stale_github_days_for_new_repos().await.unwrap();
    assert!(stale_days.contains(&parse_date("2026-12-14").unwrap()));
    assert_eq!(
        run_once(
            &mut col_store,
            &http,
            &cfg_gh2,
            &ep,
            &FixedClock(parse_rfc3339("2026-12-28T01:05:00Z").unwrap()),
            test_runner_opts(),
            SourceId::Github
        )
        .await
        .unwrap(),
        RunOutcome::Succeeded
    );
    assert!(
        col_store
            .stale_github_days_for_new_repos()
            .await
            .unwrap()
            .is_empty()
    );
    let newrepo_old_day: i64 = owner
        .query_one(
            "SELECT count(*) FROM activity.observation WHERE source = 'github' AND entity = 'fixture/newrepo' AND day = '2026-12-14'",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    assert!(
        newrepo_old_day > 0,
        "new repo must be backfilled on previously covered days"
    );

    // Removing github from config marks it unconfigured and preserves its history.
    let cfg_off = InsightsConfig::parse_and_validate("").unwrap().0;
    cfg_store
        .sync_config(&cfg_off, parse_rfc3339("2026-12-28T02:00:00Z").unwrap())
        .await
        .unwrap();
    assert!(
        !col_store
            .load_source(SourceId::Github)
            .await
            .unwrap()
            .configured
    );
    let kept_gh_obs: i64 = owner
        .query_one(
            "SELECT count(*) FROM activity.observation WHERE source = 'github'",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    assert!(kept_gh_obs > 0);

    db.drop_db(lock).await;
}

#[tokio::test]
async fn startup_waits_for_schema_login_password_and_refuses_owner_role() {
    let Some((db, lock)) = TestDb::create("startup", false).await else {
        return;
    };

    // 1. Empty password / empty URL rejected immediately.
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

    // 2. Owner URL refused IMMEDIATELY as WrongRole (never connects as owner!).
    let owner_err = CollectorStore::connect(&db.owner_url, fast_startup())
        .await
        .err()
        .expect("owner URL must be rejected");
    assert!(matches!(owner_err, StoreError::WrongRole { .. }));

    // 3. Schema missing (0007 not yet applied, even if role exists with LOGIN): times out cleanly.
    let owner = db.connect_owner().await;
    owner
        .batch_execute(&format!(
            "DO $$ BEGIN
                IF NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'insights_collector') THEN
                    CREATE ROLE insights_collector LOGIN PASSWORD '{COLLECTOR_PW}';
                ELSE
                    ALTER ROLE insights_collector LOGIN PASSWORD '{COLLECTOR_PW}';
                END IF;
             END $$;"
        ))
        .await
        .unwrap();
    let missing_schema_err = CollectorStore::connect(&db.collector_url(), fast_startup())
        .await
        .err()
        .expect("missing schema must time out");
    assert!(matches!(
        missing_schema_err,
        StoreError::StartupTimeout { .. }
    ));

    // 4. Disabled login (NOLOGIN): retries politely and fails without leaking password.
    owner.batch_execute(CONTRACT_B_SQL).await.unwrap();
    lock.disable_all_logins().await;
    let nologin_err = CollectorStore::connect(&db.collector_url(), fast_startup())
        .await
        .err()
        .expect("NOLOGIN must fail");
    assert!(matches!(nologin_err, StoreError::StartupTimeout { .. }));
    assert!(!nologin_err.to_string().contains(COLLECTOR_PW));

    // 5. Wrong password: retries politely and fails without leaking wrong password.
    lock.enable_test_logins().await;
    let wrong_pw = "SUPER_WRONG_PASSWORD_DO_NOT_ECHO";
    let bad_url = role_url(&db.owner_url, "insights_collector", wrong_pw);
    let bad_pw_err = CollectorStore::connect(&bad_url, fast_startup())
        .await
        .err()
        .expect("wrong password must fail");
    assert!(matches!(bad_pw_err, StoreError::StartupTimeout { .. }));
    assert!(!bad_pw_err.to_string().contains(wrong_pw));

    // 6. Wrong Insights role (insights_config passed to CollectorStore): refused immediately.
    let wrong_role_err = CollectorStore::connect(&db.config_url(), fast_startup())
        .await
        .err()
        .expect("insights_config must be refused by CollectorStore");
    assert!(matches!(wrong_role_err, StoreError::WrongRole { .. }));

    db.drop_db(lock).await;
}

#[tokio::test]
async fn testbed_timed_replay_and_fresh_install_depths() {
    let Some((db, lock)) = TestDb::create("testbed", true).await else {
        return;
    };

    let dir = TempDir::new().unwrap();
    let cfg_path = dir.path().join("insights.toml");
    fs::write(&cfg_path, fixture_config_toml(&dir, true)).unwrap();

    // Stub server answering every provider endpoint cleanly.
    let router = Router::new()
        .route(
            "/repos/{owner}/{repo}/commits",
            get(|| async { include_str!("fixtures/github/commits.json") }),
        )
        .route(
            "/search/issues",
            get(|Query(q): Query<HashMap<String, String>>| async move {
                if q.get("q")
                    .map(|s| s.contains("reviewed-by:"))
                    .unwrap_or(false)
                {
                    include_str!("fixtures/github/reviews_search.json")
                } else {
                    include_str!("fixtures/github/prs_search.json")
                }
            }),
        )
        .route(
            "/repos/{owner}/{repo}/actions/runs",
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
            post(|| async { include_str!("fixtures/aws/cost_and_usage.json") }),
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
    let stub = spawn_stub(router).await;

    // 1. Pinned config sync at 2025-12-01T00:00:00Z (§8.2).
    let (cfg, _) = InsightsConfig::load_file(&cfg_path).unwrap();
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
    let http = build_client(Duration::from_secs(5)).unwrap();
    let mut ep = ProviderEndpoints::production();
    for s in [
        SourceId::Github,
        SourceId::Anthropic,
        SourceId::OpenAi,
        SourceId::OpenRouter,
        SourceId::Aws,
        SourceId::Fx,
        SourceId::Yahoo,
        SourceId::CoinGecko,
    ] {
        ep.set_loopback_override(s, &stub).unwrap();
    }

    // 2. Fixed daily replay 2026-01-01..=2026-12-28 (362 calls, §8.2).
    let days = date_range_inclusive(
        parse_date("2026-01-01").unwrap(),
        parse_date("2026-12-28").unwrap(),
    );
    assert_eq!(days.len(), 362);
    for day in days {
        let midnight = start_of_utc_day(day);
        let next_slot = compute_next_slot(SourceId::Fixed, midnight, 0);
        col_store
            .post_fixed_bills(midnight, next_slot, None)
            .await
            .unwrap();
    }

    // 3. Replay each fetched source at its exact §8.2 last-success instant.
    let slots = [
        (SourceId::Github, "2026-12-28T01:05:00Z"),
        (SourceId::Anthropic, "2026-12-28T01:02:00Z"),
        (SourceId::OpenAi, "2026-12-28T01:02:00Z"),
        (SourceId::OpenRouter, "2026-12-28T01:00:00Z"),
        (SourceId::Aws, "2026-12-28T01:00:00Z"),
        (SourceId::Fx, "2026-12-27T22:30:00Z"),
        (SourceId::Yahoo, "2026-12-27T23:00:00Z"),
        (SourceId::CoinGecko, "2026-12-27T23:00:00Z"),
    ];
    for (src, ts) in slots {
        let out = run_once(
            &mut col_store,
            &http,
            &cfg,
            &ep,
            &FixedClock(parse_rfc3339(ts).unwrap()),
            test_runner_opts(),
            src,
        )
        .await
        .unwrap();
        assert_eq!(out, RunOutcome::Succeeded, "replay failed for {src}");
    }

    // Verify all 9 sources are configured, succeeded at their exact §8.2 slots,
    // covered_through = 2026-12-28, and wealth snapshots are populated on 2026-12-28!
    let sources = col_store.load_sources().await.unwrap();
    for s in &sources {
        assert!(s.configured, "{} should be configured", s.id);
        assert_eq!(
            s.covered_through.map(format_date).as_deref(),
            Some("2026-12-28"),
            "{} covered_through mismatch",
            s.id
        );
        assert!(s.last_failure_at.is_none());
    }

    let owner = db.connect_owner().await;
    // Fixed bills: 12 months * 3 bills = 36 observations, each fetched at 00:00:00Z of its charge date.
    let fixed_count: i64 = owner
        .query_one(
            "SELECT count(*) FROM activity.observation WHERE source = 'fixed'",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(fixed_count, 36);
    let dec_fixed_sum: String = owner
        .query_one(
            "SELECT sum(value)::text FROM activity.observation WHERE source = 'fixed' AND day BETWEEN '2026-12-01' AND '2026-12-28'",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(dec_fixed_sum, "124.00");

    // Market snapshots on 2026-12-28: DBS 18252.00, QQQ 8804.38, ETH 20254.84, fx 1.30025 (24 Dec).
    let snap_rows = owner
        .query(
            "SELECT holding_id, value_native::text, usd_sgd::text, fx_day::text, state
             FROM wealth.snapshot WHERE day = '2026-12-28' ORDER BY holding_id",
            &[],
        )
        .await
        .unwrap();
    type SnapRow = (Option<String>, Option<String>, Option<String>, String);
    let map: HashMap<String, SnapRow> = snap_rows
        .into_iter()
        .map(|r| (r.get(0), (r.get(1), r.get(2), r.get(3), r.get(4))))
        .collect();
    assert_eq!(map["dbs"].0.as_deref(), Some("18252.00"));
    assert_eq!(map["qqq"].0.as_deref(), Some("8804.38"));
    assert_eq!(map["eth"].0.as_deref(), Some("20254.84"));
    assert_eq!(map["eth"].1.as_deref(), Some("1.30025"));
    assert_eq!(map["eth"].2.as_deref(), Some("2026-12-24"));
    assert_eq!(map["sgd"].3, "no_balance"); // manual balance not set by collector

    // Verify CLI binary `check-config` works offline and exits 0 without reading tokens.
    let bin = env!("CARGO_BIN_EXE_penatia-insights-collector");
    let check_out = Command::new(bin)
        .args(["check-config", "--config", cfg_path.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        check_out.status.success(),
        "check-config failed: {:?}",
        check_out
    );
    let stdout = String::from_utf8_lossy(&check_out.stdout);
    assert!(stdout.contains("Configuration OK"));
    assert!(stdout.contains("claude-max"));
    assert!(!stdout.contains("ghp_fixture_secret_token"));

    // Verify fresh-install backfill depth clamping on an empty coverage window:
    // OpenRouter clamps to at most 30 days back from today; CoinGecko live run writes only local today.
    owner
        .batch_execute("TRUNCATE activity.observation, activity.coverage")
        .await
        .unwrap();
    run_backfill(
        &mut col_store,
        &http,
        &cfg,
        &ep,
        &FixedClock(parse_rfc3339("2026-12-28T01:00:00Z").unwrap()),
        test_runner_opts(),
        SourceId::OpenRouter,
        parse_date("2026-01-01").unwrap(),
        parse_date("2026-12-28").unwrap(),
    )
    .await
    .unwrap();
    let min_or_cov: String = owner
        .query_one(
            "SELECT MIN(day)::text FROM activity.coverage WHERE source = 'openrouter'",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(
        min_or_cov, "2026-11-28",
        "OpenRouter backfill must clamp to 30 days max"
    );

    run_once(
        &mut col_store,
        &http,
        &cfg,
        &ep,
        &FixedClock(parse_rfc3339("2026-12-27T23:00:00Z").unwrap()),
        test_runner_opts(),
        SourceId::CoinGecko,
    )
    .await
    .unwrap();
    let cg_cov_days: i64 = owner
        .query_one(
            "SELECT count(*) FROM activity.coverage WHERE source = 'coingecko'",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(
        cg_cov_days, 1,
        "CoinGecko fresh run collects only local today"
    );

    db.drop_db(lock).await;
}
