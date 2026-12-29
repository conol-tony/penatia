//! PostgreSQL storage integration tests for Penatia Insights (penatia#17).
//!
//! Covers Contract §3.2 (full privilege matrix under actual logins and default
//! privileges under cluster lock `7310017`), §3.3 (bill schedule vectors,
//! version guard trigger, fixed-observation guard, advisory-lock concurrency,
//! canonical event links), §8.2–§8.6 (exact base seed numbers at pinned T),
//! §8.7 (all 18 server overlays), and §8.9 (supplementary ledger/wealth/bill
//! edge cases).

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use penatia_insights::dates::{Day, Month};
use penatia_insights::money::Money;
use penatia_insights::ports::{
    CommitGate, ImportCommitParams, ImportPreviewParams, InsightsError, InsightsStore,
    OwnerHoldGuard,
};
use penatia_insights::types::{
    Attention, BalanceOverdueReason, BudgetState, CiState, ConfigState, CostPerPrReason,
    CreateTransactionRequest, DayState, DuplicateResolution, Flag, HoldingState, ImportWarning,
    PatchField, PatchTransactionRequest, PersonalState, PostManualBalanceRequest,
    PostManualPriceRequest, PriceSource, PutSubscriptionRequest, ResolveDuplicateRequest,
    RunResult, SeriesPointState, SetCategoryRequest, Status, SubscriptionAction, TxFlow, UsageKind,
    WealthCcy, WealthScope, WorstLevel,
};
use penatia_store::insights::{InsightsDb, InsightsDbConfig};
use penatia_store::{DbConfig, MIGRATIONS, Store};
use serde::Deserialize;
use tokio::sync::Mutex as AsyncMutex;
use tokio_postgres::NoTls;

const APP_PASSWORD: &str = "app' password";
const TELEMETRY_PASSWORD: &str = "telemetry-password";
const WEB_PASSWORD: &str = "test-insights-web";
const CONFIG_PASSWORD: &str = "test-insights-config";
const COLLECTOR_PASSWORD: &str = "test-insights-collector";

const ROLE_LOCK_KEY: i64 = 7_310_017;
const BILL_LOCK_KEY: i64 = 7_310_018;

/// Pinned clock T = 2026-12-28T01:12:00Z.
const T_MS: i64 = 1_798_420_320_000;

static DB_SEQ: AtomicU64 = AtomicU64::new(1);
static CONNECT_LOCK: AsyncMutex<()> = AsyncMutex::const_new(());

fn fixtures_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/insights")
}

fn read_fixture(rel: &str) -> String {
    let p = fixtures_dir().join(rel);
    std::fs::read_to_string(&p).unwrap_or_else(|e| panic!("read fixture {}: {e}", p.display()))
}

fn read_fixture_bytes(rel: &str) -> Vec<u8> {
    let p = fixtures_dir().join(rel);
    std::fs::read(&p).unwrap_or_else(|e| panic!("read fixture {}: {e}", p.display()))
}

fn replace_db_name(url: &str, db: &str) -> String {
    let (prefix, rest) = match url.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (url, None),
    };
    let slash = prefix.rfind('/').expect("database URL must contain /db");
    let mut out = format!("{}/{db}", &prefix[..slash]);
    if let Some(q) = rest {
        out.push('?');
        out.push_str(q);
    }
    out
}

fn postgres_db_url(url: &str) -> String {
    replace_db_name(url, "postgres")
}

struct NoopGuard;
impl OwnerHoldGuard for NoopGuard {}

fn allow_commit() -> CommitGate {
    Box::new(|| Box::pin(async { Ok(Box::new(NoopGuard) as Box<dyn OwnerHoldGuard>) }))
}

/// Session-scoped cluster advisory lock (`7310017`) on `postgres` DB (§3.2).
struct RoleLock {
    client: tokio_postgres::Client,
}

impl RoleLock {
    async fn acquire(base_url: &str) -> Self {
        let pg_url = postgres_db_url(base_url);
        let (client, conn) = tokio_postgres::connect(&pg_url, NoTls).await.unwrap();
        tokio::spawn(conn);
        client
            .execute("SELECT pg_advisory_lock($1)", &[&ROLE_LOCK_KEY])
            .await
            .unwrap();
        Self { client }
    }

    async fn establish_all_logins(&self) {
        self.client
            .batch_execute(&format!(
                "ALTER ROLE insights_web LOGIN PASSWORD '{WEB_PASSWORD}';
                 ALTER ROLE insights_config LOGIN PASSWORD '{CONFIG_PASSWORD}';
                 ALTER ROLE insights_collector LOGIN PASSWORD '{COLLECTOR_PASSWORD}';"
            ))
            .await
            .unwrap();
    }

    async fn restore_nologin(&self) {
        self.client
            .batch_execute(
                "ALTER ROLE insights_web NOLOGIN PASSWORD NULL;
                 ALTER ROLE insights_config NOLOGIN PASSWORD NULL;
                 ALTER ROLE insights_collector NOLOGIN PASSWORD NULL;",
            )
            .await
            .unwrap();
    }

    async fn release(self) {
        self.restore_nologin().await;
        let _ = self
            .client
            .execute("SELECT pg_advisory_unlock($1)", &[&ROLE_LOCK_KEY])
            .await;
    }
}

struct TestDb {
    admin_url: String,
    db_name: String,
    owner_url: String,
}

impl TestDb {
    async fn create(tag: &str) -> Option<Self> {
        let base_url = match std::env::var("PENATIA_TEST_DATABASE_URL") {
            Ok(v) if !v.is_empty() => v,
            _ => {
                eprintln!("skipped: PENATIA_TEST_DATABASE_URL is not set");
                return None;
            }
        };
        let seq = DB_SEQ.fetch_add(1, Ordering::Relaxed);
        let db_name = format!("penatia_ins_{tag}_{}_{seq}", std::process::id());
        let (client, conn) = tokio_postgres::connect(&base_url, NoTls).await.unwrap();
        tokio::spawn(conn);
        client
            .batch_execute(&format!("CREATE DATABASE \"{db_name}\""))
            .await
            .unwrap();
        let owner_url = replace_db_name(&base_url, &db_name);
        Some(Self {
            admin_url: base_url,
            db_name,
            owner_url,
        })
    }

    fn config(&self) -> DbConfig {
        DbConfig {
            owner_url: self.owner_url.clone(),
            app_password: APP_PASSWORD.to_owned(),
            telemetry_password: TELEMETRY_PASSWORD.to_owned(),
        }
    }

    async fn connect_store(&self) -> (Store, Vec<&'static str>) {
        let _guard = CONNECT_LOCK.lock().await;
        for attempt in 0..8 {
            match Store::connect(&self.config()).await {
                Ok(ok) => return ok,
                Err(err)
                    if attempt < 7 && format!("{err:?}").contains("tuple concurrently updated") =>
                {
                    tokio::time::sleep(std::time::Duration::from_millis(50 * (attempt + 1))).await;
                }
                Err(err) => panic!("Store::connect failed: {err:?}"),
            }
        }
        unreachable!()
    }

    async fn connect_owner(&self) -> tokio_postgres::Client {
        let (client, conn) = tokio_postgres::connect(&self.owner_url, NoTls)
            .await
            .unwrap();
        tokio::spawn(conn);
        client
    }

    async fn connect_role(&self, user: &str, password: &str) -> tokio_postgres::Client {
        let mut cfg: tokio_postgres::Config = self.owner_url.parse().unwrap();
        cfg.user(user).password(password);
        let (client, conn) = cfg.connect(NoTls).await.unwrap();
        tokio::spawn(conn);
        client
    }

    async fn connect_insights(&self) -> InsightsDb {
        InsightsDb::connect(&InsightsDbConfig {
            owner_url: self.owner_url.clone(),
            web_password: WEB_PASSWORD.to_owned(),
            collector_password: Some(COLLECTOR_PASSWORD.to_owned()),
            config_password: Some(CONFIG_PASSWORD.to_owned()),
        })
        .await
        .unwrap()
    }

    async fn exec_owner(&self, sql: &str) {
        let owner = self.connect_owner().await;
        owner.batch_execute(sql).await.unwrap();
    }

    async fn load_base(&self) {
        let sql = read_fixture("base.sql");
        self.exec_owner(&sql).await;
    }

    async fn load_overlay(&self, name: &str) {
        let sql = read_fixture(&format!("overlays/{name}.sql"));
        self.exec_owner(&sql).await;
    }

    async fn drop_db(self) {
        let (client, conn) = tokio_postgres::connect(&self.admin_url, NoTls)
            .await
            .unwrap();
        tokio::spawn(conn);
        let _ = client
            .execute(
                "SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE datname = $1",
                &[&self.db_name],
            )
            .await;
        let _ = client
            .batch_execute(&format!("DROP DATABASE IF EXISTS \"{}\"", self.db_name))
            .await;
    }
}

fn assert_perm_denied(res: Result<u64, tokio_postgres::Error>, context: &str) {
    match res {
        Ok(n) => panic!("{context}: expected permission denied, but succeeded with {n} rows"),
        Err(e) => {
            let db_msg = e
                .as_db_error()
                .map(|d| d.message().to_owned())
                .unwrap_or_else(|| format!("{e:?}"));
            assert!(
                e.code() == Some(&tokio_postgres::error::SqlState::INSUFFICIENT_PRIVILEGE)
                    && db_msg.contains("permission denied"),
                "{context}: expected permission denied (42501), got code={:?} msg={db_msg}",
                e.code()
            );
        }
    }
}

fn assert_query_perm_denied(
    res: Result<Vec<tokio_postgres::Row>, tokio_postgres::Error>,
    context: &str,
) {
    match res {
        Ok(rows) => {
            panic!(
                "{context}: expected permission denied, but succeeded with {} rows",
                rows.len()
            )
        }
        Err(e) => {
            let db_msg = e
                .as_db_error()
                .map(|d| d.message().to_owned())
                .unwrap_or_else(|| format!("{e:?}"));
            assert!(
                e.code() == Some(&tokio_postgres::error::SqlState::INSUFFICIENT_PRIVILEGE)
                    && db_msg.contains("permission denied"),
                "{context}: expected permission denied (42501), got code={:?} msg={db_msg}",
                e.code()
            );
        }
    }
}

// ============================================================================
// 1. Migration upgrade from 0006 and idempotent reapplication
// ============================================================================

#[tokio::test]
async fn migration_upgrade_and_idempotent_reapplication() {
    let Some(db) = TestDb::create("mig").await else {
        return;
    };
    let owner = db.connect_owner().await;

    // Apply 0001..0006 first
    for (name, sql) in &MIGRATIONS[..6] {
        owner
            .batch_execute(sql)
            .await
            .unwrap_or_else(|e| panic!("apply {name}: {e}"));
    }

    // Apply 0007 once
    let (name7, sql7) = MIGRATIONS[6];
    assert_eq!(name7, "0007_insights.sql");
    owner.batch_execute(sql7).await.expect("first 0007 apply");

    // Apply 0007 a second time (must be idempotent)
    owner
        .batch_execute(sql7)
        .await
        .expect("second 0007 apply must succeed idempotently");

    // Verify seeded counts
    let src_count: i64 = owner
        .query_one("SELECT count(*) FROM activity.source", &[])
        .await
        .unwrap()
        .get(0);
    assert_eq!(src_count, 9);

    let cat_count: i64 = owner
        .query_one("SELECT count(*) FROM ledger.category", &[])
        .await
        .unwrap()
        .get(0);
    assert_eq!(cat_count, 8);

    let setting_count: i64 = owner
        .query_one("SELECT count(*) FROM activity.setting", &[])
        .await
        .unwrap()
        .get(0);
    assert_eq!(setting_count, 3);

    let state_count: i64 = owner
        .query_one("SELECT count(*) FROM ledger.state", &[])
        .await
        .unwrap()
        .get(0);
    assert_eq!(state_count, 1);

    db.drop_db().await;
}

// ============================================================================
// 2. Full Contract §3.2 privilege matrix under actual logins + default privs
// ============================================================================

#[tokio::test]
async fn privilege_matrix_all_roles_and_default_privileges() {
    let Some(db) = TestDb::create("privs").await else {
        return;
    };
    let lock = RoleLock::acquire(&db.admin_url).await;
    let (_store, _applied) = db.connect_store().await;
    lock.establish_all_logins().await;

    let owner = db.connect_owner().await;
    let web = db.connect_role("insights_web", WEB_PASSWORD).await;
    let cfg = db.connect_role("insights_config", CONFIG_PASSWORD).await;
    let col = db
        .connect_role("insights_collector", COLLECTOR_PASSWORD)
        .await;
    let app = db.connect_role("penatia_app", APP_PASSWORD).await;
    let tel = db
        .connect_role("penatia_telemetry", TELEMETRY_PASSWORD)
        .await;

    // Seed minimal config via insights_config to exercise real operations
    cfg.execute(
        "INSERT INTO activity.repo (id, name, slot, hidden, added_at)
         VALUES ('fixture/p', 'p', 1, false, TIMESTAMPTZ '2026-01-01T00:00:00Z')",
        &[],
    )
    .await
    .expect("config insert repo");
    cfg.execute(
        "INSERT INTO activity.bill (id, starts_on, name, amount, ccy, interval, day_of_month)
         VALUES ('b1', DATE '2026-01-01', 'Bill 1', 10.00, 'USD', 'monthly', 5)",
        &[],
    )
    .await
    .expect("config insert bill");
    // Unstarted bill version deleted by config with penatia.bill_today set
    cfg.batch_execute(
        "BEGIN;
         SELECT set_config('penatia.bill_today', '2025-12-01', true);
         DELETE FROM activity.bill WHERE id = 'b1' AND starts_on = DATE '2026-01-01';
         COMMIT;",
    )
    .await
    .expect("config delete unstarted bill");
    cfg.execute(
        "INSERT INTO activity.budget (scope, effective_from, amount, ccy)
         VALUES ('anthropic', DATE '2026-01-01', 100.00, 'USD')",
        &[],
    )
    .await
    .expect("config insert budget");
    cfg.execute(
        "UPDATE activity.setting SET value = '480' WHERE key = 'local_utc_offset_minutes'",
        &[],
    )
    .await
    .expect("config update setting");
    cfg.execute(
        "UPDATE activity.source SET configured = true, interval_s = 3600, lag_s = 0, estimated = false, note = 'ok'
         WHERE id = 'github'",
        &[],
    )
    .await
    .expect("config update source config columns");
    cfg.execute(
        "INSERT INTO wealth.account (id, name, sort) VALUES ('a1', 'Cash', 1), ('a2', 'Broker', 2)",
        &[],
    )
    .await
    .expect("config insert wealth.account");
    cfg.execute(
        "INSERT INTO wealth.holding (id, account_id, name, class, ccy, liquid, kind, sort, opened_on)
         VALUES ('h_man', 'a1', 'SGD Cash', 'cash', 'SGD', true, 'manual', 1, DATE '2026-12-01')",
        &[],
    )
    .await
    .expect("config insert manual holding");
    cfg.execute(
        "INSERT INTO wealth.holding (id, account_id, name, class, ccy, liquid, kind, symbol, price_source, sort, opened_on)
         VALUES ('h_mkt', 'a2', 'QQQ', 'equities', 'USD', true, 'market', 'QQQ', 'yahoo', 2, DATE '2026-12-01'),
                ('h_eth', 'a2', 'ETH', 'crypto', 'USD', true, 'market', 'ethereum', 'coingecko', 3, DATE '2026-12-01')",
        &[],
    )
    .await
    .expect("config insert market holding");
    cfg.execute(
        "INSERT INTO wealth.position (holding_id, as_of, quantity, cost_total)
         VALUES ('h_mkt', DATE '2026-12-01', 10, 1000.00)",
        &[],
    )
    .await
    .expect("config insert position");
    cfg.execute("SELECT wealth.refresh_after_config(DATE '2026-12-28')", &[])
        .await
        .expect("config refresh_after_config");

    // --- insights_collector positive ---
    col.execute(
        "INSERT INTO activity.observation (source, metric, entity, day, value, unit, estimated, fetched_at)
         VALUES ('github', 'commits', 'fixture/p', DATE '2026-12-27', 3, 'count', false, TIMESTAMPTZ '2026-12-28T00:00:00Z')",
        &[],
    )
    .await
    .expect("collector insert observation");
    col.execute(
        "DELETE FROM activity.observation WHERE source = 'github' AND day = DATE '2026-12-27'",
        &[],
    )
    .await
    .expect("collector delete non-fixed observation");
    col.execute(
        "INSERT INTO activity.coverage (source, day, state, reason, fetched_at)
         VALUES ('github', DATE '2026-12-27', 'complete', NULL, TIMESTAMPTZ '2026-12-28T00:00:00Z')",
        &[],
    )
    .await
    .expect("collector insert coverage");
    col.execute(
        "INSERT INTO activity.event (source, external_id, kind, entity, occurred_at, title, url, attrs, fetched_at)
         VALUES ('github', 'pr:F1', 'pull_request', 'fixture/p', TIMESTAMPTZ '2026-12-27T10:00:00Z',
                 'PR 1', 'https://github.com/fixture/p/pull/1', '{\"number\":1}'::jsonb, TIMESTAMPTZ '2026-12-28T00:00:00Z')",
        &[],
    )
    .await
    .expect("collector insert event");
    col.execute(
        "UPDATE activity.source SET last_attempt_at = TIMESTAMPTZ '2026-12-28T00:00:00Z', last_success_at = TIMESTAMPTZ '2026-12-28T00:00:00Z'
         WHERE id = 'github'",
        &[],
    )
    .await
    .expect("collector update run-state cols");
    col.query("SELECT id FROM wealth.holding", &[])
        .await
        .expect("collector select holding");
    col.query("SELECT holding_id FROM wealth.position", &[])
        .await
        .expect("collector select position");
    col.execute(
        "SELECT wealth.put_price('QQQ', DATE '2026-12-27', 'yahoo', 650.00, 'USD', TIMESTAMPTZ '2026-12-28T00:00:00Z')",
        &[],
    )
    .await
    .expect("collector put_price yahoo");
    col.execute(
        "SELECT wealth.put_price('ethereum', DATE '2026-12-27', 'coingecko', 1500.00, 'USD', TIMESTAMPTZ '2026-12-28T00:00:00Z')",
        &[],
    )
    .await
    .expect("collector put_price coingecko");
    col.execute(
        "SELECT wealth.rebuild_snapshots(DATE '2026-12-27', DATE '2026-12-28')",
        &[],
    )
    .await
    .expect("collector rebuild_snapshots");
    col.query(
        "SELECT bill_id FROM activity.bill_schedule(DATE '2026-12-01', DATE '2026-12-31')",
        &[],
    )
    .await
    .expect("collector bill_schedule");
    col.query(
        "SELECT * FROM activity.bill_due_dates(DATE '2026-01-01', NULL, 'monthly', 15, NULL, DATE '2026-12-01', DATE '2026-12-31')",
        &[],
    )
    .await
    .expect("collector bill_due_dates");
    col.query(
        "SELECT activity.event_link('github', 'pull_request', 'fixture/p', 'pr:F1', '{\"number\":1}'::jsonb)",
        &[],
    )
    .await
    .expect("collector event_link");

    // put_price MUST refuse manual source and bal: subject
    assert!(
        col.execute(
            "SELECT wealth.put_price('px:QQQ', DATE '2026-12-27', 'manual', 650.00, 'USD', TIMESTAMPTZ '2026-12-28T00:00:00Z')",
            &[],
        )
        .await
        .is_err(),
        "put_price must reject manual source"
    );
    assert!(
        col.execute(
            "SELECT wealth.put_price('bal:h_man', DATE '2026-12-27', 'yahoo', 500.00, 'SGD', TIMESTAMPTZ '2026-12-28T00:00:00Z')",
            &[],
        )
        .await
        .is_err(),
        "put_price must reject bal: subject"
    );

    // --- insights_web positive ---
    web.query("SELECT id FROM activity.source", &[])
        .await
        .expect("web select source");
    web.query("SELECT subject FROM wealth.valuation", &[])
        .await
        .expect("web select valuation");
    web.query("SELECT holding_id FROM wealth.snapshot", &[])
        .await
        .expect("web select snapshot");
    web.execute(
        "SELECT wealth.set_manual_balance('h_man', DATE '2026-12-27', 1234.56, DATE '2026-12-28', TIMESTAMPTZ '2026-12-28T01:00:00Z')",
        &[],
    )
    .await
    .expect("web set_manual_balance");
    web.execute(
        "SELECT wealth.set_manual_price('h_mkt', DATE '2026-12-27', 660.00, DATE '2026-12-28', TIMESTAMPTZ '2026-12-28T01:00:00Z')",
        &[],
    )
    .await
    .expect("web set_manual_price");
    web.execute("SELECT wealth.ensure_snapshots(DATE '2026-12-28')", &[])
        .await
        .expect("web ensure_snapshots");

    // Ledger inserts with default identity ids (before AND after setval as owner)
    web.execute("UPDATE ledger.state SET id = true WHERE id = true", &[])
        .await
        .expect("web update ledger.state");
    let b_id: i64 = web
        .query_one(
            "INSERT INTO ledger.import_batch (account, file_name, file_sha256, parser, rows_new, rows_duplicate, rows_rejected, imported_at)
             VALUES ('dbs-savings', 'a.csv', decode(repeat('11', 32), 'hex'), 'dbs-v1', 0, 0, 0, TIMESTAMPTZ '2026-12-28T00:00:00Z')
             RETURNING id",
            &[],
        )
        .await
        .expect("web insert import_batch")
        .get(0);
    assert_eq!(b_id, 1);

    let r_id: i64 = web
        .query_one(
            "INSERT INTO ledger.rule (pattern, match_type, category, priority, created_at)
             VALUES ('CAFE', 'contains', 'Dining', 10, TIMESTAMPTZ '2026-12-28T00:00:00Z')
             RETURNING id",
            &[],
        )
        .await
        .expect("web insert rule")
        .get(0);
    assert_eq!(r_id, 1);

    let t1: i64 = web
        .query_one(
            "INSERT INTO ledger.transaction (account, booked_on, amount, ccy, description, merchant, flow, origin, fingerprint, created_at, updated_at)
             VALUES ('dbs-savings', DATE '2026-12-27', -10.00, 'SGD', 'Cafe', 'Cafe', 'spend', 'manual', 'manual:priv1', TIMESTAMPTZ '2026-12-28T00:00:00Z', TIMESTAMPTZ '2026-12-28T00:00:00Z')
             RETURNING id",
            &[],
        )
        .await
        .expect("web insert tx 1")
        .get(0);
    let t2: i64 = web
        .query_one(
            "INSERT INTO ledger.transaction (account, booked_on, amount, ccy, description, merchant, flow, origin, fingerprint, created_at, updated_at)
             VALUES ('dbs-savings', DATE '2026-12-27', -10.00, 'SGD', 'Cafe 2', 'Cafe 2', 'spend', 'csv', 'csv:priv2', TIMESTAMPTZ '2026-12-28T00:00:00Z', TIMESTAMPTZ '2026-12-28T00:00:00Z')
             RETURNING id",
            &[],
        )
        .await
        .expect("web insert tx 2")
        .get(0);
    web.execute(
        "INSERT INTO ledger.duplicate_pair (manual_id, bank_id, decided_at)
         VALUES ($1, $2, TIMESTAMPTZ '2026-12-28T00:00:00Z')",
        &[&t1, &t2],
    )
    .await
    .expect("web insert duplicate_pair");
    web.execute(
        "INSERT INTO ledger.subscription_decision (merchant_key, decision, decided_at)
         VALUES ('CAFE', 'confirmed', TIMESTAMPTZ '2026-12-28T00:00:00Z')",
        &[],
    )
    .await
    .expect("web insert subscription_decision");
    web.execute(
        "DELETE FROM ledger.subscription_decision WHERE merchant_key = 'CAFE'",
        &[],
    )
    .await
    .expect("web delete subscription_decision");

    // Seed explicit id + setval as owner, then verify web default-id insert continues at 1001
    owner
        .batch_execute(
            "INSERT INTO ledger.import_batch (id, account, file_name, file_sha256, parser, rows_new, rows_duplicate, rows_rejected, imported_at)
             VALUES (500, 'dbs-savings', 'seed.csv', decode(repeat('22', 32), 'hex'), 'dbs-v1', 0, 0, 0, TIMESTAMPTZ '2026-12-28T00:00:00Z');
             SELECT setval(pg_get_serial_sequence('ledger.import_batch', 'id'), 1000);
             SELECT setval(pg_get_serial_sequence('ledger.rule', 'id'), 1000);
             SELECT setval(pg_get_serial_sequence('ledger.transaction', 'id'), 1000);",
        )
        .await
        .unwrap();
    let b_next: i64 = web
        .query_one(
            "INSERT INTO ledger.import_batch (account, file_name, file_sha256, parser, rows_new, rows_duplicate, rows_rejected, imported_at)
             VALUES ('dbs-savings', 'b.csv', decode(repeat('33', 32), 'hex'), 'dbs-v1', 0, 0, 0, TIMESTAMPTZ '2026-12-28T00:00:00Z')
             RETURNING id",
            &[],
        )
        .await
        .expect("web insert import_batch after setval")
        .get(0);
    assert_eq!(b_next, 1001);
    let r_next: i64 = web
        .query_one(
            "INSERT INTO ledger.rule (pattern, match_type, category, priority, created_at)
             VALUES ('DINER', 'contains', 'Dining', 20, TIMESTAMPTZ '2026-12-28T00:00:00Z')
             RETURNING id",
            &[],
        )
        .await
        .expect("web insert rule after setval")
        .get(0);
    assert_eq!(r_next, 1001);
    let t_next: i64 = web
        .query_one(
            "INSERT INTO ledger.transaction (account, booked_on, amount, ccy, description, merchant, flow, origin, fingerprint, created_at, updated_at)
             VALUES ('dbs-savings', DATE '2026-12-27', -5.00, 'SGD', 'Tea', 'Tea', 'spend', 'manual', 'manual:priv3', TIMESTAMPTZ '2026-12-28T00:00:00Z', TIMESTAMPTZ '2026-12-28T00:00:00Z')
             RETURNING id",
            &[],
        )
        .await
        .expect("web insert tx after setval")
        .get(0);
    assert_eq!(t_next, 1001);

    // --- insights_web DENIALS ---
    assert_perm_denied(
        web.execute(
            "INSERT INTO activity.observation (source, metric, entity, day, value, unit, estimated, fetched_at)
             VALUES ('github', 'commits', 'fixture/p', DATE '2026-12-27', 1, 'count', false, TIMESTAMPTZ '2026-12-28T00:00:00Z')",
            &[],
        ).await,
        "web insert activity.observation",
    );
    assert_perm_denied(
        web.execute(
            "UPDATE activity.source SET configured = false WHERE id = 'github'",
            &[],
        )
        .await,
        "web update activity.source",
    );
    for (tbl, ins_sql, upd_sql, del_sql) in [
        (
            "wealth.valuation",
            "INSERT INTO wealth.valuation (subject, day, ccy, value, source, fetched_at) VALUES ('px:QQQ', DATE '2026-12-26', 'USD', 1, 'manual', TIMESTAMPTZ '2026-12-28T00:00:00Z')",
            "UPDATE wealth.valuation SET value = 1",
            "DELETE FROM wealth.valuation",
        ),
        (
            "wealth.snapshot",
            "INSERT INTO wealth.snapshot (day, holding_id, state) VALUES (DATE '2026-12-26', 'h_man', 'ok')",
            "UPDATE wealth.snapshot SET state = 'ok'",
            "DELETE FROM wealth.snapshot",
        ),
    ] {
        assert_perm_denied(
            web.execute(ins_sql, &[]).await,
            &format!("web insert {tbl}"),
        );
        assert_perm_denied(
            web.execute(upd_sql, &[]).await,
            &format!("web update {tbl}"),
        );
        assert_perm_denied(
            web.execute(del_sql, &[]).await,
            &format!("web delete {tbl}"),
        );
    }
    assert_perm_denied(
        web.execute(
            "SELECT wealth.put_price('px:QQQ', DATE '2026-12-27', 'USD', 1, 'yahoo', TIMESTAMPTZ '2026-12-28T00:00:00Z')",
            &[],
        ).await,
        "web put_price",
    );
    assert_perm_denied(
        web.execute(
            "SELECT wealth.rebuild_snapshots(DATE '2026-12-27', DATE '2026-12-28')",
            &[],
        )
        .await,
        "web rebuild_snapshots",
    );
    assert_perm_denied(
        web.execute("SELECT wealth.refresh_after_config(DATE '2026-12-28')", &[])
            .await,
        "web refresh_after_config",
    );
    assert_query_perm_denied(
        web.query("SELECT id FROM app.principals", &[]).await,
        "web select app.principals",
    );

    // --- insights_config DENIALS ---
    assert_query_perm_denied(
        cfg.query("SELECT name FROM ledger.category", &[]).await,
        "config select ledger.category",
    );
    assert_query_perm_denied(
        cfg.query("SELECT id FROM ledger.transaction", &[]).await,
        "config select ledger.transaction",
    );
    for (tbl, sel_sql, ins_sql, upd_sql, del_sql) in [
        (
            "wealth.valuation",
            "SELECT subject FROM wealth.valuation",
            "INSERT INTO wealth.valuation (subject, day, ccy, value, source, fetched_at) VALUES ('px:QQQ', DATE '2026-12-26', 'USD', 1, 'manual', TIMESTAMPTZ '2026-12-28T00:00:00Z')",
            "UPDATE wealth.valuation SET value = 1",
            "DELETE FROM wealth.valuation",
        ),
        (
            "wealth.snapshot",
            "SELECT holding_id FROM wealth.snapshot",
            "INSERT INTO wealth.snapshot (day, holding_id, state) VALUES (DATE '2026-12-26', 'h_man', 'ok')",
            "UPDATE wealth.snapshot SET state = 'ok'",
            "DELETE FROM wealth.snapshot",
        ),
    ] {
        assert_query_perm_denied(
            cfg.query(sel_sql, &[]).await,
            &format!("config select {tbl}"),
        );
        assert_perm_denied(
            cfg.execute(ins_sql, &[]).await,
            &format!("config insert {tbl}"),
        );
        assert_perm_denied(
            cfg.execute(upd_sql, &[]).await,
            &format!("config update {tbl}"),
        );
        assert_perm_denied(
            cfg.execute(del_sql, &[]).await,
            &format!("config delete {tbl}"),
        );
    }
    assert_query_perm_denied(
        cfg.query("SELECT source FROM activity.observation", &[])
            .await,
        "config select observation",
    );
    assert_query_perm_denied(
        cfg.query("SELECT source FROM activity.coverage", &[]).await,
        "config select coverage",
    );
    assert_query_perm_denied(
        cfg.query("SELECT source FROM activity.event", &[]).await,
        "config select event",
    );
    assert_perm_denied(
        cfg.execute(
            "INSERT INTO activity.observation (source, metric, entity, day, value, unit, estimated, fetched_at)
             VALUES ('github', 'commits', 'fixture/p', DATE '2026-12-27', 1, 'count', false, TIMESTAMPTZ '2026-12-28T00:00:00Z')",
            &[],
        ).await,
        "config insert observation",
    );
    assert_perm_denied(
        cfg.execute(
            "UPDATE activity.source SET cursor = '{}'::jsonb WHERE id = 'github'",
            &[],
        )
        .await,
        "config update source.cursor",
    );
    assert_perm_denied(
        cfg.execute(
            "SELECT wealth.set_manual_balance('h_man', DATE '2026-12-27', 1, DATE '2026-12-28', TIMESTAMPTZ '2026-12-28T00:00:00Z')",
            &[],
        ).await,
        "config set_manual_balance",
    );
    assert_perm_denied(
        cfg.execute(
            "SELECT wealth.set_manual_price('h_mkt', DATE '2026-12-27', 1, DATE '2026-12-28', TIMESTAMPTZ '2026-12-28T00:00:00Z')",
            &[],
        ).await,
        "config set_manual_price",
    );
    assert_perm_denied(
        cfg.execute(
            "SELECT wealth.put_price('px:QQQ', DATE '2026-12-27', 'USD', 1, 'yahoo', TIMESTAMPTZ '2026-12-28T00:00:00Z')",
            &[],
        ).await,
        "config put_price",
    );
    assert_perm_denied(
        cfg.execute(
            "SELECT wealth.rebuild_snapshots(DATE '2026-12-27', DATE '2026-12-28')",
            &[],
        )
        .await,
        "config rebuild_snapshots",
    );
    assert_perm_denied(
        cfg.execute("SELECT wealth.ensure_snapshots(DATE '2026-12-28')", &[])
            .await,
        "config ensure_snapshots",
    );
    assert_query_perm_denied(
        cfg.query(
            "SELECT * FROM activity.bill_schedule(DATE '2026-12-01', DATE '2026-12-31')",
            &[],
        )
        .await,
        "config bill_schedule",
    );

    // --- insights_collector DENIALS ---
    assert_query_perm_denied(
        col.query("SELECT name FROM ledger.category", &[]).await,
        "collector select ledger.category",
    );
    for (tbl, sel_sql, ins_sql, upd_sql, del_sql) in [
        (
            "wealth.valuation",
            "SELECT subject FROM wealth.valuation",
            "INSERT INTO wealth.valuation (subject, day, ccy, value, source, fetched_at) VALUES ('px:QQQ', DATE '2026-12-26', 'USD', 1, 'manual', TIMESTAMPTZ '2026-12-28T00:00:00Z')",
            "UPDATE wealth.valuation SET value = 1",
            "DELETE FROM wealth.valuation",
        ),
        (
            "wealth.snapshot",
            "SELECT holding_id FROM wealth.snapshot",
            "INSERT INTO wealth.snapshot (day, holding_id, state) VALUES (DATE '2026-12-26', 'h_man', 'ok')",
            "UPDATE wealth.snapshot SET state = 'ok'",
            "DELETE FROM wealth.snapshot",
        ),
    ] {
        assert_query_perm_denied(
            col.query(sel_sql, &[]).await,
            &format!("collector select {tbl}"),
        );
        assert_perm_denied(
            col.execute(ins_sql, &[]).await,
            &format!("collector insert {tbl}"),
        );
        assert_perm_denied(
            col.execute(upd_sql, &[]).await,
            &format!("collector update {tbl}"),
        );
        assert_perm_denied(
            col.execute(del_sql, &[]).await,
            &format!("collector delete {tbl}"),
        );
    }
    assert_perm_denied(
        col.execute(
            "SELECT wealth.set_manual_balance('h_man', DATE '2026-12-27', 1, DATE '2026-12-28', TIMESTAMPTZ '2026-12-28T00:00:00Z')",
            &[],
        ).await,
        "collector set_manual_balance",
    );
    assert_perm_denied(
        col.execute(
            "SELECT wealth.set_manual_price('h_mkt', DATE '2026-12-27', 1, DATE '2026-12-28', TIMESTAMPTZ '2026-12-28T00:00:00Z')",
            &[],
        ).await,
        "collector set_manual_price",
    );
    assert_perm_denied(
        col.execute("SELECT wealth.ensure_snapshots(DATE '2026-12-28')", &[])
            .await,
        "collector ensure_snapshots",
    );
    assert_perm_denied(
        col.execute("SELECT wealth.refresh_after_config(DATE '2026-12-28')", &[])
            .await,
        "collector refresh_after_config",
    );
    assert_perm_denied(
        col.execute(
            "INSERT INTO activity.repo (id, name, added_at) VALUES ('x/y', 'y', TIMESTAMPTZ '2026-12-28T00:00:00Z')",
            &[],
        ).await,
        "collector insert repo",
    );
    assert_perm_denied(
        col.execute(
            "INSERT INTO activity.bill (id, starts_on, name, amount, ccy, interval, day_of_month)
             VALUES ('b2', DATE '2026-01-01', 'B2', 10, 'USD', 'monthly', 1)",
            &[],
        )
        .await,
        "collector insert bill",
    );
    assert_perm_denied(
        col.execute(
            "INSERT INTO activity.budget (scope, effective_from, amount, ccy) VALUES ('aws', DATE '2026-01-01', 10, 'USD')",
            &[],
        ).await,
        "collector insert budget",
    );
    assert_perm_denied(
        col.execute(
            "UPDATE activity.source SET configured = false WHERE id = 'github'",
            &[],
        )
        .await,
        "collector update source.configured",
    );
    assert_perm_denied(
        col.execute(
            "INSERT INTO wealth.holding (id, account_id, name, class, ccy, liquid, kind, opened_on)
             VALUES ('h2', 'a1', 'X', 'cash', 'SGD', true, 'manual', DATE '2026-12-01')",
            &[],
        )
        .await,
        "collector insert holding",
    );

    // --- penatia_app and penatia_telemetry DENIALS ---
    for (rname, cli) in [("penatia_app", &app), ("penatia_telemetry", &tel)] {
        assert_query_perm_denied(
            cli.query("SELECT id FROM activity.source", &[]).await,
            &format!("{rname} select activity.source"),
        );
        assert_query_perm_denied(
            cli.query("SELECT name FROM ledger.category", &[]).await,
            &format!("{rname} select ledger.category"),
        );
        assert_query_perm_denied(
            cli.query("SELECT id FROM wealth.holding", &[]).await,
            &format!("{rname} select wealth.holding"),
        );
        assert_perm_denied(
            cli.execute("SELECT wealth.ensure_snapshots(DATE '2026-12-28')", &[])
                .await,
            &format!("{rname} ensure_snapshots"),
        );
        assert_perm_denied(
            cli.execute(
                "SELECT wealth.rebuild_snapshots(DATE '2026-12-27', DATE '2026-12-28')",
                &[],
            )
            .await,
            &format!("{rname} rebuild_snapshots"),
        );
        assert_perm_denied(
            cli.execute("SELECT wealth.refresh_after_config(DATE '2026-12-28')", &[])
                .await,
            &format!("{rname} refresh_after_config"),
        );
        assert_query_perm_denied(
            cli.query(
                "SELECT * FROM activity.bill_schedule(DATE '2026-12-01', DATE '2026-12-31')",
                &[],
            )
            .await,
            &format!("{rname} bill_schedule"),
        );
    }

    // --- Default privileges check (SET ROLE penatia_insights_owner) ---
    owner
        .batch_execute(
            "SET ROLE penatia_insights_owner;
             CREATE TABLE activity.future_tbl (id int);
             CREATE TABLE ledger.future_tbl (id bigint GENERATED BY DEFAULT AS IDENTITY);
             CREATE TABLE wealth.future_tbl (id int);
             CREATE FUNCTION activity.future_fn() RETURNS int LANGUAGE sql AS 'SELECT 1';
             CREATE FUNCTION wealth.future_fn() RETURNS int LANGUAGE sql AS 'SELECT 1';
             RESET ROLE;",
        )
        .await
        .expect("owner creates future objects");

    // insights_web can SELECT all three future tables and read/advance future ledger sequence
    web.query("SELECT id FROM activity.future_tbl", &[])
        .await
        .expect("web select activity.future_tbl");
    web.query("SELECT id FROM ledger.future_tbl", &[])
        .await
        .expect("web select ledger.future_tbl");
    web.query("SELECT id FROM wealth.future_tbl", &[])
        .await
        .expect("web select wealth.future_tbl");
    web.query(
        "SELECT nextval(pg_get_serial_sequence('ledger.future_tbl', 'id'))",
        &[],
    )
    .await
    .expect("web nextval ledger future sequence");

    // PUBLIC, collector, config, web cannot execute future functions; collector/config/app cannot read future tables
    for (rname, cli) in [
        ("insights_web", &web),
        ("insights_collector", &col),
        ("insights_config", &cfg),
        ("penatia_app", &app),
    ] {
        assert_query_perm_denied(
            cli.query("SELECT activity.future_fn()", &[]).await,
            &format!("{rname} exec activity.future_fn"),
        );
        assert_query_perm_denied(
            cli.query("SELECT wealth.future_fn()", &[]).await,
            &format!("{rname} exec wealth.future_fn"),
        );
    }
    for (rname, cli) in [
        ("insights_collector", &col),
        ("insights_config", &cfg),
        ("penatia_app", &app),
    ] {
        assert_query_perm_denied(
            cli.query("SELECT id FROM activity.future_tbl", &[]).await,
            &format!("{rname} select activity.future_tbl"),
        );
        assert_query_perm_denied(
            cli.query("SELECT id FROM ledger.future_tbl", &[]).await,
            &format!("{rname} select ledger.future_tbl"),
        );
        assert_query_perm_denied(
            cli.query("SELECT id FROM wealth.future_tbl", &[]).await,
            &format!("{rname} select wealth.future_tbl"),
        );
    }

    drop(web);
    drop(cfg);
    drop(col);
    drop(app);
    drop(tel);
    drop(owner);
    lock.release().await;
    db.drop_db().await;
}

// ============================================================================
// 3. Bills: §8.9 vectors, version trigger, fixed-obs guard, concurrency, links
// ============================================================================

#[derive(Deserialize)]
struct BillVectors {
    due_dates: Vec<DueDateVector>,
    version_sets: Vec<VersionSetVector>,
}

#[derive(Deserialize)]
struct DueDateVector {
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
struct VersionSetVector {
    name: String,
    versions: Vec<BillVersionDef>,
    accept: bool,
}

#[derive(Deserialize)]
struct BillVersionDef {
    starts_on: String,
    ends_on: Option<String>,
    interval: String,
    day_of_month: i16,
    month_of_year: Option<i16>,
}

#[tokio::test]
async fn bills_vectors_triggers_concurrency_and_event_links() {
    let Some(db) = TestDb::create("bills").await else {
        return;
    };
    let lock = RoleLock::acquire(&db.admin_url).await;
    let (_store, _) = db.connect_store().await;
    lock.establish_all_logins().await;

    let owner = db.connect_owner().await;
    let vectors: BillVectors = serde_json::from_str(&read_fixture("bill_vectors.json")).unwrap();
    assert_eq!(vectors.due_dates.len(), 12);
    assert_eq!(vectors.version_sets.len(), 4);

    // Every due_dates vector through activity.bill_due_dates AND activity.bill_schedule
    for v in &vectors.due_dates {
        let rows = owner
            .query(
                "SELECT d::text FROM activity.bill_due_dates(
                     ($1::text)::date, ($2::text)::date, $3, $4, $5, ($6::text)::date, ($7::text)::date
                 ) AS d",
                &[
                    &v.starts_on,
                    &v.ends_on,
                    &v.interval,
                    &v.day_of_month,
                    &v.month_of_year,
                    &v.from,
                    &v.to,
                ],
            )
            .await
            .unwrap_or_else(|e| panic!("bill_due_dates {}: {e}", v.name));
        let got: Vec<String> = rows.iter().map(|r| r.get(0)).collect();
        assert_eq!(got, v.expect, "bill_due_dates mismatch for {}", v.name);

        // Also via activity.bill_schedule inside a rolled-back tx
        let mut client = db.connect_owner().await;
        let tx = client.transaction().await.unwrap();
        let dom = v.day_of_month as i16;
        let moy = v.month_of_year.map(|m| m as i16);
        tx.execute(
            "INSERT INTO activity.bill (id, starts_on, name, amount, ccy, interval, day_of_month, month_of_year, ends_on)
             VALUES ($1, ($2::text)::date, $1, 10.00, 'USD', $3, $4, $5, ($6::text)::date)",
            &[&v.name, &v.starts_on, &v.interval, &dom, &moy, &v.ends_on],
        )
        .await
        .unwrap();
        let sched_rows = tx
            .query(
                "SELECT day::text FROM activity.bill_schedule(($1::text)::date, ($2::text)::date)
                 WHERE bill_id = $3 ORDER BY day",
                &[&v.from, &v.to, &v.name],
            )
            .await
            .unwrap();
        let sched_got: Vec<String> = sched_rows.iter().map(|r| r.get(0)).collect();
        assert_eq!(sched_got, v.expect, "bill_schedule mismatch for {}", v.name);
        tx.rollback().await.unwrap();
    }

    // Every version_sets vector through the trigger
    for vs in &vectors.version_sets {
        let mut client = db.connect_owner().await;
        let tx = client.transaction().await.unwrap();
        let mut ok = true;
        for ver in &vs.versions {
            let res = tx
                .execute(
                    "INSERT INTO activity.bill (id, starts_on, name, amount, ccy, interval, day_of_month, month_of_year, ends_on)
                     VALUES ($1, ($2::text)::date, $1, 10.00, 'USD', $3, $4, $5, ($6::text)::date)",
                    &[
                        &vs.name,
                        &ver.starts_on,
                        &ver.interval,
                        &ver.day_of_month,
                        &ver.month_of_year,
                        &ver.ends_on,
                    ],
                )
                .await;
            if res.is_err() {
                ok = false;
                break;
            }
        }
        assert_eq!(
            ok, vs.accept,
            "version_set {} expected accept={}",
            vs.name, vs.accept
        );
        let _ = tx.rollback().await;
    }

    // Bill test-30: posting, idempotency, projection vs spend, removal, guards
    owner
        .batch_execute(
            "INSERT INTO activity.bill (id, starts_on, name, amount, ccy, interval, day_of_month)
             VALUES ('test-30', DATE '2026-01-01', 'Test 30', 10.00, 'USD', 'monthly', 30);
             UPDATE activity.source
             SET configured = true, last_attempt_at = TIMESTAMPTZ '2026-12-28T00:00:00Z',
                 last_success_at = TIMESTAMPTZ '2026-12-28T00:00:00Z',
                 data_as_of = TIMESTAMPTZ '2026-12-28T00:00:00Z',
                 covered_through = DATE '2026-12-28'
             WHERE id = 'fixed';",
        )
        .await
        .unwrap();

    // Before first run: Work view has test-30 due 2026-12-30 (no posted charges yet)
    let idb = db.connect_insights().await;
    let work_before = idb.get_spending_work(T_MS, "mtd", true).await.unwrap();
    let fixed_before = work_before
        .providers
        .iter()
        .find(|p| p.id == "fixed")
        .unwrap();
    let p_before = fixed_before
        .parts
        .iter()
        .find(|p| p.id == "test-30")
        .unwrap();
    assert_eq!(p_before.spent, Some(Money(0)));
    assert_eq!(p_before.charged_on, None);
    assert_eq!(
        p_before.due.as_ref().map(|d| (d.on, d.amount)),
        Some((Day::parse("2026-12-30").unwrap(), Money(1000)))
    );

    // Post through 2026-12-28 (inserts 11 charges: Jan 30, Feb 28, Mar 30..Nov 30; NOT Dec 30)
    owner
        .batch_execute(
            "INSERT INTO activity.observation (source, metric, entity, day, value, unit, estimated, fetched_at)
             SELECT 'fixed', 'cost', bill_id, day, amount, 'USD', false, TIMESTAMPTZ '2026-12-28T00:00:00Z'
             FROM activity.bill_schedule(DATE '2026-01-01', DATE '2026-12-28')
             ON CONFLICT DO NOTHING;
             INSERT INTO activity.coverage (source, day, state, reason, fetched_at)
             SELECT 'fixed', d::date, 'complete', NULL, TIMESTAMPTZ '2026-12-28T00:00:00Z'
             FROM generate_series(DATE '2026-12-01', DATE '2026-12-28', INTERVAL '1 day') AS d
             ON CONFLICT DO NOTHING;",
        )
        .await
        .unwrap();
    let posted_count: i64 = owner
        .query_one(
            "SELECT count(*) FROM activity.observation WHERE source = 'fixed' AND entity = 'test-30'",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(posted_count, 11);

    // Second identical posting run with later fetched_at changes no row and no fetched_at
    owner
        .batch_execute(
            "INSERT INTO activity.observation (source, metric, entity, day, value, unit, estimated, fetched_at)
             SELECT 'fixed', 'cost', bill_id, day, amount, 'USD', false, TIMESTAMPTZ '2026-12-28T01:00:00Z'
             FROM activity.bill_schedule(DATE '2026-01-01', DATE '2026-12-28')
             ON CONFLICT DO NOTHING;",
        )
        .await
        .unwrap();
    let distinct_ts: i64 = owner
        .query_one(
            "SELECT count(DISTINCT fetched_at) FROM activity.observation WHERE source = 'fixed' AND entity = 'test-30'",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(distinct_ts, 1);

    // After posting: December spent excludes Dec 30, projection adds 10.00 once
    let work_after = idb.get_spending_work(T_MS, "mtd", true).await.unwrap();
    let fixed_after = work_after
        .providers
        .iter()
        .find(|p| p.id == "fixed")
        .unwrap();
    assert_eq!(fixed_after.spent, Some(Money(0)));
    assert_eq!(fixed_after.projection, Some(Money(1000)));
    let p_after = fixed_after
        .parts
        .iter()
        .find(|p| p.id == "test-30")
        .unwrap();
    assert_eq!(p_after.spent, Some(Money(0)));
    assert_eq!(p_after.charged_on, None);
    assert_eq!(
        p_after.due.as_ref().map(|d| (d.on, d.amount)),
        Some((Day::parse("2026-12-30").unwrap(), Money(1000)))
    );

    // Guards: reject amount change of posted version, id change, deletion of posted version,
    // UPDATE/DELETE of fixed observation; accept name change, ends_on=2026-12-28, and successor from 2027-01-01
    assert!(
        owner
            .execute(
                "UPDATE activity.bill SET amount = 12.00 WHERE id = 'test-30'",
                &[],
            )
            .await
            .is_err(),
        "amount edit of posted version must fail"
    );
    assert!(
        owner
            .execute(
                "UPDATE activity.bill SET id = 'test-30-renamed' WHERE id = 'test-30'",
                &[],
            )
            .await
            .is_err(),
        "id change must fail"
    );
    assert!(
        owner
            .batch_execute(
                "BEGIN;
                 SELECT set_config('penatia.bill_today', '2026-12-28', true);
                 DELETE FROM activity.bill WHERE id = 'test-30';
                 COMMIT;",
            )
            .await
            .is_err(),
        "delete of posted version must fail"
    );
    let _ = owner.batch_execute("ROLLBACK;").await;
    assert!(
        owner
            .execute(
                "UPDATE activity.observation SET value = 99.00 WHERE source = 'fixed' AND entity = 'test-30' AND day = DATE '2026-01-30'",
                &[],
            )
            .await
            .is_err(),
        "update of fixed observation must fail"
    );
    assert!(
        owner
            .execute(
                "DELETE FROM activity.observation WHERE source = 'fixed' AND entity = 'test-30' AND day = DATE '2026-01-30'",
                &[],
            )
            .await
            .is_err(),
        "delete of fixed observation must fail"
    );
    // Unposted started version cannot be deleted; unstarted version requires penatia.bill_today
    owner
        .execute(
            "INSERT INTO activity.bill (id, starts_on, name, amount, ccy, interval, day_of_month)
             VALUES ('unposted-started', DATE '2026-12-01', 'Started', 5.00, 'USD', 'monthly', 29),
                    ('unposted-future', DATE '2027-01-01', 'Future', 5.00, 'USD', 'monthly', 1)",
            &[],
        )
        .await
        .unwrap();
    assert!(
        owner
            .batch_execute(
                "BEGIN;
                 SELECT set_config('penatia.bill_today', '2026-12-28', true);
                 DELETE FROM activity.bill WHERE id = 'unposted-started';
                 COMMIT;",
            )
            .await
            .is_err(),
        "started unposted bill cannot be deleted"
    );
    let _ = owner.batch_execute("ROLLBACK;").await;
    assert!(
        owner
            .execute(
                "DELETE FROM activity.bill WHERE id = 'unposted-future'",
                &[]
            )
            .await
            .is_err(),
        "deletion without penatia.bill_today must fail"
    );
    owner
        .batch_execute(
            "BEGIN;
             SELECT set_config('penatia.bill_today', '2026-12-28', true);
             DELETE FROM activity.bill WHERE id = 'unposted-future';
             COMMIT;",
        )
        .await
        .expect("unstarted unposted bill deletion with bill_today succeeds");

    // End-date test-30 on 2026-12-28: posted charges remain, nothing due on 30 Dec, successor on 2027-01-01 accepted
    owner
        .execute(
            "UPDATE activity.bill SET ends_on = DATE '2026-12-28', name = 'Test 30 Renamed' WHERE id = 'test-30'",
            &[],
        )
        .await
        .unwrap();
    let still_11: i64 = owner
        .query_one(
            "SELECT count(*) FROM activity.observation WHERE source = 'fixed' AND entity = 'test-30'",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(still_11, 11);
    let dec30: Vec<_> = owner
        .query(
            "SELECT day::text FROM activity.bill_schedule(DATE '2026-12-29', DATE '2026-12-31') WHERE bill_id = 'test-30'",
            &[],
        )
        .await
        .unwrap();
    assert!(dec30.is_empty());
    owner
        .execute(
            "INSERT INTO activity.bill (id, starts_on, name, amount, ccy, interval, day_of_month)
             VALUES ('test-30', DATE '2027-01-01', 'Test 30 v2', 12.00, 'USD', 'monthly', 30)",
            &[],
        )
        .await
        .expect("successor version from 2027-01-01 accepted");

    // Concurrency race under pg_advisory_xact_lock(7310018) in BOTH orders
    // Order A: posting wins -> concurrent amount edit fails
    owner
        .execute(
            "INSERT INTO activity.bill (id, starts_on, name, amount, ccy, interval, day_of_month)
             VALUES ('race-a', DATE '2026-12-01', 'Race A', 10.00, 'USD', 'monthly', 15)",
            &[],
        )
        .await
        .unwrap();
    {
        let mut c1 = db.connect_owner().await;
        let mut c2 = db.connect_owner().await;
        let tx1 = c1.transaction().await.unwrap();
        tx1.execute("SELECT pg_advisory_xact_lock($1)", &[&BILL_LOCK_KEY])
            .await
            .unwrap();
        tx1.execute(
            "INSERT INTO activity.observation (source, metric, entity, day, value, unit, estimated, fetched_at)
             SELECT 'fixed', 'cost', bill_id, day, amount, 'USD', false, TIMESTAMPTZ '2026-12-15T00:00:00Z'
             FROM activity.bill_schedule(DATE '2026-12-01', DATE '2026-12-28') WHERE bill_id = 'race-a'
             ON CONFLICT DO NOTHING",
            &[],
        )
        .await
        .unwrap();

        let edit_task = tokio::spawn(async move {
            let tx2 = c2.transaction().await.unwrap();
            tx2.execute("SELECT pg_advisory_xact_lock($1)", &[&BILL_LOCK_KEY])
                .await
                .unwrap();
            let res = tx2
                .execute(
                    "UPDATE activity.bill SET amount = 25.00 WHERE id = 'race-a'",
                    &[],
                )
                .await;
            let _ = tx2.rollback().await;
            res
        });

        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        tx1.commit().await.unwrap();
        assert!(
            edit_task.await.unwrap().is_err(),
            "edit after posting commits must fail"
        );
    }

    // Order B: edit wins -> posting writes exactly one charge at new amount, rerun preserves it
    owner
        .execute(
            "INSERT INTO activity.bill (id, starts_on, name, amount, ccy, interval, day_of_month)
             VALUES ('race-b', DATE '2026-12-01', 'Race B', 10.00, 'USD', 'monthly', 15)",
            &[],
        )
        .await
        .unwrap();
    {
        let mut c1 = db.connect_owner().await;
        let mut c2 = db.connect_owner().await;
        let tx1 = c1.transaction().await.unwrap();
        tx1.execute("SELECT pg_advisory_xact_lock($1)", &[&BILL_LOCK_KEY])
            .await
            .unwrap();
        tx1.execute(
            "UPDATE activity.bill SET amount = 25.00 WHERE id = 'race-b'",
            &[],
        )
        .await
        .unwrap();

        let post_task = tokio::spawn(async move {
            let tx2 = c2.transaction().await.unwrap();
            tx2.execute("SELECT pg_advisory_xact_lock($1)", &[&BILL_LOCK_KEY])
                .await
                .unwrap();
            tx2.execute(
                "INSERT INTO activity.observation (source, metric, entity, day, value, unit, estimated, fetched_at)
                 SELECT 'fixed', 'cost', bill_id, day, amount, 'USD', false, TIMESTAMPTZ '2026-12-15T00:00:00Z'
                 FROM activity.bill_schedule(DATE '2026-12-01', DATE '2026-12-28') WHERE bill_id = 'race-b'
                 ON CONFLICT DO NOTHING",
                &[],
            )
            .await
            .unwrap();
            tx2.commit().await.unwrap();
        });

        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        tx1.commit().await.unwrap();
        post_task.await.unwrap();

        // Rerun with later timestamp preserves both value (25.00) and timestamp
        owner
            .execute(
                "INSERT INTO activity.observation (source, metric, entity, day, value, unit, estimated, fetched_at)
                 SELECT 'fixed', 'cost', bill_id, day, amount, 'USD', false, TIMESTAMPTZ '2026-12-16T00:00:00Z'
                 FROM activity.bill_schedule(DATE '2026-12-01', DATE '2026-12-28') WHERE bill_id = 'race-b'
                 ON CONFLICT DO NOTHING",
                &[],
            )
            .await
            .unwrap();
        let row = owner
            .query_one(
                "SELECT value::text, fetched_at::text FROM activity.observation WHERE source = 'fixed' AND entity = 'race-b'",
                &[],
            )
            .await
            .unwrap();
        assert_eq!(row.get::<_, String>(0), "25.00");
        assert!(row.get::<_, String>(1).starts_with("2026-12-15"));
    }

    // Event link CHECK positive & negative
    owner
        .execute(
            "INSERT INTO activity.repo (id, name, slot, hidden, added_at)
             VALUES ('fixture/penatia', 'penatia', 1, false, TIMESTAMPTZ '2025-12-01T00:00:00Z')",
            &[],
        )
        .await
        .unwrap();
    owner
        .execute(
            "INSERT INTO activity.event (source, external_id, kind, entity, occurred_at, title, url, attrs, fetched_at)
             VALUES ('github', 'pr:F10', 'pull_request', 'fixture/penatia', TIMESTAMPTZ '2026-12-27T10:00:00Z',
                     'Good PR', 'https://github.com/fixture/penatia/pull/10', '{\"number\":10}'::jsonb, TIMESTAMPTZ '2026-12-28T00:00:00Z'),
                    ('github', 'run:999', 'ci_run', 'fixture/penatia', TIMESTAMPTZ '2026-12-27T10:00:00Z',
                     NULL, 'https://github.com/fixture/penatia/actions/runs/999', '{}'::jsonb, TIMESTAMPTZ '2026-12-28T00:00:00Z'),
                    ('github', 'pr:F11', 'pull_request', 'fixture/penatia', TIMESTAMPTZ '2026-12-27T10:00:00Z',
                     'Null link', NULL, '{}'::jsonb, TIMESTAMPTZ '2026-12-28T00:00:00Z')",
            &[],
        )
        .await
        .expect("canonical and NULL event urls accepted");

    for bad_url in [
        "https://evil.example/fixture/penatia/pull/12",
        "https://github.com/fixture/penatia/pull/12?foo=bar",
        "https://user@github.com/fixture/penatia/pull/12",
        "https://github.com/fixture/penatia/pull/999",
    ] {
        assert!(
            owner
                .execute(
                    "INSERT INTO activity.event (source, external_id, kind, entity, occurred_at, title, url, attrs, fetched_at)
                     VALUES ('github', 'pr:F12', 'pull_request', 'fixture/penatia', TIMESTAMPTZ '2026-12-27T10:00:00Z',
                             'Bad', $1, '{\"number\":12}'::jsonb, TIMESTAMPTZ '2026-12-28T00:00:00Z')",
                    &[&bad_url],
                )
                .await
                .is_err(),
            "non-canonical url must be rejected: {bad_url}"
        );
    }

    drop(idb);
    drop(owner);
    lock.release().await;
    db.drop_db().await;
}

// ============================================================================
// 4. Base seed reproduces every Contract §8.2–§8.6 expected number
// ============================================================================

#[tokio::test]
async fn base_seed_reproduces_contract_section_8() {
    let Some(db) = TestDb::create("base").await else {
        return;
    };
    let lock = RoleLock::acquire(&db.admin_url).await;
    let (_store, _) = db.connect_store().await;
    db.load_base().await;
    let idb = db.connect_insights().await;

    // --- §8.2 Sources ---
    let sources = idb.get_sources(T_MS).await.unwrap();
    assert_eq!(sources.to_check, 1);
    assert_eq!(sources.worst, WorstLevel::Warn);
    assert_eq!(sources.issues.len(), 1);
    assert_eq!(sources.issues[0].key, "balance:cpf");
    let src_by_id = |id: &str| {
        sources
            .envelope
            .sources
            .iter()
            .find(|s| s.id == id)
            .unwrap_or_else(|| panic!("missing source {id}"))
    };
    assert_eq!(src_by_id("github").status, Status::Current);
    assert!(src_by_id("github").flags.contains(&Flag::Open));
    assert_eq!(src_by_id("anthropic").status, Status::Partial);
    assert!(src_by_id("anthropic").flags.contains(&Flag::Settling));
    assert_eq!(src_by_id("openai").status, Status::Current);
    assert_eq!(src_by_id("openrouter").status, Status::Partial);
    assert!(src_by_id("openrouter").flags.contains(&Flag::Pending));
    assert_eq!(src_by_id("aws").status, Status::Current);
    assert!(src_by_id("aws").flags.contains(&Flag::Estimated));
    assert_eq!(src_by_id("fixed").status, Status::Current);
    assert!(src_by_id("fixed").flags.contains(&Flag::Manual));
    assert_eq!(src_by_id("fx").status, Status::Current);
    assert_eq!(src_by_id("yahoo").status, Status::Current);
    assert_eq!(src_by_id("coingecko").status, Status::Current);
    assert_eq!(src_by_id("dbs_csv").status, Status::Current);
    assert_eq!(src_by_id("manual:cpf").status, Status::Stale);
    assert!(src_by_id("manual:cpf").flags.contains(&Flag::Overdue));

    // --- §8.3 GitHub / Activity ---
    let act30 = idb.get_activity(T_MS, "30d", None).await.unwrap();
    assert_eq!(act30.state, ConfigState::Ok);
    let hm = act30.heatmap.as_ref().unwrap();
    assert_eq!(hm.total, Some(1141));
    assert_eq!(hm.uncovered_days, 3);
    let s30 = act30.summary.as_ref().unwrap();
    assert_eq!(s30.commits.value, Some(94));
    assert_eq!(s30.commits.previous, Some(94));
    assert_eq!(s30.prs_merged.value, Some(7));
    assert_eq!(s30.prs_merged.previous, Some(9));
    assert_eq!(s30.reviews.value, Some(11));
    assert_eq!(s30.reviews.previous, Some(9));
    assert_eq!(s30.ci_pass_rate.value, Some(92));
    assert_eq!(s30.ci_pass_rate.previous, Some(91));
    assert_eq!(s30.streak.current, Some(13));
    assert!(!s30.streak.current_unconfirmed);
    assert_eq!(s30.streak.longest, Some(13));

    let funnel = act30.pull_requests.as_ref().unwrap();
    assert_eq!(funnel.opened, Some(10));
    assert_eq!(funnel.reviewed, Some(3));
    assert_eq!(funnel.merged, Some(7));
    assert_eq!(funnel.merged_without_review, Some(5));
    assert_eq!(funnel.closed_unmerged, Some(2));
    assert_eq!(funnel.still_open, Some(1));
    assert_eq!(funnel.merged_in_range, Some(7));
    assert_eq!(funnel.merged_opened_earlier, Some(0));

    let ci30 = act30.ci.as_ref().unwrap();
    assert_eq!(ci30.state, CiState::Ok);
    assert_eq!(ci30.passed, Some(59));
    assert_eq!(ci30.failed, Some(5));
    assert_eq!(ci30.pass_rate, Some(92));
    // 15 Dec true zero -> pass_rate_daily null
    let dec15_idx = ci30
        .days
        .iter()
        .position(|&d| d == Day::parse("2026-12-15").unwrap())
        .unwrap();
    assert_eq!(ci30.passed_daily[dec15_idx], Some(0));
    assert_eq!(ci30.failed_daily[dec15_idx], Some(0));
    assert_eq!(ci30.pass_rate_daily[dec15_idx], None);

    let act7 = idb.get_activity(T_MS, "7d", None).await.unwrap();
    assert_eq!(act7.summary.as_ref().unwrap().commits.value, Some(27));
    assert_eq!(act7.summary.as_ref().unwrap().prs_merged.value, Some(2));
    assert_eq!(act7.summary.as_ref().unwrap().reviews.value, Some(4));
    assert_eq!(act7.summary.as_ref().unwrap().ci_pass_rate.value, Some(100));
    assert_eq!(
        act7.pull_requests.as_ref().unwrap().merged_in_range,
        Some(2)
    );
    assert_eq!(
        act7.pull_requests.as_ref().unwrap().merged_opened_earlier,
        Some(0)
    );
    let act90 = idb.get_activity(T_MS, "90d", None).await.unwrap();
    assert_eq!(act90.summary.as_ref().unwrap().commits.value, Some(283));

    // --- §8.4 Work spend ---
    let work = idb.get_spending_work(T_MS, "mtd", true).await.unwrap();
    assert_eq!(work.month.spent, Some(Money(48829)));
    assert_eq!(work.month.budget, Some(Money(70000)));
    assert_eq!(work.month.percent, Some(70));
    assert_eq!(work.month.left, Some(Money(21171)));
    assert_eq!(work.month.previous.amount, None);
    assert_eq!(
        work.month
            .projection
            .as_ref()
            .map(|p| (p.amount, p.percent)),
        Some((Money(53515), Some(76)))
    );
    assert_eq!(work.month.cost_per_merged_pr.reason, CostPerPrReason::Ok);
    assert_eq!(work.month.cost_per_merged_pr.amount, Some(Money(6976)));
    assert_eq!(work.month.cost_per_merged_pr.merged_prs, Some(7));
    let wfx = work.month.fx.as_ref().unwrap();
    assert_eq!(wfx.rate, "1.30025");
    assert_eq!(wfx.day, Day::parse("2026-12-24").unwrap());
    assert_eq!(wfx.converted, Money(63490));
    assert!(wfx.indicative);
    assert!(work.month.coverage.partial);
    assert!(work.month.coverage.excludes.is_empty());

    let prov = |id: &str| work.providers.iter().find(|p| p.id == id).unwrap();
    assert_eq!(prov("anthropic").spent, Some(Money(25650)));
    assert_eq!(prov("anthropic").previous.amount, Some(Money(26232)));
    assert_eq!(prov("anthropic").projection, Some(Money(28963)));
    assert_eq!(prov("openai").spent, Some(Money(5912)));
    assert_eq!(prov("openai").previous.amount, Some(Money(6064)));
    assert_eq!(prov("openai").projection, Some(Money(6681)));
    assert_eq!(prov("openrouter").spent, Some(Money(2037)));
    assert_eq!(prov("openrouter").previous.amount, None);
    assert_eq!(prov("openrouter").projection, Some(Money(2339)));
    assert_eq!(prov("aws").spent, Some(Money(2830)));
    assert_eq!(prov("aws").budget_state, BudgetState::Over);
    assert_eq!(prov("aws").projection, Some(Money(3132)));
    let aws_ls = prov("aws")
        .parts
        .iter()
        .find(|p| p.id == "Lightsail")
        .unwrap();
    assert_eq!(
        aws_ls
            .usage
            .as_ref()
            .map(|u| (u.value.as_str(), u.unit.as_str(), u.kind)),
        Some(("672", "hours", UsageKind::Sum))
    );
    let aws_s3 = prov("aws").parts.iter().find(|p| p.id == "S3").unwrap();
    assert_eq!(
        aws_s3
            .usage
            .as_ref()
            .map(|u| (u.value.as_str(), u.unit.as_str(), u.kind)),
        Some(("412", "gb", UsageKind::Level))
    );
    let aws_r53 = prov("aws")
        .parts
        .iter()
        .find(|p| p.id == "Route 53")
        .unwrap();
    assert_eq!(
        aws_r53
            .usage
            .as_ref()
            .map(|u| (u.value.as_str(), u.unit.as_str(), u.kind)),
        Some(("3", "zones", UsageKind::Level))
    );
    assert_eq!(prov("fixed").spent, Some(Money(12400)));
    assert_eq!(prov("fixed").projection, Some(Money(12400)));

    // --- §8.5 Personal ledger ---
    let dec = idb
        .get_spending_personal(T_MS, Some(Month::parse("2026-12").unwrap()))
        .await
        .unwrap();
    assert_eq!(dec.state, PersonalState::Covered);
    assert_eq!(dec.summary.spent, Some(Money(206625)));
    assert_eq!(dec.summary.percent, Some(61));
    assert_eq!(dec.summary.later, Some(Money(0)));
    assert_eq!(dec.summary.income, None);
    assert_eq!(dec.summary.after_spending, None);
    assert_eq!(dec.summary.income_recorded, Some(Money(720000)));
    let cmp = dec.summary.compared.as_ref().unwrap();
    assert_eq!(cmp.days, 26);
    assert_eq!(cmp.current, Money(206625));
    assert_eq!(cmp.previous, Money(132840));
    assert_eq!(dec.review.total_all_months, 6);
    assert_eq!(dec.review.in_month, 6);
    assert_eq!(dec.subscriptions.items.len(), 6);
    assert_eq!(dec.subscriptions.monthly_total, Some(Money(9288)));
    assert_eq!(
        dec.subscriptions
            .candidate
            .as_ref()
            .map(|c| c.merchant_key.as_str()),
        Some("SIMPLY FITNESS")
    );
    let expected_cats = [
        ("Travel", 42800),
        ("Dining", 35710),
        ("Groceries", 31560),
        ("Uncategorised", 27170),
        ("Utilities", 21460),
        ("Shopping", 16910),
        ("Health", 11490),
        ("Transport", 11235),
        ("Subscriptions", 8290),
    ];
    let got_cats: Vec<(&str, i64)> = dec
        .categories
        .iter()
        .map(|c| (c.name.as_str(), c.spent.cents()))
        .collect();
    assert_eq!(got_cats, expected_cats);

    let oct = idb
        .get_spending_personal(T_MS, Some(Month::parse("2026-10").unwrap()))
        .await
        .unwrap();
    assert_eq!(oct.summary.spent, Some(Money(149953)));
    assert_eq!(oct.summary.income, Some(Money(720000)));
    assert_eq!(oct.summary.after_spending, Some(Money(570047)));

    let nov = idb
        .get_spending_personal(T_MS, Some(Month::parse("2026-11").unwrap()))
        .await
        .unwrap();
    assert_eq!(nov.summary.spent, Some(Money(149413)));
    assert_eq!(nov.summary.income, Some(Money(720000)));
    assert_eq!(nov.summary.after_spending, Some(Money(570587)));

    // --- §8.6 Wealth & §8.1 Today agreement ---
    let wealth = idb
        .get_wealth(T_MS, "12m", WealthCcy::Sgd, WealthScope::All)
        .await
        .unwrap();
    assert_eq!(wealth.total, Some(Money(29817955)));
    assert!(!wealth.partial);
    assert!(wealth.excludes.is_empty());
    assert_eq!(wealth.excluded_illiquid, None);
    assert_eq!(wealth.fx.as_ref().unwrap().rate, "1.30025");
    assert_eq!(
        wealth.fx.as_ref().unwrap().day,
        Day::parse("2026-12-24").unwrap()
    );
    let alloc_shares: Vec<(&str, &str)> = wealth
        .allocation
        .iter()
        .map(|a| (a.class.as_str(), a.share.as_deref().unwrap()))
        .collect();
    assert_eq!(
        alloc_shares,
        vec![
            ("property", "40.2"),
            ("cash", "23.9"),
            ("cpf", "17.1"),
            ("equities", "10.0"),
            ("crypto", "8.8"),
        ]
    );
    let changes = wealth.changes.as_ref().unwrap();
    assert_eq!(changes.day.since, Some(Day::parse("2026-12-27").unwrap()));
    assert_eq!(changes.month.since, Some(Day::parse("2026-11-30").unwrap()));
    assert_eq!(changes.year.since, Some(Day::parse("2025-12-31").unwrap()));
    assert!(changes.day.amount.is_some());
    assert!(changes.month.amount.is_some());
    assert!(changes.year.amount.is_some());

    let series = wealth.series.as_ref().unwrap();
    for d_str in ["2026-05-29", "2026-05-30", "2026-05-31"] {
        let i = series
            .days
            .iter()
            .position(|&d| d == Day::parse(d_str).unwrap())
            .unwrap();
        assert_eq!(series.states[i], SeriesPointState::Missing);
        assert_eq!(series.values[i], None);
    }
    for d_str in ["2026-06-11", "2026-06-21"] {
        let i = series
            .days
            .iter()
            .position(|&d| d == Day::parse(d_str).unwrap())
            .unwrap();
        assert_eq!(series.states[i], SeriesPointState::Partial);
        assert_eq!(series.values[i], None);
    }
    let last_i = series.days.len() - 1;
    assert_eq!(series.days[last_i], Day::parse("2026-12-28").unwrap());
    assert_eq!(series.states[last_i], SeriesPointState::Live);

    let wealth_liq = idb
        .get_wealth(T_MS, "12m", WealthCcy::Sgd, WealthScope::Liquid)
        .await
        .unwrap();
    assert_eq!(wealth_liq.total, Some(Money(12717955)));
    assert_eq!(wealth_liq.excluded_illiquid, Some(Money(17100000)));

    let today = idb.get_today(T_MS).await.unwrap();
    assert_eq!(today.assets.as_ref().unwrap().total, wealth.total);
    assert_eq!(today.work.as_ref().unwrap().spent, Some(Money(48829)));
    assert_eq!(today.personal.as_ref().unwrap().spent, Some(Money(206625)));
    let shipped = today.shipped.as_ref().unwrap();
    assert_eq!(shipped.yesterday.as_ref().unwrap().commits, 1);
    assert_eq!(shipped.yesterday.as_ref().unwrap().prs_merged, 1);
    assert_eq!(shipped.yesterday.as_ref().unwrap().reviews, 1);
    assert_eq!(shipped.yesterday.as_ref().unwrap().ci_pass_rate, Some(100));
    assert_eq!(shipped.last7.as_ref().unwrap().commits, 27);
    assert_eq!(shipped.last7.as_ref().unwrap().prs_merged, 2);

    drop(idb);
    lock.release().await;
    db.drop_db().await;
}

// ============================================================================
// 5. All 18 server overlays from Contract §8.7
// ============================================================================

#[tokio::test]
async fn all_server_overlays_match_contract_section_8_7() {
    let Some(base_url) = std::env::var("PENATIA_TEST_DATABASE_URL")
        .ok()
        .filter(|v| !v.is_empty())
    else {
        eprintln!("skipped: PENATIA_TEST_DATABASE_URL is not set");
        return;
    };
    let lock = RoleLock::acquire(&base_url).await;

    // Helper: create fresh DB, migrate, load base + overlay, return InsightsDb & TestDb
    async fn setup(tag: &str, overlay: &str) -> (TestDb, InsightsDb) {
        let db = TestDb::create(tag).await.unwrap();
        let (_store, _) = db.connect_store().await;
        db.load_base().await;
        db.load_overlay(overlay).await;
        let idb = db.connect_insights().await;
        (db, idb)
    }

    // 1. stale-aws
    {
        let (db, idb) = setup("ov_saws", "stale-aws").await;
        let work = idb.get_spending_work(T_MS, "mtd", true).await.unwrap();
        let aws = work.providers.iter().find(|p| p.id == "aws").unwrap();
        assert_eq!(aws.status, Status::Stale);
        assert_eq!(aws.spent, Some(Money(2626)));
        assert_eq!(aws.budget_state, BudgetState::Over);
        assert_eq!(work.month.spent, Some(Money(48625)));
        assert_eq!(work.month.previous.amount, None);
        assert_eq!(
            work.month.cost_per_merged_pr.reason,
            CostPerPrReason::Incomplete
        );
        assert!(work.month.coverage.excludes.len() >= 2);
        drop(idb);
        db.drop_db().await;
    }

    // 2. error-openai
    {
        let (db, idb) = setup("ov_eoai", "error-openai").await;
        let sources = idb.get_sources(T_MS).await.unwrap();
        assert_eq!(sources.worst, WorstLevel::Crit);
        let work = idb.get_spending_work(T_MS, "mtd", true).await.unwrap();
        let oai = work.providers.iter().find(|p| p.id == "openai").unwrap();
        assert_eq!(oai.status, Status::Error);
        assert_eq!(work.month.previous.amount, None);
        assert_eq!(
            work.month.cost_per_merged_pr.reason,
            CostPerPrReason::Incomplete
        );
        drop(idb);
        db.drop_db().await;
    }

    // 3. unset-openrouter
    {
        let (db, idb) = setup("ov_uor", "unset-openrouter").await;
        let work = idb.get_spending_work(T_MS, "mtd", true).await.unwrap();
        let or = work
            .providers
            .iter()
            .find(|p| p.id == "openrouter")
            .unwrap();
        assert_eq!(or.status, Status::NotConfigured);
        assert_eq!(or.spent, None);
        assert_eq!(or.budget_state, BudgetState::Unknown);
        assert_eq!(work.month.spent, Some(Money(46792)));
        assert_eq!(work.month.budget, Some(Money(66000)));
        drop(idb);
        db.drop_db().await;
    }

    // 4. awaiting-fixed
    {
        let (db, idb) = setup("ov_afix", "awaiting-fixed").await;
        let work = idb.get_spending_work(T_MS, "mtd", true).await.unwrap();
        let fx = work.providers.iter().find(|p| p.id == "fixed").unwrap();
        assert_eq!(fx.status, Status::Partial);
        assert!(fx.flags.contains(&Flag::Awaiting));
        assert!(fx.flags.contains(&Flag::Manual));
        assert_eq!(fx.spent, None);
        assert_eq!(fx.budget_state, BudgetState::Unknown);
        assert_eq!(fx.parts.len(), 3);
        for part in &fx.parts {
            assert_eq!(part.spent, None);
            assert_eq!(part.charged_on, None);
            assert_eq!(part.due, None);
            assert_eq!(part.share, None);
        }
        assert_eq!(work.month.spent, Some(Money(36429)));
        assert!(work.month.coverage.partial);
        assert_eq!(
            work.month.cost_per_merged_pr.reason,
            CostPerPrReason::Incomplete
        );
        assert_eq!(work.month.cost_per_merged_pr.amount, None);
        assert_eq!(work.month.cost_per_merged_pr.merged_prs, None);
        drop(idb);
        db.drop_db().await;
    }

    // 5. partial-qqq
    {
        let (db, idb) = setup("ov_pqqq", "partial-qqq").await;
        let w = idb
            .get_wealth(T_MS, "12m", WealthCcy::Sgd, WealthScope::All)
            .await
            .unwrap();
        assert_eq!(w.total, Some(Money(28673165)));
        assert!(w.partial);
        assert!(w.changes.is_none());
        let t = idb.get_today(T_MS).await.unwrap();
        assert_eq!(t.assets.as_ref().unwrap().total, Some(Money(28673165)));
        drop(idb);
        db.drop_db().await;
    }

    // 6. no-github
    {
        let (db, idb) = setup("ov_nogh", "no-github").await;
        let a = idb.get_activity(T_MS, "30d", None).await.unwrap();
        assert_eq!(a.state, ConfigState::NotConfigured);
        let w = idb.get_spending_work(T_MS, "mtd", true).await.unwrap();
        assert_eq!(w.month.cost_per_merged_pr.reason, CostPerPrReason::NoGithub);
        drop(idb);
        db.drop_db().await;
    }

    // 7. no-prs
    {
        let (db, idb) = setup("ov_noprs", "no-prs").await;
        let a = idb.get_activity(T_MS, "30d", None).await.unwrap();
        assert_eq!(a.pull_requests.as_ref().unwrap().opened, Some(0));
        assert_eq!(a.pull_requests.as_ref().unwrap().merged, Some(0));
        let w = idb.get_spending_work(T_MS, "mtd", true).await.unwrap();
        assert_eq!(w.month.cost_per_merged_pr.reason, CostPerPrReason::NoMerges);
        drop(idb);
        db.drop_db().await;
    }

    // 8. pr-earlier
    {
        let (db, idb) = setup("ov_pre", "pr-earlier").await;
        let a7 = idb.get_activity(T_MS, "7d", None).await.unwrap();
        assert_eq!(a7.pull_requests.as_ref().unwrap().merged_in_range, Some(3));
        assert_eq!(
            a7.pull_requests.as_ref().unwrap().merged_opened_earlier,
            Some(1)
        );
        drop(idb);
        db.drop_db().await;
    }

    // 9. ci-mixed
    {
        let (db, idb) = setup("ov_cimix", "ci-mixed").await;
        let t = idb.get_today(T_MS).await.unwrap();
        let y = t.shipped.as_ref().unwrap().yesterday.as_ref().unwrap();
        assert_eq!(y.ci_pass_rate, Some(50));
        assert_eq!(y.failed_runs, 1);
        let a = idb.get_activity(T_MS, "30d", None).await.unwrap();
        let runs = a.latest_runs.as_ref().unwrap();
        assert!(
            runs.iter()
                .any(|r| r.id == "run:7399000001" && r.result == RunResult::Failed && r.timed_out)
        );
        assert!(!runs.iter().any(|r| r.id == "run:7399000002"));
        drop(idb);
        db.drop_db().await;
    }

    // 10. no-csv
    {
        let (db, idb) = setup("ov_nocsv", "no-csv").await;
        let p = idb
            .get_spending_personal(T_MS, Some(Month::parse("2026-12").unwrap()))
            .await
            .unwrap();
        assert_eq!(p.state, PersonalState::Empty);
        assert_eq!(p.summary.spent, None);
        drop(idb);
        db.drop_db().await;
    }

    // 11. empty-db
    {
        let (db, idb) = setup("ov_empty", "empty-db").await;
        let s = idb.get_sources(T_MS).await.unwrap();
        assert_eq!(s.envelope.sources.len(), 10);
        assert!(
            s.envelope
                .sources
                .iter()
                .all(|x| x.status == Status::NotConfigured)
        );
        assert_eq!(s.issues.len(), 10);
        let t = idb.get_today(T_MS).await.unwrap();
        assert!(t.envelope.errors.is_empty());
        drop(idb);
        db.drop_db().await;
    }

    // 12. awaiting-github
    {
        let (db, idb) = setup("ov_agh", "awaiting-github").await;
        let s = idb.get_sources(T_MS).await.unwrap();
        let gh = s
            .envelope
            .sources
            .iter()
            .find(|x| x.id == "github")
            .unwrap();
        assert_eq!(gh.status, Status::Partial);
        assert!(gh.flags.contains(&Flag::Awaiting));
        let a = idb.get_activity(T_MS, "30d", None).await.unwrap();
        assert_eq!(a.summary.as_ref().unwrap().commits.value, None);
        drop(idb);
        db.drop_db().await;
    }

    // 13. first-failure
    {
        let (db, idb) = setup("ov_ffail", "first-failure").await;
        let s = idb.get_sources(T_MS).await.unwrap();
        let gh = s
            .envelope
            .sources
            .iter()
            .find(|x| x.id == "github")
            .unwrap();
        assert_eq!(gh.status, Status::Error);
        let a = idb.get_activity(T_MS, "30d", None).await.unwrap();
        assert_eq!(a.summary.as_ref().unwrap().commits.value, None);
        drop(idb);
        db.drop_db().await;
    }

    // 14. new-repo
    {
        let (db, idb) = setup("ov_newr", "new-repo").await;
        let a = idb.get_activity(T_MS, "30d", None).await.unwrap();
        assert_eq!(a.summary.as_ref().unwrap().commits.value, None);
        assert_eq!(a.ci.as_ref().unwrap().state, CiState::NoCoverage);
        let hm = a.heatmap.as_ref().unwrap();
        // April 9..11 stay Missing, never turned into Incomplete
        for d_str in ["2026-04-09", "2026-04-10", "2026-04-11"] {
            let idx = Day::parse(d_str).unwrap().days_since(hm.from) as usize;
            assert_eq!(hm.states[idx], DayState::Missing);
        }
        drop(idb);
        db.drop_db().await;
    }

    // 15. partial-search
    {
        let (db, idb) = setup("ov_psrc", "partial-search").await;
        let a7 = idb.get_activity(T_MS, "7d", None).await.unwrap();
        assert_eq!(a7.ci.as_ref().unwrap().state, CiState::PartialCoverage);
        assert_eq!(a7.summary.as_ref().unwrap().streak.current, Some(1));
        assert!(a7.summary.as_ref().unwrap().streak.current_unconfirmed);
        let t = idb.get_today(T_MS).await.unwrap();
        assert!(t.shipped.as_ref().unwrap().yesterday.is_none());
        assert!(t.shipped.as_ref().unwrap().last7.is_none());
        drop(idb);
        db.drop_db().await;
    }

    // 16. missing-usage
    {
        let (db, idb) = setup("ov_mwu", "missing-usage").await;
        let w = idb.get_spending_work(T_MS, "mtd", true).await.unwrap();
        let oai = w.providers.iter().find(|p| p.id == "openai").unwrap();
        let gpt5 = oai.parts.iter().find(|p| p.id == "gpt-5").unwrap();
        assert_eq!(gpt5.usage, None);
        assert_eq!(gpt5.spent, Some(Money(4330)));
        drop(idb);
        db.drop_db().await;
    }

    // 17. gap-day
    {
        let (db, idb) = setup("ov_gap", "gap-day").await;
        let w = idb.get_spending_work(T_MS, "mtd", true).await.unwrap();
        assert!(
            w.month
                .coverage
                .excludes
                .iter()
                .any(|e| e.source == "anthropic")
        );
        assert_eq!(w.month.previous.amount, None);
        assert_eq!(
            w.month.cost_per_merged_pr.reason,
            CostPerPrReason::Incomplete
        );
        let anth = w.providers.iter().find(|p| p.id == "anthropic").unwrap();
        assert_eq!(anth.settled_days, 26);
        drop(idb);
        db.drop_db().await;
    }

    // 18. clear
    {
        let (db, idb) = setup("ov_clr", "clear").await;
        let s = idb.get_sources(T_MS).await.unwrap();
        assert_eq!(s.to_check, 0);
        assert_eq!(s.worst, WorstLevel::Ok);
        let t = idb.get_today(T_MS).await.unwrap();
        assert!(t.attention.as_ref().unwrap().is_empty());
        drop(idb);
        db.drop_db().await;
    }

    lock.release().await;
}

// ============================================================================
// 6. Ledger writes, conflicts, imports, and §8.9 personal supplementary cases
// ============================================================================

#[tokio::test]
async fn ledger_writes_imports_and_supplementary_cases() {
    let Some(base_url) = std::env::var("PENATIA_TEST_DATABASE_URL")
        .ok()
        .filter(|v| !v.is_empty())
    else {
        eprintln!("skipped: PENATIA_TEST_DATABASE_URL is not set");
        return;
    };
    let lock = RoleLock::acquire(&base_url).await;

    let clean_csv = read_fixture_bytes("dbs-savings-dec-clean.csv");
    let dirty_csv = read_fixture_bytes("dbs-savings-dec.csv");
    let bad_csv = read_fixture_bytes("unsupported-format.csv");

    // A. empty-month, two-coffees.csv, late-only import, dirty import on empty ledger,
    //    header-only import, unknown_layout, and empty-ledger duplicate journey
    {
        let db = TestDb::create("led_empty").await.unwrap();
        let (_store, _) = db.connect_store().await;
        let idb = db.connect_insights().await;

        // Unknown CSV layout -> 422 unknown_layout
        let err = idb
            .preview_import(
                T_MS,
                ImportPreviewParams {
                    account: "dbs-savings".to_owned(),
                    name: "unsupported-format.csv".to_owned(),
                    period: None,
                },
                bad_csv.clone(),
            )
            .await
            .unwrap_err();
        match err {
            InsightsError::UnknownLayout { columns_found, .. } => {
                assert_eq!(columns_found, vec!["Posting Dt", "Narrative", "Amt", "Bal"]);
            }
            other => panic!("expected UnknownLayout, got {other:?}"),
        }

        // Header-only import WITH period (1..30 Nov) -> November covered 0.00, October empty null
        let hdr_only = b"Transaction Date,Reference,Debit Amount,Credit Amount,Transaction Ref1,Transaction Ref2,Transaction Ref3\n".to_vec();
        let pv = idb
            .preview_import(
                T_MS,
                ImportPreviewParams {
                    account: "dbs-savings".to_owned(),
                    name: "nov-empty.csv".to_owned(),
                    period: Some((
                        Day::parse("2026-11-01").unwrap(),
                        Day::parse("2026-11-30").unwrap(),
                    )),
                },
                hdr_only.clone(),
            )
            .await
            .unwrap();
        assert!(pv.period_certified);
        idb.commit_import(
            T_MS,
            ImportCommitParams {
                account: "dbs-savings".to_owned(),
                name: "nov-empty.csv".to_owned(),
                period: Some((
                    Day::parse("2026-11-01").unwrap(),
                    Day::parse("2026-11-30").unwrap(),
                )),
                sha256: pv.sha256,
                preview: pv.preview,
            },
            hdr_only,
            allow_commit(),
        )
        .await
        .unwrap();

        let nov = idb
            .get_spending_personal(T_MS, Some(Month::parse("2026-11").unwrap()))
            .await
            .unwrap();
        assert_eq!(nov.state, PersonalState::Covered);
        assert_eq!(nov.summary.spent, Some(Money(0)));
        assert!(nov.months.contains(&Month::parse("2026-11").unwrap()));

        let oct = idb
            .get_spending_personal(T_MS, Some(Month::parse("2026-10").unwrap()))
            .await
            .unwrap();
        assert_eq!(oct.state, PersonalState::Empty);
        assert_eq!(oct.summary.spent, None);

        // two-coffees.csv: two identical 2.50 rows kept; overlapping export adds nothing
        let two_coffees = b"Transaction Date,Reference,Debit Amount,Credit Amount,Transaction Ref1,Transaction Ref2,Transaction Ref3\n20 Dec 2026,POS,2.50,,Kopitiam,,\n20 Dec 2026,POS,2.50,,Kopitiam,,\n".to_vec();
        let pv1 = idb
            .preview_import(
                T_MS,
                ImportPreviewParams {
                    account: "dbs-coffee".to_owned(),
                    name: "two-coffees.csv".to_owned(),
                    period: None,
                },
                two_coffees.clone(),
            )
            .await
            .unwrap();
        assert_eq!(pv1.new, 2);
        idb.commit_import(
            T_MS,
            ImportCommitParams {
                account: "dbs-coffee".to_owned(),
                name: "two-coffees.csv".to_owned(),
                period: None,
                sha256: pv1.sha256,
                preview: pv1.preview,
            },
            two_coffees,
            allow_commit(),
        )
        .await
        .unwrap();
        // Overlapping file with an extra comment/newline or subset of rows -> duplicate-only file adds 0
        let overlap = b"Transaction Date,Reference,Debit Amount,Credit Amount,Transaction Ref1,Transaction Ref2,Transaction Ref3\n20 Dec 2026,POS,2.50,,Kopitiam,,\n20 Dec 2026,POS,2.50,,Kopitiam,,\r\n".to_vec();
        let pv2 = idb
            .preview_import(
                T_MS,
                ImportPreviewParams {
                    account: "dbs-coffee".to_owned(),
                    name: "two-coffees-overlap.csv".to_owned(),
                    period: None,
                },
                overlap.clone(),
            )
            .await
            .unwrap();
        assert_eq!(pv2.new, 0);
        assert_eq!(pv2.duplicate, 2);
        let c2 = idb
            .commit_import(
                T_MS,
                ImportCommitParams {
                    account: "dbs-coffee".to_owned(),
                    name: "two-coffees-overlap.csv".to_owned(),
                    period: None,
                    sha256: pv2.sha256,
                    preview: pv2.preview,
                },
                overlap,
                allow_commit(),
            )
            .await
            .unwrap();
        assert_eq!(c2.rows_new, 0);
        assert_eq!(c2.rows_duplicate, 2);

        drop(idb);
        db.drop_db().await;
    }

    // B. Late-only clean import & dirty import into empty ledger + duplicate journey
    {
        let db = TestDb::create("led_jour").await.unwrap();
        let (_store, _) = db.connect_store().await;
        // Seed rules only (no batches, no transactions)
        db.exec_owner(
            "INSERT INTO ledger.rule (pattern, match_type, category, priority, created_at)
             VALUES ('BURNT ENDS', 'contains', 'Dining', 10, TIMESTAMPTZ '2026-12-01T00:00:00Z'),
                    ('GRAB', 'contains', 'Transport', 11, TIMESTAMPTZ '2026-12-01T00:00:00Z'),
                    ('YA KUN', 'contains', 'Dining', 12, TIMESTAMPTZ '2026-12-01T00:00:00Z');",
        )
        .await;
        let idb = db.connect_insights().await;

        // Add manual provisional Burnt Ends on 24 Dec
        let (_, m) = idb
            .create_transaction(
                T_MS,
                CreateTransactionRequest {
                    client_id: "00000000-0000-4000-8000-000000000099".to_owned(),
                    merchant: "Burnt Ends".to_owned(),
                    amount: "186.20".to_owned(),
                    day: "2026-12-24".to_owned(),
                    flow: TxFlow::Spend,
                    category: Some("Dining".to_owned()),
                    note: "a".repeat(200),
                    account: Some("dbs-savings".to_owned()),
                },
                allow_commit(),
            )
            .await
            .unwrap();
        assert!(m.tx.provisional);

        // Import clean CSV on dbs-savings with bounds 24..28 Dec -> pairs with manual Burnt Ends
        let pv = idb
            .preview_import(
                T_MS,
                ImportPreviewParams {
                    account: "dbs-savings".to_owned(),
                    name: "dbs-savings-dec-clean.csv".to_owned(),
                    period: Some((
                        Day::parse("2026-12-24").unwrap(),
                        Day::parse("2026-12-28").unwrap(),
                    )),
                },
                clean_csv.clone(),
            )
            .await
            .unwrap();
        assert_eq!(pv.new, 8);
        assert_eq!(pv.rejected, 0);
        assert!(pv.period_certified);
        idb.commit_import(
            T_MS,
            ImportCommitParams {
                account: "dbs-savings".to_owned(),
                name: "dbs-savings-dec-clean.csv".to_owned(),
                period: Some((
                    Day::parse("2026-12-24").unwrap(),
                    Day::parse("2026-12-28").unwrap(),
                )),
                sha256: pv.sha256,
                preview: pv.preview,
            },
            clean_csv.clone(),
            allow_commit(),
        )
        .await
        .unwrap();

        let dec = idb
            .get_spending_personal(T_MS, Some(Month::parse("2026-12").unwrap()))
            .await
            .unwrap();
        assert_eq!(dec.state, PersonalState::Partial);
        assert_eq!(dec.coverage.through, None);
        assert_eq!(dec.summary.compared, None);
        assert_eq!(dec.summary.income, None);
        // One pending duplicate pair linking manual Burnt Ends to 25 Dec bank row
        let manual_row = dec.transactions.iter().find(|t| t.id == m.tx.id).unwrap();
        let bank_id = manual_row
            .duplicate_of
            .as_ref()
            .expect("paired with bank row");
        // Give bank row a 200-char note, then resolve as `same` -> 403-char combined note!
        let bank_num: i64 = bank_id.parse().unwrap();
        let bank_patched = idb
            .patch_transaction(
                T_MS,
                bank_num,
                PatchTransactionRequest {
                    expected_version: 1,
                    flow: None,
                    category: PatchField::Missing,
                    note: Some("b".repeat(200)),
                    merchant: None,
                    amount: None,
                    day: None,
                },
                allow_commit(),
            )
            .await
            .unwrap();
        assert_eq!(bank_patched.tx.version, 2);

        let man_num: i64 = m.tx.id.parse().unwrap();
        let resolved = idb
            .resolve_duplicate(
                T_MS,
                man_num,
                ResolveDuplicateRequest {
                    resolution: DuplicateResolution::Same,
                    expected_version: manual_row.version,
                    original_expected_version: 2,
                },
                allow_commit(),
            )
            .await
            .unwrap();
        assert_eq!(resolved.kept.len(), 1);
        assert_eq!(resolved.kept[0].note.chars().count(), 403);

        // Dirty CSV on dbs-second -> 8 rows, rejected 1, no certified period, rows_only: true
        let pv_d = idb
            .preview_import(
                T_MS,
                ImportPreviewParams {
                    account: "dbs-second".to_owned(),
                    name: "dbs-savings-dec.csv".to_owned(),
                    period: Some((
                        Day::parse("2026-12-24").unwrap(),
                        Day::parse("2026-12-28").unwrap(),
                    )),
                },
                dirty_csv.clone(),
            )
            .await
            .unwrap();
        assert_eq!(pv_d.rejected, 1);
        assert!(!pv_d.period_certified);
        assert_eq!(pv_d.warning, Some(ImportWarning::RejectedRows));
        let cm_d = idb
            .commit_import(
                T_MS,
                ImportCommitParams {
                    account: "dbs-second".to_owned(),
                    name: "dbs-savings-dec.csv".to_owned(),
                    period: Some((
                        Day::parse("2026-12-24").unwrap(),
                        Day::parse("2026-12-28").unwrap(),
                    )),
                    sha256: pv_d.sha256,
                    preview: pv_d.preview,
                },
                dirty_csv.clone(),
                allow_commit(),
            )
            .await
            .unwrap();
        assert_eq!(cm_d.rows_rejected, 1);
        assert!(!cm_d.period_certified);
        let dec2 = idb
            .get_spending_personal(T_MS, Some(Month::parse("2026-12").unwrap()))
            .await
            .unwrap();
        let sec_cov = dec2
            .coverage
            .accounts
            .iter()
            .find(|a| a.account == "dbs-second")
            .unwrap();
        assert!(sec_cov.rows_only);
        assert_eq!(sec_cov.through, None);

        drop(idb);
        db.drop_db().await;
    }

    // C. Base ledger mutations: clean import, already_imported, rule drift, rule_exists,
    //    concurrent category conflict, invalid_transition, rows-only second alias, manual retry after edit
    {
        let db = TestDb::create("led_base").await.unwrap();
        let (_store, _) = db.connect_store().await;
        db.load_base().await;
        let idb = db.connect_insights().await;

        // Debit bank row -> flow: income must fail with InvalidTransition
        let inv = idb
            .patch_transaction(
                T_MS,
                108,
                PatchTransactionRequest {
                    expected_version: 1,
                    flow: Some(TxFlow::Income),
                    category: PatchField::Missing,
                    note: None,
                    merchant: None,
                    amount: None,
                    day: None,
                },
                allow_commit(),
            )
            .await
            .unwrap_err();
        assert!(matches!(inv, InsightsError::InvalidTransition(_)));

        // Concurrent category edits from version 1 -> one succeeds, one returns Conflict
        let idb1 = idb.clone();
        let idb2 = idb.clone();
        let (r1, r2) = tokio::join!(
            idb1.set_transaction_category(
                T_MS,
                108,
                SetCategoryRequest {
                    category: "Shopping".to_owned(),
                    rule: false,
                    expected_version: 1,
                    preview: None,
                },
                allow_commit(),
            ),
            idb2.set_transaction_category(
                T_MS,
                108,
                SetCategoryRequest {
                    category: "Dining".to_owned(),
                    rule: false,
                    expected_version: 1,
                    preview: None,
                },
                allow_commit(),
            ),
        );
        let ok_count = usize::from(r1.is_ok()) + usize::from(r2.is_ok());
        let conflict_count = usize::from(matches!(r1, Err(InsightsError::Conflict(_))))
            + usize::from(matches!(r2, Err(InsightsError::Conflict(_))));
        assert_eq!((ok_count, conflict_count), (1, 1));

        // Rule key conflict: GRAB 123 -> Shopping -> RuleExists(category: Transport, flow: None)
        let (_, grab_tx) = idb
            .create_transaction(
                T_MS,
                CreateTransactionRequest {
                    client_id: "00000000-0000-4000-8000-000000000077".to_owned(),
                    merchant: "GRAB 123".to_owned(),
                    amount: "12.00".to_owned(),
                    day: "2026-12-28".to_owned(),
                    flow: TxFlow::Spend,
                    category: None,
                    note: String::new(),
                    account: Some("dbs-savings".to_owned()),
                },
                allow_commit(),
            )
            .await
            .unwrap();
        let grab_id: i64 = grab_tx.tx.id.parse().unwrap();
        let pv_g = idb.preview_rule(T_MS, grab_id, "Shopping").await.unwrap();
        let err_g = idb
            .set_transaction_category(
                T_MS,
                grab_id,
                SetCategoryRequest {
                    category: "Shopping".to_owned(),
                    rule: true,
                    expected_version: 1,
                    preview: Some(pv_g.preview),
                },
                allow_commit(),
            )
            .await
            .unwrap_err();
        match err_g {
            InsightsError::RuleExists { category, flow, .. } => {
                assert_eq!(category.as_deref(), Some("Transport"));
                assert_eq!(flow, None);
            }
            other => panic!("expected RuleExists for GRAB, got {other:?}"),
        }

        // Flow rule conflict: CARD REPAYMENT -> RuleExists(category: None, flow: transfer)
        let (_, card_tx) = idb
            .create_transaction(
                T_MS,
                CreateTransactionRequest {
                    client_id: "00000000-0000-4000-8000-000000000078".to_owned(),
                    merchant: "CARD REPAYMENT".to_owned(),
                    amount: "50.00".to_owned(),
                    day: "2026-12-28".to_owned(),
                    flow: TxFlow::Spend,
                    category: None,
                    note: String::new(),
                    account: Some("dbs-savings".to_owned()),
                },
                allow_commit(),
            )
            .await
            .unwrap();
        let card_id: i64 = card_tx.tx.id.parse().unwrap();
        let pv_c = idb.preview_rule(T_MS, card_id, "Travel").await.unwrap();
        let err_c = idb
            .set_transaction_category(
                T_MS,
                card_id,
                SetCategoryRequest {
                    category: "Travel".to_owned(),
                    rule: true,
                    expected_version: 1,
                    preview: Some(pv_c.preview),
                },
                allow_commit(),
            )
            .await
            .unwrap_err();
        match err_c {
            InsightsError::RuleExists { category, flow, .. } => {
                assert_eq!(category, None);
                assert_eq!(flow.as_deref(), Some("transfer"));
            }
            other => panic!("expected RuleExists for CARD REPAYMENT, got {other:?}"),
        }

        // Exact-only rule with same pattern does NOT block creating a contains rule
        db.exec_owner(
            "INSERT INTO ledger.rule (pattern, match_type, category, priority, created_at)
             VALUES ('UNIQUECAFE', 'exact', 'Travel', 5, TIMESTAMPTZ '2026-12-01T00:00:00Z')",
        )
        .await;
        let (_, uc_tx) = idb
            .create_transaction(
                T_MS,
                CreateTransactionRequest {
                    client_id: "00000000-0000-4000-8000-000000000079".to_owned(),
                    merchant: "UNIQUECAFE 01".to_owned(),
                    amount: "5.00".to_owned(),
                    day: "2026-12-28".to_owned(),
                    flow: TxFlow::Spend,
                    category: None,
                    note: String::new(),
                    account: Some("dbs-savings".to_owned()),
                },
                allow_commit(),
            )
            .await
            .unwrap();
        let uc_id: i64 = uc_tx.tx.id.parse().unwrap();
        let pv_u = idb.preview_rule(T_MS, uc_id, "Dining").await.unwrap();
        idb.set_transaction_category(
            T_MS,
            uc_id,
            SetCategoryRequest {
                category: "Dining".to_owned(),
                rule: true,
                expected_version: 1,
                preview: Some(pv_u.preview),
            },
            allow_commit(),
        )
        .await
        .expect("exact-only rule must not block contains rule");

        // Rule drift on import preview: preview clean CSV, then add SHOPEE rule -> PreviewChanged
        let pv_clean = idb
            .preview_import(
                T_MS,
                ImportPreviewParams {
                    account: "dbs-savings".to_owned(),
                    name: "dbs-savings-dec-clean.csv".to_owned(),
                    period: Some((
                        Day::parse("2026-12-24").unwrap(),
                        Day::parse("2026-12-28").unwrap(),
                    )),
                },
                clean_csv.clone(),
            )
            .await
            .unwrap();
        db.exec_owner(
            "INSERT INTO ledger.rule (pattern, match_type, category, priority, created_at)
             VALUES ('SHOPEE', 'contains', 'Shopping', 99, TIMESTAMPTZ '2026-12-28T00:00:00Z')",
        )
        .await;
        let drift = idb
            .commit_import(
                T_MS,
                ImportCommitParams {
                    account: "dbs-savings".to_owned(),
                    name: "dbs-savings-dec-clean.csv".to_owned(),
                    period: Some((
                        Day::parse("2026-12-24").unwrap(),
                        Day::parse("2026-12-28").unwrap(),
                    )),
                    sha256: pv_clean.sha256,
                    preview: pv_clean.preview,
                },
                clean_csv.clone(),
                allow_commit(),
            )
            .await
            .unwrap_err();
        assert!(matches!(drift, InsightsError::PreviewChanged(_)));

        // Re-preview & commit clean CSV -> second commit returns AlreadyImported
        let pv_clean2 = idb
            .preview_import(
                T_MS,
                ImportPreviewParams {
                    account: "dbs-savings".to_owned(),
                    name: "dbs-savings-dec-clean.csv".to_owned(),
                    period: Some((
                        Day::parse("2026-12-24").unwrap(),
                        Day::parse("2026-12-28").unwrap(),
                    )),
                },
                clean_csv.clone(),
            )
            .await
            .unwrap();
        idb.commit_import(
            T_MS,
            ImportCommitParams {
                account: "dbs-savings".to_owned(),
                name: "dbs-savings-dec-clean.csv".to_owned(),
                period: Some((
                    Day::parse("2026-12-24").unwrap(),
                    Day::parse("2026-12-28").unwrap(),
                )),
                sha256: pv_clean2.sha256.clone(),
                preview: pv_clean2.preview.clone(),
            },
            clean_csv.clone(),
            allow_commit(),
        )
        .await
        .unwrap();
        let dup_imp = idb
            .commit_import(
                T_MS,
                ImportCommitParams {
                    account: "dbs-savings".to_owned(),
                    name: "dbs-savings-dec-clean.csv".to_owned(),
                    period: Some((
                        Day::parse("2026-12-24").unwrap(),
                        Day::parse("2026-12-28").unwrap(),
                    )),
                    sha256: pv_clean2.sha256,
                    preview: pv_clean2.preview,
                },
                clean_csv.clone(),
                allow_commit(),
            )
            .await
            .unwrap_err();
        assert!(matches!(dup_imp, InsightsError::AlreadyImported { .. }));

        // Subscription candidate chain: SIMPLY FITNESS -> SINGTEL -> SP GROUP -> None, then Undo brings back
        let sub1 = idb
            .put_subscription(
                T_MS,
                "SIMPLY FITNESS",
                Month::parse("2026-12").unwrap(),
                PutSubscriptionRequest {
                    decision: SubscriptionAction::Confirmed,
                },
                allow_commit(),
            )
            .await
            .unwrap();
        assert_eq!(
            sub1.subscriptions
                .candidate
                .as_ref()
                .map(|c| c.merchant_key.as_str()),
            Some("SINGTEL")
        );
        let sub_undo = idb
            .put_subscription(
                T_MS,
                "SIMPLY FITNESS",
                Month::parse("2026-12").unwrap(),
                PutSubscriptionRequest {
                    decision: SubscriptionAction::Undo,
                },
                allow_commit(),
            )
            .await
            .unwrap();
        assert_eq!(
            sub_undo
                .subscriptions
                .candidate
                .as_ref()
                .map(|c| c.merchant_key.as_str()),
            Some("SIMPLY FITNESS")
        );

        // Rows-only second alias `ocbc-card` blocks comparison & income
        db.exec_owner(
            "INSERT INTO ledger.transaction (account, booked_on, amount, ccy, description, merchant, flow, origin, fingerprint, created_at, updated_at)
             VALUES ('ocbc-card', DATE '2026-12-10', -10.00, 'SGD', 'X', 'X', 'spend', 'csv', 'csv:ocbc-1', TIMESTAMPTZ '2026-12-28T00:00:00Z', TIMESTAMPTZ '2026-12-28T00:00:00Z');",
        )
        .await;
        let dec_ro = idb
            .get_spending_personal(T_MS, Some(Month::parse("2026-12").unwrap()))
            .await
            .unwrap();
        assert_eq!(dec_ro.summary.compared, None);
        assert_eq!(dec_ro.summary.income, None);
        assert!(
            dec_ro
                .coverage
                .accounts
                .iter()
                .any(|a| a.account == "ocbc-card" && a.rows_only && a.through.is_none())
        );

        drop(idb);
        db.drop_db().await;
    }

    lock.release().await;
}

// ============================================================================
// 7. Wealth edge cases: manual-only ensure_snapshots, closed holding, missing FX,
//    zero assets, two sources one symbol, no_balance, manual price/balance bounds
// ============================================================================

#[tokio::test]
async fn wealth_edge_cases_and_currency_isolation() {
    let Some(base_url) = std::env::var("PENATIA_TEST_DATABASE_URL")
        .ok()
        .filter(|v| !v.is_empty())
    else {
        eprintln!("skipped: PENATIA_TEST_DATABASE_URL is not set");
        return;
    };
    let lock = RoleLock::acquire(&base_url).await;

    // A. Empty DB -> NotConfigured; manual-only ensure_snapshots; no_balance; zero assets
    {
        let db = TestDb::create("w_man").await.unwrap();
        let (_store, _) = db.connect_store().await;
        let idb = db.connect_insights().await;

        let empty_w = idb
            .get_wealth(T_MS, "12m", WealthCcy::Sgd, WealthScope::All)
            .await
            .unwrap();
        assert_eq!(empty_w.state, ConfigState::NotConfigured);
        assert_eq!(empty_w.total, None);

        // Manual-only installation: sgd, cpf, prop with snapshots ending on 20 Dec + new holding with no balance
        db.exec_owner(
            "INSERT INTO wealth.account (id, name, sort) VALUES ('a1', 'Cash', 1), ('a2', 'CPF', 2);
             INSERT INTO wealth.holding (id, account_id, name, class, ccy, liquid, kind, sort, opened_on)
             VALUES ('sgd', 'a1', 'SGD Cash', 'cash', 'SGD', true, 'manual', 1, DATE '2026-12-01'),
                    ('cpf', 'a2', 'CPF', 'cpf', 'SGD', false, 'manual', 2, DATE '2026-12-01'),
                    ('new', 'a1', 'New Savings', 'cash', 'SGD', true, 'manual', 3, DATE '2026-12-01');
             SELECT wealth.set_manual_balance('sgd', DATE '2026-12-01', 1000.00, DATE '2026-12-20', TIMESTAMPTZ '2026-12-01T04:00:00Z');
             SELECT wealth.set_manual_balance('cpf', DATE '2026-12-01', 5000.00, DATE '2026-12-20', TIMESTAMPTZ '2026-12-01T04:00:00Z');",
        )
        .await;

        // First wealth read fills 21..28 Dec via ensure_snapshots
        let w = idb
            .get_wealth(T_MS, "12m", WealthCcy::Sgd, WealthScope::All)
            .await
            .unwrap();
        assert_eq!(w.state, ConfigState::Ok);
        assert_eq!(w.total, Some(Money(600000)));
        assert!(w.partial); // because `new` has no_balance
        let new_h = w
            .accounts
            .iter()
            .flat_map(|a| &a.holdings)
            .find(|h| h.id == "new")
            .unwrap();
        assert_eq!(new_h.state, HoldingState::NoBalance);

        // Today attention has BalanceOverdue with reason=NoBalance and last_entry=None
        let t = idb.get_today(T_MS).await.unwrap();
        assert!(t.attention.as_ref().unwrap().iter().any(|a| matches!(
            a,
            Attention::BalanceOverdue {
                holding_id,
                reason: BalanceOverdueReason::NoBalance,
                last_entry: None,
                ..
            } if holding_id == "new"
        )));
        let s = idb.get_sources(T_MS).await.unwrap();
        let m_new = s
            .envelope
            .sources
            .iter()
            .find(|x| x.id == "manual:new")
            .unwrap();
        assert_eq!(m_new.status, Status::Partial);
        assert!(m_new.flags.contains(&Flag::Awaiting));
        assert!(m_new.flags.contains(&Flag::Manual));

        // Zero balances -> total "0.00" (real zero), empty allocation
        for hid in ["sgd", "cpf", "new"] {
            idb.set_manual_balance(
                T_MS,
                PostManualBalanceRequest {
                    holding_id: hid.to_owned(),
                    amount: "0.00".to_owned(),
                    day: "2026-12-28".to_owned(),
                },
                allow_commit(),
            )
            .await
            .unwrap();
        }
        let w_zero = idb
            .get_wealth(T_MS, "12m", WealthCcy::Sgd, WealthScope::All)
            .await
            .unwrap();
        assert_eq!(w_zero.total, Some(Money(0)));
        assert!(!w_zero.partial);
        assert!(w_zero.allocation.is_empty());

        // Manual balance negative rejected; check fetched_at == T on valid entry
        let neg = idb
            .set_manual_balance(
                T_MS,
                PostManualBalanceRequest {
                    holding_id: "sgd".to_owned(),
                    amount: "-1.00".to_owned(),
                    day: "2026-12-28".to_owned(),
                },
                allow_commit(),
            )
            .await
            .unwrap_err();
        assert!(matches!(neg, InsightsError::Invalid { .. }));

        let owner = db.connect_owner().await;
        let ts: String = owner
            .query_one(
                "SELECT fetched_at::text FROM wealth.valuation WHERE subject = 'bal:sgd' AND day = DATE '2026-12-28'",
                &[],
            )
            .await
            .unwrap()
            .get(0);
        assert!(ts.starts_with("2026-12-28 01:12:00"));

        drop(idb);
        db.drop_db().await;
    }

    // B. Missing FX (193650.14), closed holding, holding with no cost,
    //    two sources one symbol (SGD manual vs USD Yahoo; USD manual vs USD Yahoo; same-day tie),
    //    and set_manual_price validation
    {
        let db = TestDb::create("w_iso").await.unwrap();
        let (_store, _) = db.connect_store().await;
        db.load_base().await;
        let idb = db.connect_insights().await;

        // 1. Add SGD manual QQQ (10 units @ 900.00 SGD on 24 Dec) + USD manual-only QQQ (1 unit, no quote yet)
        //    + closed holding (closed 1 Dec)
        db.exec_owner(
            "INSERT INTO wealth.holding (id, account_id, name, class, ccy, liquid, kind, symbol, price_source, sort, opened_on)
             VALUES ('qqq_sgd', 'brokerage', 'QQQ SGD', 'equities', 'SGD', true, 'market', 'QQQ', 'manual', 20, DATE '2025-12-23'),
                    ('qqq_usd_man', 'brokerage', 'QQQ Manual USD', 'equities', 'USD', true, 'market', 'QQQ', 'manual', 21, DATE '2025-12-23');
             INSERT INTO wealth.holding (id, account_id, name, class, ccy, liquid, kind, sort, opened_on, closed_on)
             VALUES ('closed_cash', 'dbs-savings', 'Closed Cash', 'cash', 'SGD', true, 'manual', 22, DATE '2025-12-23', DATE '2026-12-01');
             INSERT INTO wealth.position (holding_id, as_of, quantity, cost_total)
             VALUES ('qqq_sgd', DATE '2025-12-23', 10, NULL),
                    ('qqq_usd_man', DATE '2025-12-23', 1, NULL);
             SELECT wealth.set_manual_price('qqq_sgd', DATE '2026-12-24', 900.00, DATE '2026-12-28', TIMESTAMPTZ '2026-12-24T04:00:00Z');
             SELECT wealth.rebuild_snapshots(DATE '2026-12-20', DATE '2026-12-28');",
        )
        .await;

        let w1 = idb
            .get_wealth(T_MS, "12m", WealthCcy::Sgd, WealthScope::All)
            .await
            .unwrap();
        let find_h = |w: &penatia_insights::types::WealthResponse, id: &str| {
            w.accounts
                .iter()
                .flat_map(|a| &a.holdings)
                .find(|h| h.id == id)
                .cloned()
        };
        // Closed holding is absent and not missing
        assert!(find_h(&w1, "closed_cash").is_none());
        // SGD manual QQQ valued at 10 * 900 = 9000.00 SGD (not USD 677.26), no P/L (cost NULL)
        let qs = find_h(&w1, "qqq_sgd").unwrap();
        assert_eq!(qs.value, Some(Money(900000)));
        assert_eq!(qs.pl, None);
        // Original USD Yahoo QQQ unchanged at 11447.90 SGD
        let qorig = find_h(&w1, "qqq").unwrap();
        assert_eq!(qorig.value, Some(Money(1144790)));
        // USD manual-only QQQ is price_missing despite Yahoo quote
        let qum = find_h(&w1, "qqq_usd_man").unwrap();
        assert_eq!(qum.state, HoldingState::PriceMissing);

        // Post manual USD 600.00 on 23 Dec -> manual-only uses 600, original still uses Yahoo 677.26 on 24 Dec
        idb.set_manual_price(
            T_MS,
            PostManualPriceRequest {
                holding_id: "qqq_usd_man".to_owned(),
                price: "600.00".to_owned(),
                day: "2026-12-23".to_owned(),
            },
            allow_commit(),
        )
        .await
        .unwrap();
        let w2 = idb
            .get_wealth(T_MS, "12m", WealthCcy::Sgd, WealthScope::All)
            .await
            .unwrap();
        assert_eq!(
            find_h(&w2, "qqq_usd_man").unwrap().native_value,
            Some(Money(60000))
        );
        assert_eq!(
            find_h(&w2, "qqq").unwrap().unit_price.as_deref(),
            Some("677.26")
        );

        // Same-day manual quote on 24 Dec wins for BOTH USD QQQ holdings
        idb.set_manual_price(
            T_MS,
            PostManualPriceRequest {
                holding_id: "qqq_usd_man".to_owned(),
                price: "700.00".to_owned(),
                day: "2026-12-24".to_owned(),
            },
            allow_commit(),
        )
        .await
        .unwrap();
        let w3 = idb
            .get_wealth(T_MS, "12m", WealthCcy::Sgd, WealthScope::All)
            .await
            .unwrap();
        assert_eq!(
            find_h(&w3, "qqq").unwrap().price_source,
            Some(PriceSource::Manual)
        );
        assert_eq!(
            find_h(&w3, "qqq").unwrap().unit_price.as_deref(),
            Some("700.00")
        );
        assert_eq!(
            find_h(&w3, "qqq_usd_man").unwrap().native_value,
            Some(Money(70000))
        );

        // set_manual_price validation: <= 0 or future day -> Invalid; manual, closed, or unknown -> NotFound (§2.3)
        for (hid, price, day, expect_not_found) in [
            ("qqq", "0", "2026-12-28", false),
            ("qqq", "-10.00", "2026-12-28", false),
            ("qqq", "100.00", "2026-12-29", false),
            ("cpf", "100.00", "2026-12-28", true),
            ("closed_cash", "100.00", "2026-12-28", true),
            ("does_not_exist", "100.00", "2026-12-28", true),
        ] {
            let err = idb
                .set_manual_price(
                    T_MS,
                    PostManualPriceRequest {
                        holding_id: hid.to_owned(),
                        price: price.to_owned(),
                        day: day.to_owned(),
                    },
                    allow_commit(),
                )
                .await
                .unwrap_err();
            if expect_not_found {
                assert!(matches!(err, InsightsError::NotFound(_)), "got {err:?}");
            } else {
                assert!(matches!(err, InsightsError::Invalid { .. }), "got {err:?}");
            }
        }

        // 2. Missing FX (delete fx rows 14..24 Dec on clean base) -> 193,650.14, fx: null, USD holdings fx_missing with native P/L kept
        drop(idb);
        db.drop_db().await;

        let db_fx = TestDb::create("w_nofx").await.unwrap();
        let (_store, _) = db_fx.connect_store().await;
        db_fx.load_base().await;
        db_fx
            .exec_owner(
                "DELETE FROM activity.observation WHERE source = 'fx' AND metric = 'rate' AND day >= DATE '2026-12-14';
                 SELECT wealth.rebuild_snapshots(DATE '2026-12-14', DATE '2026-12-28');",
            )
            .await;
        let idb_fx = db_fx.connect_insights().await;
        let w_fx = idb_fx
            .get_wealth(T_MS, "12m", WealthCcy::Sgd, WealthScope::All)
            .await
            .unwrap();
        assert_eq!(w_fx.total, Some(Money(19365014)));
        assert!(w_fx.partial);
        assert_eq!(w_fx.fx, None);
        let qqq_fx = w_fx
            .accounts
            .iter()
            .flat_map(|a| &a.holdings)
            .find(|h| h.id == "qqq")
            .unwrap();
        assert_eq!(qqq_fx.state, HoldingState::FxMissing);
        assert_eq!(qqq_fx.value, None);
        assert_eq!(qqq_fx.native_value, Some(Money(880438)));
        assert!(qqq_fx.pl.is_some());

        drop(idb_fx);
        db_fx.drop_db().await;
    }

    lock.release().await;
}
