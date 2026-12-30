//! PostgreSQL storage integration tests for Penatia Insights (penatia#17).
//!
//! Covers Contract §3.2 (full privilege matrix under actual logins and default
//! privileges under cluster lock `7310017`), §3.3 (bill schedule vectors,
//! version guard trigger, fixed-observation guard, advisory-lock concurrency,
//! canonical event links), §8.2–§8.6 (exact base seed numbers at pinned T),
//! §8.7 (all 18 server overlays), and §8.9 (supplementary ledger/wealth/bill
//! edge cases).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use penatia_insights::dates::{Day, Month};
use penatia_insights::money::Money;
use penatia_insights::ports::{
    CommitGate, ImportCommitParams, ImportPreviewParams, InsightsError, InsightsStore,
    OwnerHoldGuard,
};
use penatia_insights::rules::merchant_key;
use penatia_insights::types::{
    Attention, BalanceOverdueReason, BudgetState, CategorySource, CiState, ConfigState,
    CostPerPrReason, CreateTransactionRequest, DayState, DuplicateResolution, Flag, Holding,
    HoldingState, ImportItemResult, ImportPreview, ImportWarning, PatchField,
    PatchTransactionRequest, PersonalResponse, PersonalState, PostManualBalanceRequest,
    PostManualPriceRequest, PriceSource, PutSubscriptionRequest, ResolveDuplicateRequest,
    RunResult, SeriesPointState, SetCategoryRequest, Status, SubscriptionAction,
    SubscriptionsState, TransactionMutationResponse, Tx, TxFlow, UsageKind, WealthCcy,
    WealthResponse, WealthScope, WorstLevel,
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

/// Takes the login away from the three Insights roles again, if they exist.
const RESTORE_NOLOGIN: &str = "DO $$
    DECLARE r text;
    BEGIN
      FOR r IN SELECT rolname FROM pg_roles
               WHERE rolname IN ('insights_web', 'insights_config', 'insights_collector')
      LOOP
        EXECUTE format('ALTER ROLE %I NOLOGIN PASSWORD NULL', r);
      END LOOP;
    END$$;";

/// Session-scoped cluster advisory lock (`7310017`) on `postgres` DB (§3.2).
struct RoleLock {
    client: tokio_postgres::Client,
    url: String,
    released: bool,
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
        Self {
            client,
            url: pg_url,
            released: false,
        }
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

    async fn release(mut self) {
        self.client.batch_execute(RESTORE_NOLOGIN).await.unwrap();
        let _ = self
            .client
            .execute("SELECT pg_advisory_unlock($1)", &[&ROLE_LOCK_KEY])
            .await;
        self.released = true;
    }
}

impl Drop for RoleLock {
    /// A panicking test never reaches `release`. Restore the roles from a
    /// connection of its own while this session still holds the advisory lock;
    /// closing the session afterwards releases it.
    fn drop(&mut self) {
        if self.released {
            return;
        }
        let url = self.url.clone();
        let restore = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;
            runtime.block_on(async {
                let (client, conn) = tokio_postgres::connect(&url, NoTls)
                    .await
                    .map_err(std::io::Error::other)?;
                tokio::spawn(conn);
                client
                    .batch_execute(RESTORE_NOLOGIN)
                    .await
                    .map_err(std::io::Error::other)
            })
        });
        if !matches!(restore.join(), Ok(Ok(()))) {
            eprintln!("could not restore NOLOGIN after a failed test");
        }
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

/// Assert that PostgreSQL refused a statement with `code` and a message containing `text`.
fn assert_refused<T: std::fmt::Debug>(
    res: Result<T, tokio_postgres::Error>,
    code: &str,
    text: &str,
    context: &str,
) {
    let err = res.expect_err(context);
    let db = err
        .as_db_error()
        .unwrap_or_else(|| panic!("{context}: not a database error: {err:?}"));
    assert!(
        db.code().code() == code && db.message().contains(text),
        "{context}: expected {code} \"{text}\", got {} \"{}\"",
        db.code().code(),
        db.message()
    );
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
    let Some(base_url) = std::env::var("PENATIA_TEST_DATABASE_URL")
        .ok()
        .filter(|v| !v.is_empty())
    else {
        eprintln!("skipped: PENATIA_TEST_DATABASE_URL is not set");
        return;
    };
    // Acquire both cluster RoleLock and local CONNECT_LOCK so 0007's cluster-wide
    // ALTER ROLE statements never race with other tests (Fable finding 1).
    let lock = RoleLock::acquire(&base_url).await;
    let Some(db) = TestDb::create("mig").await else {
        lock.release().await;
        return;
    };
    let owner = db.connect_owner().await;

    {
        let _guard = CONNECT_LOCK.lock().await;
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

        // Mutate state that re-application MUST preserve (Fable finding 1):
        // configure one source and enable LOGIN on insights_web.
        owner
            .batch_execute(
                "UPDATE activity.source SET configured = true WHERE id = 'github';
                 ALTER ROLE insights_web LOGIN;",
            )
            .await
            .expect("mutate state before second 0007 apply");

        // Apply 0007 a second time (must be idempotent and preserve existing state)
        owner
            .batch_execute(sql7)
            .await
            .expect("second 0007 apply must succeed idempotently");
    }

    // Verify preserved state
    let gh_configured: bool = owner
        .query_one(
            "SELECT configured FROM activity.source WHERE id = 'github'",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    assert!(
        gh_configured,
        "re-applying 0007 must preserve source.configured"
    );

    let web_can_login: bool = owner
        .query_one(
            "SELECT rolcanlogin FROM pg_roles WHERE rolname = 'insights_web'",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    assert!(
        web_can_login,
        "re-applying 0007 must preserve role LOGIN state"
    );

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

    drop(owner);
    lock.release().await;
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
    let changed = cfg
        .execute(
            "UPDATE activity.setting SET value = '480' WHERE key = 'local_utc_offset_minutes'",
            &[],
        )
        .await
        .expect("config update setting");
    assert_eq!(changed, 1, "config update setting");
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
        "SELECT activity.event_link('github', 'fixture/p', 'pull_request', 'pr:F1', '{\"number\":1}'::jsonb)",
        &[],
    )
    .await
    .expect("collector event_link");

    // Exercise collector UPDATE on event/observation/coverage and DELETE on coverage (Fable 11)
    let changed = col.execute(
        "UPDATE activity.event SET title = 'PR 1 updated' WHERE source = 'github' AND external_id = 'pr:F1'",
        &[],
    )
    .await
    .expect("collector update event");
    assert_eq!(changed, 1, "collector update event");
    let changed = col.execute(
        "UPDATE activity.observation SET value = 4 WHERE source = 'github' AND metric = 'commits' AND entity = 'fixture/p' AND day = DATE '2026-12-27'",
        &[],
    )
    .await
    .expect("collector update observation");
    assert_eq!(changed, 1, "collector update observation");
    let changed = col
        .execute(
            "DELETE FROM activity.observation WHERE source = 'github' AND day = DATE '2026-12-27'",
            &[],
        )
        .await
        .expect("collector delete non-fixed observation");
    assert_eq!(changed, 1, "collector delete non-fixed observation");
    let changed = col.execute(
        "UPDATE activity.coverage SET state = 'partial', reason = 'incomplete' WHERE source = 'github' AND day = DATE '2026-12-27'",
        &[],
    )
    .await
    .expect("collector update coverage");
    assert_eq!(changed, 1, "collector update coverage");
    let changed = col
        .execute(
            "DELETE FROM activity.coverage WHERE source = 'github' AND day = DATE '2026-12-27'",
            &[],
        )
        .await
        .expect("collector delete coverage");
    assert_eq!(changed, 1, "collector delete coverage");

    // Exercise config UPDATE/upsert on repo, bill, budget, setting, wealth.account/holding/position (Fable 11)
    let changed = cfg
        .execute(
            "UPDATE activity.repo SET name = 'penatia-main' WHERE id = 'fixture/p'",
            &[],
        )
        .await
        .expect("config update repo");
    assert_eq!(changed, 1, "config update repo");
    cfg.execute(
        "INSERT INTO activity.bill (id, starts_on, name, amount, ccy, interval, day_of_month)
         VALUES ('b1', DATE '2026-01-01', 'Bill One Renamed', 10.00, 'USD', 'monthly', 15)
         ON CONFLICT (id, starts_on) DO UPDATE SET name = EXCLUDED.name",
        &[],
    )
    .await
    .expect("config upsert bill");
    let changed = cfg.execute(
        "UPDATE activity.budget SET amount = 55.00 WHERE scope = 'anthropic' AND effective_from = DATE '2026-01-01'",
        &[],
    )
    .await
    .expect("config update budget");
    assert_eq!(changed, 1, "config update budget");
    cfg.execute(
        "INSERT INTO activity.setting (key, value) VALUES ('test_key', 'test_val')
         ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value",
        &[],
    )
    .await
    .expect("config insert/upsert setting");
    let changed = cfg
        .execute(
            "UPDATE wealth.account SET name = 'Account One' WHERE id = 'a1'",
            &[],
        )
        .await
        .expect("config update wealth.account");
    assert_eq!(changed, 1, "config update wealth.account");
    let changed = cfg
        .execute(
            "UPDATE wealth.holding SET name = 'Manual Holding' WHERE id = 'h_man'",
            &[],
        )
        .await
        .expect("config update wealth.holding");
    assert_eq!(changed, 1, "config update wealth.holding");
    let changed = cfg.execute(
        "UPDATE wealth.position SET quantity = 11 WHERE holding_id = 'h_mkt' AND as_of = DATE '2026-12-01'",
        &[],
    )
    .await
    .expect("config update wealth.position");
    assert_eq!(changed, 1, "config update wealth.position");

    // put_price MUST refuse manual source (valid unprefixed symbol 'QQQ', varying ONE condition at a time!)
    // and bal: subject (valid 'yahoo' source) (Finding 17)
    let err_man_src = col
        .execute(
            "SELECT wealth.put_price('QQQ', DATE '2026-12-27', 'manual', 650.00, 'USD', TIMESTAMPTZ '2026-12-28T00:00:00Z')",
            &[],
        )
        .await
        .expect_err("put_price must reject manual source");
    let msg_man_src = err_man_src.as_db_error().map(|d| d.message()).unwrap_or("");
    assert!(
        msg_man_src.contains("yahoo or coingecko"),
        "unexpected error: {msg_man_src}"
    );
    let err_bal_subj = col
        .execute(
            "SELECT wealth.put_price('bal:h_man', DATE '2026-12-27', 'yahoo', 500.00, 'SGD', TIMESTAMPTZ '2026-12-28T00:00:00Z')",
            &[],
        )
        .await
        .expect_err("put_price must reject bal: subject");
    let msg_bal_subj = err_bal_subj
        .as_db_error()
        .map(|d| d.message())
        .unwrap_or("");
    assert!(
        msg_bal_subj.contains("invalid"),
        "unexpected error: {msg_bal_subj}"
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
        assert_perm_denied(
            cli.execute(
                "SELECT wealth.set_manual_balance('h_man', DATE '2026-12-27', 100.00, DATE '2026-12-28', TIMESTAMPTZ '2026-12-28T01:00:00Z')",
                &[],
            )
            .await,
            &format!("{rname} set_manual_balance"),
        );
        assert_perm_denied(
            cli.execute(
                "SELECT wealth.set_manual_price('h_mkt', DATE '2026-12-27', 100.00, DATE '2026-12-28', TIMESTAMPTZ '2026-12-28T01:00:00Z')",
                &[],
            )
            .await,
            &format!("{rname} set_manual_price"),
        );
        assert_perm_denied(
            cli.execute(
                "SELECT wealth.put_price('QQQ', DATE '2026-12-27', 'yahoo', 100.00, 'USD', TIMESTAMPTZ '2026-12-28T01:00:00Z')",
                &[],
            )
            .await,
            &format!("{rname} put_price"),
        );
        assert_query_perm_denied(
            cli.query(
                "SELECT * FROM activity.bill_due_dates(DATE '2026-01-01', NULL, 'monthly', 15, NULL, DATE '2026-12-01', DATE '2026-12-31')",
                &[],
            )
            .await,
            &format!("{rname} bill_due_dates"),
        );
        assert_query_perm_denied(
            cli.query(
                "SELECT activity.event_link('github', 'fixture/p', 'pull_request', 'pr:F1', '{\"number\":1}'::jsonb)",
                &[],
            )
            .await,
            &format!("{rname} event_link"),
        );
    }

    // --- Default privileges check across all three schemas (tables, sequences, functions) ---
    owner
        .batch_execute(
            "SET ROLE penatia_insights_owner;
             CREATE TABLE activity.future_tbl (id bigint GENERATED BY DEFAULT AS IDENTITY);
             CREATE TABLE ledger.future_tbl (id bigint GENERATED BY DEFAULT AS IDENTITY);
             CREATE TABLE wealth.future_tbl (id bigint GENERATED BY DEFAULT AS IDENTITY);
             CREATE FUNCTION activity.future_fn() RETURNS int LANGUAGE sql AS 'SELECT 1';
             CREATE FUNCTION ledger.future_fn() RETURNS int LANGUAGE sql AS 'SELECT 1';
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
    // insights_web cannot advance future sequences in activity or wealth
    assert_query_perm_denied(
        web.query(
            "SELECT nextval(pg_get_serial_sequence('activity.future_tbl', 'id'))",
            &[],
        )
        .await,
        "web nextval activity.future_tbl",
    );
    assert_query_perm_denied(
        web.query(
            "SELECT nextval(pg_get_serial_sequence('wealth.future_tbl', 'id'))",
            &[],
        )
        .await,
        "web nextval wealth.future_tbl",
    );

    for (rname, cli) in [
        ("insights_collector", &col),
        ("insights_config", &cfg),
        ("penatia_app", &app),
        ("penatia_telemetry", &tel),
    ] {
        for schema in ["activity", "ledger", "wealth"] {
            // By name: looking the sequence up would already need the schema.
            assert_query_perm_denied(
                cli.query(
                    &format!("SELECT nextval('{schema}.future_tbl_id_seq')"),
                    &[],
                )
                .await,
                &format!("{rname} nextval {schema}.future_tbl"),
            );
        }
    }

    // PUBLIC and no login execute future functions in any schema
    for (rname, cli) in [
        ("insights_web", &web),
        ("insights_collector", &col),
        ("insights_config", &cfg),
        ("penatia_app", &app),
        ("penatia_telemetry", &tel),
    ] {
        assert_query_perm_denied(
            cli.query("SELECT activity.future_fn()", &[]).await,
            &format!("{rname} exec activity.future_fn"),
        );
        assert_query_perm_denied(
            cli.query("SELECT ledger.future_fn()", &[]).await,
            &format!("{rname} exec ledger.future_fn"),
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
        ("penatia_telemetry", &tel),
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

    // A refused schema hides a grant on the object inside it, so the grants
    // themselves are read as well: nobody but the web login holds any.
    for role in LOGINS {
        let web_only = role == "insights_web";
        for schema in ["activity", "ledger", "wealth"] {
            let row = owner
                .query_one(
                    "SELECT (SELECT coalesce(string_agg(p, ',' ORDER BY p), '')
                             FROM unnest($3::text[]) p
                             WHERE has_table_privilege($1::text, $2 || '.future_tbl', p)),
                            (SELECT coalesce(string_agg(p, ',' ORDER BY p), '')
                             FROM unnest(ARRAY['SELECT','UPDATE','USAGE']) p
                             WHERE has_sequence_privilege($1::text, $2 || '.future_tbl_id_seq', p)),
                            has_function_privilege($1::text, $2 || '.future_fn()', 'EXECUTE')",
                    &[&role, &schema, &TABLE_PRIVILEGES.as_slice()],
                )
                .await
                .unwrap();
            let got: (String, String, bool) = (row.get(0), row.get(1), row.get(2));
            let table = if web_only { "SELECT" } else { "" };
            let sequence = if web_only && schema == "ledger" {
                "SELECT,USAGE"
            } else {
                ""
            };
            assert_eq!(
                got,
                (table.to_owned(), sequence.to_owned(), false),
                "{role} on future objects of {schema}"
            );
        }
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
// 2b. Every login's effective privilege on every Insights object
// ============================================================================

const LOGINS: [&str; 5] = [
    "insights_web",
    "insights_config",
    "insights_collector",
    "penatia_app",
    "penatia_telemetry",
];
const TABLE_PRIVILEGES: [&str; 8] = [
    "SELECT",
    "INSERT",
    "UPDATE",
    "DELETE",
    "TRUNCATE",
    "REFERENCES",
    "TRIGGER",
    "MAINTAIN",
];

/// Every table with what the web, config and collector logins may do with it as
/// a whole: S(elect), I(nsert), U(pdate), D(elete). Nobody may do anything else.
const TABLE_GRANTS: &[(&str, &str, &str, &str)] = &[
    ("activity.bill", "S", "SIUD", "S"),
    ("activity.budget", "S", "SIU", "S"),
    ("activity.coverage", "S", "", "SIUD"),
    ("activity.event", "S", "", "SIU"),
    ("activity.observation", "S", "", "SIUD"),
    ("activity.rate_day", "S", "", ""),
    ("activity.repo", "S", "SIU", "S"),
    ("activity.setting", "S", "SIU", "S"),
    ("activity.source", "S", "S", "S"),
    ("ledger.category", "S", "", ""),
    ("ledger.duplicate_pair", "SI", "", ""),
    ("ledger.import_batch", "SIU", "", ""),
    ("ledger.merchant", "SIU", "", ""),
    ("ledger.merchant_queue", "SD", "", ""),
    ("ledger.merchant_run", "SID", "", ""),
    ("ledger.month_coverage", "SID", "", ""),
    ("ledger.month_queue", "SD", "", ""),
    ("ledger.month_review", "S", "", ""),
    ("ledger.regular_merchant", "SID", "", ""),
    ("ledger.rule", "SIU", "", ""),
    ("ledger.state", "SU", "", ""),
    ("ledger.subscription_decision", "SIUD", "", ""),
    ("ledger.transaction", "SIU", "", ""),
    ("wealth.account", "S", "SIU", "S"),
    ("wealth.holding", "S", "SIU", "S"),
    ("wealth.position", "S", "SIU", "S"),
    ("wealth.snapshot", "S", "", ""),
    ("wealth.valuation", "S", "", ""),
];

/// Who may execute which function. Every other function is the owner's alone.
const FUNCTION_GRANTS: &[(&str, &[&str])] = &[
    (
        "activity.bill_due_dates",
        &["insights_collector", "insights_web"],
    ),
    (
        "activity.bill_schedule",
        &["insights_collector", "insights_web"],
    ),
    (
        "activity.event_link",
        &["insights_collector", "insights_web"],
    ),
    ("wealth.ensure_snapshots", &["insights_web"]),
    ("wealth.put_price", &["insights_collector"]),
    ("wealth.rebuild_snapshots", &["insights_collector"]),
    ("wealth.refresh_after_config", &["insights_config"]),
    ("wealth.set_manual_balance", &["insights_web"]),
    ("wealth.set_manual_price", &["insights_web"]),
];

#[tokio::test]
async fn review_round3_every_login_has_exactly_its_privileges() {
    let Some(base_url) = std::env::var("PENATIA_TEST_DATABASE_URL")
        .ok()
        .filter(|v| !v.is_empty())
    else {
        eprintln!("skipped: PENATIA_TEST_DATABASE_URL is not set");
        return;
    };
    let lock = RoleLock::acquire(&base_url).await;
    let db = TestDb::create("r3_priv").await.unwrap();
    let (_store, _) = db.connect_store().await;
    let owner = db.connect_owner().await;
    let logins = LOGINS.as_slice();

    // Tables: read from the catalogue, so that a table nobody listed fails too.
    let rows = owner
        .query(
            "SELECT n.nspname || '.' || c.relname, r.role,
                    (SELECT coalesce(string_agg(CASE WHEN p.name IN ('SELECT','INSERT','UPDATE','DELETE')
                                                     THEN left(p.name, 1) ELSE '+' || p.name END,
                                                '' ORDER BY p.at), '')
                     FROM unnest($2::text[]) WITH ORDINALITY p(name, at)
                     WHERE has_table_privilege(r.role, c.oid, p.name))
             FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
             CROSS JOIN unnest($1::text[]) r(role)
             WHERE n.nspname IN ('activity', 'ledger', 'wealth') AND c.relkind IN ('r', 'p', 'v', 'm', 'f')",
            &[&logins, &TABLE_PRIVILEGES.as_slice()],
        )
        .await
        .unwrap();
    let got: BTreeMap<(String, String), String> = rows
        .iter()
        .map(|r| ((r.get(0), r.get(1)), r.get(2)))
        .collect();
    let mut want = BTreeMap::new();
    for (table, web, config, collector) in TABLE_GRANTS {
        for (role, may) in LOGINS.into_iter().zip([web, config, collector, &"", &""]) {
            want.insert(((*table).to_owned(), role.to_owned()), (*may).to_owned());
        }
    }
    assert_eq!(got, want, "table privileges");

    // Columns granted without the table: the two halves of `activity.source`.
    let rows = owner
        .query(
            "SELECT r.role, n.nspname || '.' || c.relname || ' ' || p.name,
                    string_agg(a.attname, ' ' ORDER BY a.attname)
             FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
             JOIN pg_attribute a ON a.attrelid = c.oid AND a.attnum > 0 AND NOT a.attisdropped
             CROSS JOIN unnest($1::text[]) r(role)
             CROSS JOIN unnest(ARRAY['SELECT','INSERT','UPDATE','REFERENCES']) p(name)
             WHERE n.nspname IN ('activity', 'ledger', 'wealth') AND c.relkind IN ('r', 'p', 'v', 'm', 'f')
               AND has_column_privilege(r.role, c.oid, a.attnum, p.name)
               AND NOT has_table_privilege(r.role, c.oid, p.name)
             GROUP BY 1, 2 ORDER BY 1, 2",
            &[&logins],
        )
        .await
        .unwrap();
    let got: Vec<(String, String, String)> = rows
        .iter()
        .map(|r| (r.get(0), r.get(1), r.get(2)))
        .collect();
    let on_source = |role: &str, columns: &str| {
        (
            role.to_owned(),
            "activity.source UPDATE".to_owned(),
            columns.to_owned(),
        )
    };
    assert_eq!(
        got,
        [
            on_source(
                "insights_collector",
                "backfill_cursor covered_through cursor data_as_of last_attempt_at last_error \
                 last_error_kind last_error_status last_failure_at last_incomplete_at \
                 last_success_at next_attempt_at",
            ),
            on_source(
                "insights_config",
                "configured estimated interval_s lag_s note"
            ),
        ],
        "column privileges"
    );

    // Sequences: only the ledger's, only for the web login, and never `setval`.
    let rows = owner
        .query(
            "SELECT n.nspname, c.relname, r.role,
                    (SELECT coalesce(string_agg(p, ',' ORDER BY p), '')
                     FROM unnest(ARRAY['SELECT','UPDATE','USAGE']) p
                     WHERE has_sequence_privilege(r.role, c.oid, p))
             FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
             CROSS JOIN unnest($1::text[]) r(role)
             WHERE n.nspname IN ('activity', 'ledger', 'wealth') AND c.relkind = 'S'",
            &[&logins],
        )
        .await
        .unwrap();
    assert!(!rows.is_empty());
    for r in &rows {
        let (schema, name, role, may): (String, String, String, String) =
            (r.get(0), r.get(1), r.get(2), r.get(3));
        let want = if schema == "ledger" && role == "insights_web" {
            "SELECT,USAGE"
        } else {
            ""
        };
        assert_eq!(may, want, "{role} on sequence {schema}.{name}");
    }

    // Functions, trigger functions included.
    let rows = owner
        .query(
            "SELECT n.nspname || '.' || p.proname,
                    array_agg(r.role ORDER BY r.role)
             FROM pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace
             CROSS JOIN unnest($1::text[]) r(role)
             WHERE n.nspname IN ('activity', 'ledger', 'wealth')
               AND has_function_privilege(r.role, p.oid, 'EXECUTE')
             GROUP BY p.oid, 1 ORDER BY 1",
            &[&logins],
        )
        .await
        .unwrap();
    let got: Vec<(String, Vec<String>)> = rows.iter().map(|r| (r.get(0), r.get(1))).collect();
    let want: Vec<(String, Vec<String>)> = FUNCTION_GRANTS
        .iter()
        .map(|(name, roles)| {
            let roles = roles.iter().map(|r| (*r).to_owned()).collect();
            ((*name).to_owned(), roles)
        })
        .collect();
    assert_eq!(got, want, "function privileges");

    // Schemas: usable or not, and nobody creates anything in them.
    for schema in ["activity", "ledger", "wealth"] {
        for role in LOGINS {
            let row = owner
                .query_one(
                    "SELECT has_schema_privilege($1::text, $2::text, 'USAGE'),
                            has_schema_privilege($1::text, $2::text, 'CREATE')",
                    &[&role, &schema],
                )
                .await
                .unwrap();
            let usable = match role {
                "insights_web" => true,
                "insights_config" | "insights_collector" => schema != "ledger",
                _ => false,
            };
            assert_eq!(
                (row.get::<_, bool>(0), row.get::<_, bool>(1)),
                (usable, false),
                "{role} on schema {schema}"
            );
        }
    }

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
                let reason = match vs.name.as_str() {
                    "two versions due in December" => "due in the same month",
                    "overlapping ranges" => "overlapping bill versions",
                    "frequency change under one id" => "cannot change interval",
                    other => panic!("version_set {other} must be accepted: {res:?}"),
                };
                assert_refused(res, "P0001", reason, &vs.name);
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
    assert_refused(
        owner
            .execute(
                "UPDATE activity.bill SET amount = 12.00 WHERE id = 'test-30'",
                &[],
            )
            .await,
        "P0001",
        "cannot modify posted bill version",
        "amount edit of posted version must fail",
    );
    assert_refused(
        owner
            .execute(
                "UPDATE activity.bill SET id = 'test-30-renamed' WHERE id = 'test-30'",
                &[],
            )
            .await,
        "P0001",
        "cannot change bill id",
        "id change must fail",
    );
    assert_refused(
        owner
            .batch_execute(
                "BEGIN;
                 SELECT set_config('penatia.bill_today', '2026-12-28', true);
                 DELETE FROM activity.bill WHERE id = 'test-30';
                 COMMIT;",
            )
            .await,
        "P0001",
        "cannot delete posted bill version",
        "delete of posted version must fail",
    );
    let _ = owner.batch_execute("ROLLBACK;").await;
    assert_refused(
        owner
            .execute(
                "UPDATE activity.observation SET value = 99.00 WHERE source = 'fixed' AND entity = 'test-30' AND day = DATE '2026-01-30'",
                &[],
            )
            .await,
        "P0001",
        "fixed observations cannot be updated",
        "update of fixed observation must fail",
    );
    assert_refused(
        owner
            .execute(
                "DELETE FROM activity.observation WHERE source = 'fixed' AND entity = 'test-30' AND day = DATE '2026-01-30'",
                &[],
            )
            .await,
        "P0001",
        "fixed observations cannot be deleted",
        "delete of fixed observation must fail",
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
    assert_refused(
        owner
            .batch_execute(
                "BEGIN;
                 SELECT set_config('penatia.bill_today', '2026-12-28', true);
                 DELETE FROM activity.bill WHERE id = 'unposted-started';
                 COMMIT;",
            )
            .await,
        "P0001",
        "that has already started",
        "started unposted bill cannot be deleted",
    );
    let _ = owner.batch_execute("ROLLBACK;").await;
    assert_refused(
        owner
            .execute(
                "DELETE FROM activity.bill WHERE id = 'unposted-future'",
                &[],
            )
            .await,
        "P0001",
        "requires penatia.bill_today",
        "deletion without penatia.bill_today must fail",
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
        assert_refused(
            edit_task.await.unwrap(),
            "P0001",
            "cannot modify posted bill version",
            "edit after posting commits must fail",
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
        assert_refused(
            owner
                .execute(
                    "INSERT INTO activity.event (source, external_id, kind, entity, occurred_at, title, url, attrs, fetched_at)
                     VALUES ('github', 'pr:F12', 'pull_request', 'fixture/penatia', TIMESTAMPTZ '2026-12-27T10:00:00Z',
                             'Bad', $1, '{\"number\":12}'::jsonb, TIMESTAMPTZ '2026-12-28T00:00:00Z')",
                    &[&bad_url],
                )
                .await,
            "23514",
            "event",
            &format!("non-canonical url must be rejected: {bad_url}"),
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
    // The market is open, so the quote's day is the 28th while its data ends at the
    // fetch at 23:00 UTC on the 27th.
    assert_eq!(src_by_id("coingecko").data_as_of, Some(1_798_412_400_000));
    let wealth_eth = idb
        .get_wealth(T_MS, "12m", WealthCcy::Sgd, WealthScope::All)
        .await
        .unwrap();
    let eth = wealth_eth
        .accounts
        .iter()
        .flat_map(|a| &a.holdings)
        .find(|h| h.id == "eth")
        .unwrap();
    assert_eq!(eth.price_day, Some(Day::parse("2026-12-28").unwrap()));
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

        // set_manual_price: a bad price or day on an eligible holding is invalid; a manual,
        // closed or unknown holding is not found (§§2.3, 3.3)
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

// ============================================================================
// 8. Review Round 1: deterministic CSV preview/commit pairing, optimistic
//    version bumps on pairing changes, income duplicates, both resolution,
//    preview drift, manual retry identity across account drift, period bounds
// ============================================================================

#[tokio::test]
async fn review_round1_ledger_duplicates_versions_and_retries() {
    let Some(base_url) = std::env::var("PENATIA_TEST_DATABASE_URL")
        .ok()
        .filter(|v| !v.is_empty())
    else {
        eprintln!("skipped: PENATIA_TEST_DATABASE_URL is not set");
        return;
    };
    let lock = RoleLock::acquire(&base_url).await;

    let db = TestDb::create("r1_led").await.unwrap();
    let (_store, _) = db.connect_store().await;
    db.load_base().await;
    let idb = db.connect_insights().await;

    // 1. Competing CSV rows (26th BEFORE 24th) vs manual entry on 24th:
    //    preview AND commit MUST select the identical closest match (24th),
    //    AND pairing MUST bump the manual row's version (1 -> 2) so stale v1 conflicts!
    let (created_m, m_resp) = idb
        .create_transaction(
            T_MS,
            CreateTransactionRequest {
                client_id: "11111111-1111-4111-8111-111111111111".to_owned(),
                merchant: "Competing Cafe".to_owned(),
                amount: "15.00".to_owned(),
                day: "2026-12-24".to_owned(),
                flow: TxFlow::Spend,
                category: Some("Dining".to_owned()),
                note: "manual note".to_owned(),
                account: Some("dbs-savings".to_owned()),
            },
            allow_commit(),
        )
        .await
        .unwrap();
    assert!(created_m);
    assert_eq!(m_resp.tx.version, 1);
    let m_id: i64 = m_resp.tx.id.parse().unwrap();

    // Also add a manual INCOME entry on 24 Dec (Finding 2 / Fable 4: income duplicates must match!)
    let (_, inc_resp) = idb
        .create_transaction(
            T_MS,
            CreateTransactionRequest {
                client_id: "22222222-2222-4222-8222-222222222222".to_owned(),
                merchant: "Bonus Payout".to_owned(),
                amount: "250.00".to_owned(),
                day: "2026-12-24".to_owned(),
                flow: TxFlow::Income,
                category: None,
                note: String::new(),
                account: Some("dbs-savings".to_owned()),
            },
            allow_commit(),
        )
        .await
        .unwrap();
    let inc_id: i64 = inc_resp.tx.id.parse().unwrap();
    assert_eq!(inc_resp.tx.version, 1);

    let competing_csv = concat!(
        "Transaction Date,Reference,Debit Amount,Credit Amount,Transaction Ref1,Transaction Ref2,Transaction Ref3\n",
        "26 Dec 2026,POS,15.00,,Competing Cafe,,\n",
        "24 Dec 2026,POS,15.00,,Competing Cafe,,\n",
        "24 Dec 2026,ICT,,250.00,Bonus Payout,,\n",
    );
    // Add an income rule for BONUS PAYOUT so bank credit gets flow='income'
    db.exec_owner(
        "INSERT INTO ledger.rule (priority, match_type, pattern, category, flow, enabled, created_at)
         VALUES (200, 'contains', 'BONUS PAYOUT', NULL, 'income', true, TIMESTAMPTZ '2026-12-01T00:00:00Z');",
    )
    .await;

    let prev = idb
        .preview_import(
            T_MS,
            ImportPreviewParams {
                account: "dbs-savings".to_owned(),
                name: "competing.csv".to_owned(),
                period: None,
            },
            competing_csv.as_bytes().to_vec(),
        )
        .await
        .unwrap();
    // Line 2 (26 Dec) MUST be plain `new`; Line 3 (24 Dec, dist=0) MUST be `new_manual_match` for m_id!
    assert_eq!(
        prev.items[0].result,
        penatia_insights::types::ImportItemResult::New
    );
    assert_eq!(prev.items[0].manual_match, None);
    assert_eq!(
        prev.items[1].result,
        penatia_insights::types::ImportItemResult::NewManualMatch
    );
    assert_eq!(
        prev.items[1].manual_match.as_deref(),
        Some(m_resp.tx.id.as_str())
    );
    // Line 4 (24 Dec Bonus Payout income) MUST match manual income row inc_id!
    assert_eq!(
        prev.items[2].result,
        penatia_insights::types::ImportItemResult::NewManualMatch
    );
    assert_eq!(
        prev.items[2].manual_match.as_deref(),
        Some(inc_resp.tx.id.as_str())
    );

    // Commit the exact preview
    idb.commit_import(
        T_MS,
        ImportCommitParams {
            account: "dbs-savings".to_owned(),
            name: "competing.csv".to_owned(),
            period: None,
            sha256: prev.sha256.clone(),
            preview: prev.preview.clone(),
        },
        competing_csv.as_bytes().to_vec(),
        allow_commit(),
    )
    .await
    .unwrap();

    // Verify commit paired m_id with the 24 Dec bank row (matching preview!) AND bumped m_id's version to 2!
    let pers = idb
        .get_spending_personal(T_MS, Some(Month::parse("2026-12").unwrap()))
        .await
        .unwrap();
    let m_after = pers
        .transactions
        .iter()
        .find(|t| t.id == m_resp.tx.id)
        .unwrap();
    assert_eq!(
        m_after.version, 2,
        "pairing must increment manual row version"
    );
    let paired_bank_id = m_after.duplicate_of.as_ref().expect("manual row paired");
    let paired_bank = pers
        .transactions
        .iter()
        .find(|t| &t.id == paired_bank_id)
        .unwrap();
    assert_eq!(
        paired_bank.day,
        Day::parse("2026-12-24").unwrap(),
        "commit must select identical 24 Dec closest match as preview"
    );
    // Income manual row also paired and bumped to version 2 (not double-counted!)
    let inc_after = pers
        .transactions
        .iter()
        .find(|t| t.id == inc_resp.tx.id)
        .unwrap();
    assert_eq!(inc_after.version, 2);
    assert!(inc_after.duplicate_of.is_some());
    assert!(
        !inc_after.counted,
        "pending duplicate income must not be counted twice"
    );

    // Stale version 1 on m_id MUST now fail with Conflict (Finding 3 / Fable 5)!
    let stale_err = idb
        .patch_transaction(
            T_MS,
            m_id,
            PatchTransactionRequest {
                expected_version: 1,
                merchant: None,
                amount: None,
                day: None,
                flow: None,
                category: PatchField::Missing,
                note: Some("stale edit".to_owned()),
            },
            allow_commit(),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(stale_err, InsightsError::Conflict(_)),
        "expected Conflict for stale version 1 after pairing, got {stale_err:?}"
    );

    // Date edit on m_id (from 24 Dec -> 26 Dec) re-pairs it to the 26 Dec bank row!
    let bank_26 = pers
        .transactions
        .iter()
        .find(|t| t.merchant == "Competing Cafe" && t.day == Day::parse("2026-12-26").unwrap())
        .unwrap();
    let patched = idb
        .patch_transaction(
            T_MS,
            m_id,
            PatchTransactionRequest {
                expected_version: 2,
                merchant: None,
                amount: None,
                day: Some("2026-12-26".to_owned()),
                flow: None,
                category: PatchField::Missing,
                note: None,
            },
            allow_commit(),
        )
        .await
        .unwrap();
    assert_eq!(patched.tx.version, 3);
    assert_eq!(
        patched.tx.duplicate_of.as_deref(),
        Some(bank_26.id.as_str())
    );

    // Resolve duplicate as `both` (Fable 11): keeps both rows, clears duplicate_of, never re-pairs
    let both_res = idb
        .resolve_duplicate(
            T_MS,
            inc_id,
            ResolveDuplicateRequest {
                resolution: DuplicateResolution::Both,
                expected_version: inc_after.version,
                original_expected_version: 1,
            },
            allow_commit(),
        )
        .await
        .unwrap();
    assert_eq!(both_res.kept.len(), 2);
    assert!(both_res.kept.iter().all(|t| t.duplicate_of.is_none()));
    // Later edits that look for a partner again do not re-pair the two rows.
    let mut kept_manual = both_res
        .kept
        .iter()
        .find(|t| t.id == inc_id.to_string())
        .unwrap()
        .clone();
    let day_before = kept_manual.day;
    for day in [day_before.add_days(1), day_before] {
        kept_manual = idb
            .patch_transaction(
                T_MS,
                inc_id,
                PatchTransactionRequest {
                    day: Some(day.to_string()),
                    ..no_patch(kept_manual.version)
                },
                allow_commit(),
            )
            .await
            .unwrap()
            .tx;
        let december = idb
            .get_spending_personal(T_MS, Some(Month::parse("2026-12").unwrap()))
            .await
            .unwrap();
        let stored = december
            .transactions
            .iter()
            .find(|t| t.id == kept_manual.id)
            .unwrap();
        assert_eq!(stored.duplicate_of, None, "re-paired after moving to {day}");
    }

    // 2. Bank-first arrival: create manual row matching an already-imported bank row -> possible_duplicate == true
    let (_, bf_resp) = idb
        .create_transaction(
            T_MS,
            CreateTransactionRequest {
                client_id: "33333333-3333-4333-8333-333333333333".to_owned(),
                merchant: "Competing Cafe".to_owned(),
                amount: "15.00".to_owned(),
                day: "2026-12-24".to_owned(),
                flow: TxFlow::Spend,
                category: Some("Dining".to_owned()),
                note: String::new(),
                account: Some("dbs-savings".to_owned()),
            },
            allow_commit(),
        )
        .await
        .unwrap();
    assert!(bf_resp.possible_duplicate);
    assert_eq!(
        bf_resp.tx.duplicate_of.as_deref(),
        Some(paired_bank.id.as_str())
    );

    // 3. Rule preview drift (`preview_changed`) when another matching row arrives (Fable 11)
    let rprev = idb.preview_rule(T_MS, 114, "Dining").await.unwrap();
    // Add another uncategorised matching SQ *KIOSK row
    idb.create_transaction(
        T_MS,
        CreateTransactionRequest {
            client_id: "44444444-4444-4444-8444-444444444444".to_owned(),
            merchant: "SQ *KIOSK 9999".to_owned(),
            amount: "5.50".to_owned(),
            day: "2026-12-27".to_owned(),
            flow: TxFlow::Spend,
            category: None,
            note: String::new(),
            account: Some("dbs-savings".to_owned()),
        },
        allow_commit(),
    )
    .await
    .unwrap();
    let drift_err = idb
        .set_transaction_category(
            T_MS,
            114,
            SetCategoryRequest {
                category: "Dining".to_owned(),
                rule: true,
                expected_version: 1,
                preview: Some(rprev.preview),
            },
            allow_commit(),
        )
        .await
        .unwrap_err();
    assert!(matches!(drift_err, InsightsError::PreviewChanged(_)));

    // 4. Import preview drift when a matching manual row arrives between preview and commit (Fable 11)
    let csv_drift = concat!(
        "Transaction Date,Reference,Debit Amount,Credit Amount,Transaction Ref1,Transaction Ref2,Transaction Ref3\n",
        "27 Dec 2026,POS,42.00,,Drift Bakery,,\n",
    );
    let iprev = idb
        .preview_import(
            T_MS,
            ImportPreviewParams {
                account: "dbs-savings".to_owned(),
                name: "drift.csv".to_owned(),
                period: None,
            },
            csv_drift.as_bytes().to_vec(),
        )
        .await
        .unwrap();
    idb.create_transaction(
        T_MS,
        CreateTransactionRequest {
            client_id: "55555555-5555-4555-8555-555555555555".to_owned(),
            merchant: "Drift Bakery".to_owned(),
            amount: "42.00".to_owned(),
            day: "2026-12-27".to_owned(),
            flow: TxFlow::Spend,
            category: None,
            note: String::new(),
            account: Some("dbs-savings".to_owned()),
        },
        allow_commit(),
    )
    .await
    .unwrap();
    let idrift_err = idb
        .commit_import(
            T_MS,
            ImportCommitParams {
                account: "dbs-savings".to_owned(),
                name: "drift.csv".to_owned(),
                period: None,
                sha256: iprev.sha256,
                preview: iprev.preview,
            },
            csv_drift.as_bytes().to_vec(),
            allow_commit(),
        )
        .await
        .unwrap_err();
    assert!(matches!(idrift_err, InsightsError::PreviewChanged(_)));

    // 5. Manual retry identity with omitted account AFTER a second account alias appears (Finding 11)
    let omit_req = CreateTransactionRequest {
        client_id: "66666666-6666-4666-8666-666666666666".to_owned(),
        merchant: "Omitted Alias Shop".to_owned(),
        amount: "11.00".to_owned(),
        day: "2026-12-27".to_owned(),
        flow: TxFlow::Spend,
        category: Some("Shopping".to_owned()),
        note: "retry test".to_owned(),
        account: None,
    };
    let (created1, first_res) = idb
        .create_transaction(T_MS, omit_req.clone(), allow_commit())
        .await
        .unwrap();
    assert!(created1);
    assert_eq!(first_res.tx.account, "dbs-savings");

    // Introduce a second account alias ("ocbc-card") so the default would now become "personal"
    idb.create_transaction(
        T_MS,
        CreateTransactionRequest {
            client_id: "77777777-7777-4777-8777-777777777777".to_owned(),
            merchant: "Second Account Tx".to_owned(),
            amount: "9.00".to_owned(),
            day: "2026-12-27".to_owned(),
            flow: TxFlow::Spend,
            category: Some("Shopping".to_owned()),
            note: String::new(),
            account: Some("ocbc-card".to_owned()),
        },
        allow_commit(),
    )
    .await
    .unwrap();

    // Retry identical omitted-account request -> MUST return 200 (created = false) with original row!
    let (created2, retry_res) = idb
        .create_transaction(T_MS, omit_req.clone(), allow_commit())
        .await
        .unwrap();
    assert!(!created2);
    assert_eq!(retry_res.tx.id, first_res.tx.id);
    assert_eq!(retry_res.tx.account, "dbs-savings");

    // Retry with changed payload -> MUST return Conflict!
    let mut changed_req = omit_req;
    changed_req.amount = "12.00".to_owned();
    let retry_conflict = idb
        .create_transaction(T_MS, changed_req, allow_commit())
        .await
        .unwrap_err();
    assert!(matches!(retry_conflict, InsightsError::Conflict(_)));

    // 6. Header-only CSV (0 rows) and unbounded period bounds (Fable 21 & 27)
    let hdr_only = b"Transaction Date,Reference,Debit Amount,Credit Amount\n";
    let hdr_prev = idb
        .preview_import(
            T_MS,
            ImportPreviewParams {
                account: "dbs-savings".to_owned(),
                name: "empty.csv".to_owned(),
                period: None,
            },
            hdr_only.to_vec(),
        )
        .await
        .unwrap();
    assert_eq!(hdr_prev.rows, 0);

    let future_period = idb
        .preview_import(
            T_MS,
            ImportPreviewParams {
                account: "dbs-savings".to_owned(),
                name: "fut.csv".to_owned(),
                period: Some((
                    Day::parse("2026-12-01").unwrap(),
                    Day::parse("2026-12-29").unwrap(),
                )),
            },
            hdr_only.to_vec(),
        )
        .await
        .unwrap_err();
    assert!(matches!(future_period, InsightsError::Invalid { .. }));

    let huge_period = idb
        .preview_import(
            T_MS,
            ImportPreviewParams {
                account: "dbs-savings".to_owned(),
                name: "huge.csv".to_owned(),
                period: Some((
                    Day::parse("2020-01-01").unwrap(),
                    Day::parse("2026-12-28").unwrap(),
                )),
            },
            hdr_only.to_vec(),
        )
        .await
        .unwrap_err();
    assert!(matches!(huge_period, InsightsError::Invalid { .. }));

    drop(idb);
    lock.release().await;
    db.drop_db().await;
}

// ============================================================================
// 9. Review Round 1: §3.2–3.3 config repeat upsert as `insights_config` (Finding 14)
// ============================================================================

#[tokio::test]
async fn review_round1_bill_config_upserts_and_trigger_guards() {
    let Some(base_url) = std::env::var("PENATIA_TEST_DATABASE_URL")
        .ok()
        .filter(|v| !v.is_empty())
    else {
        eprintln!("skipped: PENATIA_TEST_DATABASE_URL is not set");
        return;
    };
    let lock = RoleLock::acquire(&base_url).await;
    let db = TestDb::create("r1_bill").await.unwrap();
    let (_store, _) = db.connect_store().await;
    lock.establish_all_logins().await;

    let cfg = db.connect_role("insights_config", CONFIG_PASSWORD).await;
    let col = db
        .connect_role("insights_collector", COLLECTOR_PASSWORD)
        .await;

    let upsert_sql = "INSERT INTO activity.bill
            (id, starts_on, name, amount, ccy, interval, day_of_month, month_of_year, ends_on)
         VALUES ($1, ($2::text)::date, $3, ($4::text)::numeric, 'USD', 'monthly', $5, NULL, ($6::text)::date)
         ON CONFLICT (id, starts_on) DO UPDATE
             SET name = EXCLUDED.name,
                 amount = EXCLUDED.amount,
                 interval = EXCLUDED.interval,
                 day_of_month = EXCLUDED.day_of_month,
                 month_of_year = EXCLUDED.month_of_year,
                 ends_on = EXCLUDED.ends_on";

    // First insert + unchanged repeat upsert as `insights_config` (Finding 14)
    cfg.execute(
        upsert_sql,
        &[
            &"sub-a",
            &"2026-01-01",
            &"Sub A",
            &"20.00",
            &15_i16,
            &Option::<&str>::None,
        ],
    )
    .await
    .expect("first config bill upsert");
    cfg.execute(
        upsert_sql,
        &[
            &"sub-a",
            &"2026-01-01",
            &"Sub A",
            &"20.00",
            &15_i16,
            &Option::<&str>::None,
        ],
    )
    .await
    .expect("repeat identical config bill upsert must succeed");

    // Legal future edit before any posting (change amount 20 -> 25)
    cfg.execute(
        upsert_sql,
        &[
            &"sub-a",
            &"2026-01-01",
            &"Sub A",
            &"25.00",
            &15_i16,
            &Option::<&str>::None,
        ],
    )
    .await
    .expect("legal unposted config bill upsert");

    // Collector posts Jan 15 charge
    col.execute(
        "INSERT INTO activity.observation (source, metric, entity, day, value, unit, estimated, fetched_at)
         VALUES ('fixed', 'cost', 'sub-a', DATE '2026-01-15', 25.00, 'USD', false, TIMESTAMPTZ '2026-01-15T01:00:00Z')",
        &[],
    )
    .await
    .expect("collector posts charge");

    // Unchanged repeat upsert STILL succeeds after posting!
    cfg.execute(
        upsert_sql,
        &[
            &"sub-a",
            &"2026-01-01",
            &"Sub A",
            &"25.00",
            &15_i16,
            &Option::<&str>::None,
        ],
    )
    .await
    .expect("unchanged repeat upsert after posting must succeed");

    // Forbidden historical amount change on posted version fails via BEFORE UPDATE trigger
    let err_amt = cfg
        .execute(
            upsert_sql,
            &[
                &"sub-a",
                &"2026-01-01",
                &"Sub A",
                &"30.00",
                &15_i16,
                &Option::<&str>::None,
            ],
        )
        .await
        .expect_err("amount change on posted version must fail");
    let msg_amt = err_amt.as_db_error().map(|d| d.message()).unwrap_or("");
    assert!(
        msg_amt.contains("posted"),
        "expected posted-version error, got {msg_amt}"
    );

    // Forbidden non-amount field (day_of_month) change on posted version fails (Fable 27)
    let err_dom = cfg
        .execute(
            upsert_sql,
            &[
                &"sub-a",
                &"2026-01-01",
                &"Sub A",
                &"25.00",
                &16_i16,
                &Option::<&str>::None,
            ],
        )
        .await
        .expect_err("day_of_month change on posted version must fail");
    let msg_dom = err_dom.as_db_error().map(|d| d.message()).unwrap_or("");
    assert!(
        msg_dom.contains("posted"),
        "expected posted-version error, got {msg_dom}"
    );

    // Overlapping distinct key (different starts_on) still rejected!
    let err_ov = cfg
        .execute(
            upsert_sql,
            &[
                &"sub-a",
                &"2026-06-01",
                &"Sub A",
                &"25.00",
                &15_i16,
                &Option::<&str>::None,
            ],
        )
        .await
        .expect_err("overlapping distinct starts_on must fail");
    let msg_ov = err_ov.as_db_error().map(|d| d.message()).unwrap_or("");
    assert!(
        msg_ov.contains("overlap"),
        "expected overlap error, got {msg_ov}"
    );

    drop(cfg);
    drop(col);
    lock.release().await;
    db.drop_db().await;
}

// ============================================================================
// 10. Review Round 1: temporal cutoffs, block failure & timeout isolation,
//     wealth refresh_after_config purge, position kind guard, direct SQL setter checks
// ============================================================================

#[tokio::test]
async fn review_round1_consistency_timeouts_and_wealth_guards() {
    let Some(base_url) = std::env::var("PENATIA_TEST_DATABASE_URL")
        .ok()
        .filter(|v| !v.is_empty())
    else {
        eprintln!("skipped: PENATIA_TEST_DATABASE_URL is not set");
        return;
    };
    let lock = RoleLock::acquire(&base_url).await;

    let db = TestDb::create("r1_con").await.unwrap();
    let (_store, _) = db.connect_store().await;
    db.load_base().await;
    let idb = db.connect_insights().await;
    let owner = db.connect_owner().await;

    // 1. Temporal bounds (Finding 7): future fetched_at, occurred_at > fetched_at,
    //    and future-dated bank rows MUST NOT affect reports at T!
    let work_base = idb.get_spending_work(T_MS, "mtd", true).await.unwrap();
    let pers_base = idb
        .get_spending_personal(T_MS, Some(Month::parse("2026-12").unwrap()))
        .await
        .unwrap();
    let act_base = idb.get_activity(T_MS, "7d", None).await.unwrap();

    owner
        .batch_execute(
            "INSERT INTO activity.observation (source, metric, entity, day, value, unit, estimated, fetched_at)
             VALUES ('openai', 'cost', 'future-model', DATE '2026-12-28', 999.00, 'USD', false, TIMESTAMPTZ '2026-12-28T05:00:00Z');
             INSERT INTO activity.event (source, external_id, kind, entity, occurred_at, title, url, attrs, fetched_at)
             VALUES ('github', 'run:9999999991', 'ci_run', 'fixture/penatia', TIMESTAMPTZ '2026-12-28T01:11:00Z',
                     'future fetch', 'https://github.com/fixture/penatia/actions/runs/9999999991',
                     '{\"conclusion\":\"failure\",\"workflow\":\"ci\",\"run_number\":99991,\"duration_s\":10}'::jsonb,
                     TIMESTAMPTZ '2026-12-28T01:00:00Z');
             INSERT INTO ledger.transaction
                (account, booked_on, amount, ccy, description, reference, merchant,
                 category, category_by, flow, origin, status, fingerprint, note, created_at, updated_at)
             VALUES ('dbs-savings', DATE '2026-12-29', -500.00, 'SGD', 'Future Bank', 'POS', 'Future Bank',
                     'Shopping', 'manual', 'spend', 'csv', 'posted', 'future-bank-fp', '',
                     TIMESTAMPTZ '2026-12-28T01:00:00Z', TIMESTAMPTZ '2026-12-28T01:00:00Z');",
        )
        .await
        .unwrap();

    let work_after_fut = idb.get_spending_work(T_MS, "mtd", true).await.unwrap();
    assert_eq!(work_after_fut.month.spent, work_base.month.spent);
    let pers_after_fut = idb
        .get_spending_personal(T_MS, Some(Month::parse("2026-12").unwrap()))
        .await
        .unwrap();
    assert_eq!(pers_after_fut.summary.spent, pers_base.summary.spent);
    let act_after_fut = idb.get_activity(T_MS, "7d", None).await.unwrap();
    assert_eq!(
        act_after_fut.ci.as_ref().unwrap().failed,
        act_base.ci.as_ref().unwrap().failed
    );

    // 2. Wealth guards (Finding 15 & Fable 11):
    //    - Moving opened_on forward + refresh_after_config purges prior snapshots, also when it
    //      was the earliest holding and the first holding day moves with it.
    owner
        .batch_execute(
            "INSERT INTO wealth.holding (id, account_id, name, class, ccy, liquid, kind, sort, opened_on)
             VALUES ('move_open', 'dbs-savings', 'Move Open', 'cash', 'SGD', true, 'manual', 30, DATE '2025-12-01');
             SELECT wealth.set_manual_balance('move_open', DATE '2025-12-01', 500.00, DATE '2026-12-28', TIMESTAMPTZ '2025-12-01T00:00:00Z');",
        )
        .await
        .unwrap();
    let pre_cnt: i64 = owner
        .query_one(
            "SELECT count(*) FROM wealth.snapshot WHERE holding_id = 'move_open' AND day < DATE '2025-12-20'",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    assert!(pre_cnt > 0);
    // A run with a later day leaves days after today; the refresh drops them too.
    let after_today = || async {
        owner
            .query_one(
                "SELECT count(*) FROM wealth.snapshot WHERE day > DATE '2026-12-28'",
                &[],
            )
            .await
            .unwrap()
            .get::<_, i64>(0)
    };
    owner
        .batch_execute("SELECT wealth.rebuild_snapshots(DATE '2026-12-28', DATE '2026-12-30');")
        .await
        .unwrap();
    assert!(after_today().await > 0);

    owner
        .batch_execute(
            "UPDATE wealth.holding SET opened_on = DATE '2025-12-20' WHERE id = 'move_open';
             SELECT wealth.refresh_after_config(DATE '2026-12-28');",
        )
        .await
        .unwrap();
    let post_cnt: i64 = owner
        .query_one(
            "SELECT count(*) FROM wealth.snapshot WHERE holding_id = 'move_open' AND day < DATE '2025-12-20'",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(
        post_cnt, 0,
        "refresh_after_config must purge snapshots before new opened_on"
    );
    assert_eq!(after_today().await, 0, "days after today must be purged");

    //    - Non-market position rejected by wealth.position_kind_guard trigger
    let pos_err = owner
        .execute(
            "INSERT INTO wealth.position (holding_id, as_of, quantity) VALUES ('sgd', DATE '2026-12-28', 1)",
            &[],
        )
        .await
        .expect_err("wealth.position must reject manual holding");
    let msg_pos = pos_err.as_db_error().map(|d| d.message()).unwrap_or("");
    assert!(
        msg_pos.contains("market"),
        "expected market-only error, got {msg_pos}"
    );

    //    - Closed MARKET holding rejected cleanly by set_manual_price (varying ONLY closed_on!)
    owner
        .batch_execute(
            "INSERT INTO wealth.holding (id, account_id, name, class, ccy, liquid, kind, symbol, price_source, sort, opened_on, closed_on)
             VALUES ('closed_mkt', 'brokerage', 'Closed Mkt', 'equities', 'USD', true, 'market', 'CLOSED', 'manual', 31, DATE '2025-12-23', DATE '2026-12-01');
             INSERT INTO wealth.position (holding_id, as_of, quantity) VALUES ('closed_mkt', DATE '2025-12-23', 5);",
        )
        .await
        .unwrap();
    let closed_mkt_err = idb
        .set_manual_price(
            T_MS,
            PostManualPriceRequest {
                holding_id: "closed_mkt".to_owned(),
                price: "50.00".to_owned(),
                day: "2026-11-15".to_owned(),
            },
            allow_commit(),
        )
        .await
        .unwrap_err();
    assert!(matches!(closed_mkt_err, InsightsError::NotFound(_)));

    //    - Direct SQL setter boundary checks (over-limit, excess scale, NaN, Infinity, sign)
    let balance = "amount must be between 0 and 99999999.00 with at most 2 decimals";
    let price = "price must be positive, at most 99999999, with at most 8 decimals";
    for (setter, holding, value, reason) in [
        ("balance", "sgd", "100000000.00", balance),
        ("balance", "sgd", "1.001", balance),
        ("balance", "sgd", "-0.01", balance),
        ("balance", "sgd", "'NaN'", balance),
        ("balance", "sgd", "'Infinity'", balance),
        ("price", "qqq", "100000000", price),
        ("price", "qqq", "1.123456789", price),
        ("price", "qqq", "'NaN'", price),
        ("price", "qqq", "'Infinity'", price),
        ("price", "qqq", "0", price),
        ("price", "qqq", "-1", price),
    ] {
        let sql = format!(
            "SELECT wealth.set_manual_{setter}('{holding}', DATE '2026-12-28', {value}::numeric,
                                               DATE '2026-12-28', TIMESTAMPTZ '2026-12-28T01:12:00Z')"
        );
        assert_refused(owner.execute(&sql, &[]).await, "22023", reason, &sql);
    }

    //    - Verify px:QQQ row after set_manual_price has exact fetched_at == T, source='manual', ccy='USD'
    idb.set_manual_price(
        T_MS,
        PostManualPriceRequest {
            holding_id: "qqq".to_owned(),
            price: "680.12345678".to_owned(),
            day: "2026-12-28".to_owned(),
        },
        allow_commit(),
    )
    .await
    .unwrap();
    let px_row = owner
        .query_one(
            "SELECT source, ccy, round(extract(epoch FROM fetched_at) * 1000)::bigint
             FROM wealth.valuation
             WHERE subject = 'px:QQQ' AND day = DATE '2026-12-28' AND source = 'manual'",
            &[],
        )
        .await
        .unwrap();
    assert_eq!(px_row.get::<_, &str>(0), "manual");
    assert_eq!(px_row.get::<_, &str>(1).trim(), "USD");
    assert_eq!(px_row.get::<_, i64>(2), T_MS);

    // 3. Block error & timeout isolation (Finding 8 / Fable 6):
    //    3a. Single-block timeout: lock activity.event ACCESS EXCLUSIVE from a second owner tx ->
    //        shipped times out (BlockError::Timeout) while assets, work, personal, pace, attention, review succeed!
    let mut lock_cli = db.connect_owner().await;
    let lock_tx = lock_cli.transaction().await.unwrap();
    lock_tx
        .batch_execute("LOCK TABLE activity.event IN ACCESS EXCLUSIVE MODE")
        .await
        .unwrap();
    let today_to = idb.get_today(T_MS).await.unwrap();
    lock_tx.rollback().await.unwrap();
    assert_eq!(
        today_to.envelope.errors.get("shipped"),
        Some(&penatia_insights::types::BlockError::Timeout)
    );
    assert!(today_to.shipped.is_none());
    assert!(today_to.work.is_some());
    assert!(today_to.personal.is_some());
    assert!(today_to.assets.is_some());
    assert!(today_to.pace.is_some());
    assert!(today_to.attention.is_some());

    //    3b. Ledger failure: revoke SELECT on ledger.transaction from insights_web ->
    //        Today nulls personal/review/pace/attention with errors, does NOT synthesize dbs_csv not_configured;
    //        Sources cannot read its required catalogue entry dbs_csv, so the read fails.
    owner
        .batch_execute("SET ROLE penatia_insights_owner; REVOKE SELECT ON ledger.transaction FROM insights_web; RESET ROLE;")
        .await
        .unwrap();
    let today_led_fail = idb.get_today(T_MS).await.unwrap();
    assert!(today_led_fail.personal.is_none());
    assert!(today_led_fail.review.is_none());
    assert!(today_led_fail.pace.is_none());
    assert!(today_led_fail.attention.is_none());
    assert_eq!(
        today_led_fail.envelope.errors.get("personal"),
        Some(&penatia_insights::types::BlockError::Unavailable)
    );
    assert_eq!(
        today_led_fail.envelope.errors.get("review"),
        Some(&penatia_insights::types::BlockError::Unavailable)
    );
    assert_eq!(
        today_led_fail.envelope.errors.get("pace"),
        Some(&penatia_insights::types::BlockError::Unavailable)
    );
    assert_eq!(
        today_led_fail.envelope.errors.get("attention"),
        Some(&penatia_insights::types::BlockError::Unavailable)
    );
    assert!(
        !today_led_fail
            .envelope
            .sources
            .iter()
            .any(|s| s.id == "dbs_csv"),
        "failed ledger must NOT synthesize dbs_csv as not_configured"
    );
    assert!(today_led_fail.work.is_some());
    assert!(today_led_fail.assets.is_some());
    assert!(today_led_fail.shipped.is_some());

    let src_led_fail = idb.get_sources(T_MS).await.unwrap_err();
    assert!(matches!(src_led_fail, InsightsError::Unavailable(_)));

    // Restore ledger.transaction SELECT, then revoke wealth.snapshot SELECT to test wealth failure
    owner
        .batch_execute(
            "SET ROLE penatia_insights_owner;
             GRANT SELECT ON ledger.transaction TO insights_web;
             REVOKE SELECT ON wealth.snapshot FROM insights_web;
             RESET ROLE;",
        )
        .await
        .unwrap();
    let today_w_fail = idb.get_today(T_MS).await.unwrap();
    assert!(today_w_fail.assets.is_none());
    assert!(today_w_fail.attention.is_none());
    assert_eq!(
        today_w_fail.envelope.errors.get("assets"),
        Some(&penatia_insights::types::BlockError::Unavailable)
    );
    assert_eq!(
        today_w_fail.envelope.errors.get("attention"),
        Some(&penatia_insights::types::BlockError::Unavailable)
    );
    assert!(today_w_fail.work.is_some());
    assert!(today_w_fail.personal.is_some());
    assert!(today_w_fail.pace.is_some());
    assert!(today_w_fail.shipped.is_some());
    assert!(today_w_fail.review.is_some());

    // /sources must return 503 (Unavailable) when wealth fails (Fable 6)
    let src_w_fail = idb.get_sources(T_MS).await.unwrap_err();
    assert!(matches!(src_w_fail, InsightsError::Unavailable(_)));

    drop(owner);
    drop(idb);
    lock.release().await;
    db.drop_db().await;
}

// ============================================================================
// 11. Review Round 2: duplicate reconciliation at window edges, cross-flow
//     resolution, rule attribution, and ineligible wealth setters
// ============================================================================

static CLIENT_SEQ: AtomicU64 = AtomicU64::new(1);

/// Short-hand ledger operations on account `dbs-savings`.
struct Ledger<'a> {
    idb: &'a InsightsDb,
}

impl Ledger<'_> {
    async fn manual(&self, merchant: &str, amount: &str, day: &str) -> TransactionMutationResponse {
        self.manual_as(merchant, amount, day, TxFlow::Spend, Some("Dining"), "")
            .await
    }

    async fn manual_at(
        &self,
        now_ms: i64,
        merchant: &str,
        amount: &str,
        day: &str,
    ) -> TransactionMutationResponse {
        self.create(
            now_ms,
            merchant,
            amount,
            day,
            TxFlow::Spend,
            Some("Dining"),
            "",
        )
        .await
    }

    async fn manual_as(
        &self,
        merchant: &str,
        amount: &str,
        day: &str,
        flow: TxFlow,
        category: Option<&str>,
        note: &str,
    ) -> TransactionMutationResponse {
        self.create(T_MS, merchant, amount, day, flow, category, note)
            .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn create(
        &self,
        now_ms: i64,
        merchant: &str,
        amount: &str,
        day: &str,
        flow: TxFlow,
        category: Option<&str>,
        note: &str,
    ) -> TransactionMutationResponse {
        let seq = CLIENT_SEQ.fetch_add(1, Ordering::Relaxed);
        self.idb
            .create_transaction(
                now_ms,
                CreateTransactionRequest {
                    client_id: format!("22222222-0000-4000-8000-{seq:012}"),
                    merchant: merchant.to_owned(),
                    amount: amount.to_owned(),
                    day: day.to_owned(),
                    flow,
                    category: category.map(str::to_owned),
                    note: note.to_owned(),
                    account: Some("dbs-savings".to_owned()),
                },
                allow_commit(),
            )
            .await
            .unwrap()
            .1
    }

    /// Preview and confirm debits `(day, merchant, amount)`. Returns the preview.
    async fn import(&self, rows: &[(&str, &str, &str)]) -> ImportPreview {
        let mut csv = String::from(
            "Transaction Date,Reference,Debit Amount,Credit Amount,Transaction Ref1,Transaction Ref2,Transaction Ref3\n",
        );
        for (day, merchant, amount) in rows {
            csv.push_str(&format!("{day},POS,{amount},,{merchant},,\n"));
        }
        let name = format!("r2-{}.csv", CLIENT_SEQ.fetch_add(1, Ordering::Relaxed));
        let preview = self
            .idb
            .preview_import(
                T_MS,
                ImportPreviewParams {
                    account: "dbs-savings".to_owned(),
                    name: name.clone(),
                    period: None,
                },
                csv.clone().into_bytes(),
            )
            .await
            .unwrap();
        self.idb
            .commit_import(
                T_MS,
                ImportCommitParams {
                    account: "dbs-savings".to_owned(),
                    name,
                    period: None,
                    sha256: preview.sha256.clone(),
                    preview: preview.preview.clone(),
                },
                csv.into_bytes(),
                allow_commit(),
            )
            .await
            .unwrap();
        preview
    }

    async fn patch(&self, tx: &Tx, req: PatchTransactionRequest) -> Tx {
        self.idb
            .patch_transaction(T_MS, tx.id.parse().unwrap(), req, allow_commit())
            .await
            .unwrap()
            .tx
    }

    async fn december(&self) -> PersonalResponse {
        self.idb
            .get_spending_personal(T_MS, Some(Month::parse("2026-12").unwrap()))
            .await
            .unwrap()
    }

    async fn row(&self, id: &str) -> Tx {
        let found = self.december().await.transactions;
        found.into_iter().find(|t| t.id == id).unwrap()
    }

    async fn bank_id(&self, merchant: &str, day: &str) -> String {
        self.bank_id_at(T_MS, merchant, day).await
    }

    async fn bank_id_at(&self, now_ms: i64, merchant: &str, day: &str) -> String {
        let day = Day::parse(day).unwrap();
        let december = Some(Month::parse("2026-12").unwrap());
        let view = self.idb.get_spending_personal(now_ms, december).await;
        view.unwrap()
            .transactions
            .into_iter()
            .find(|t| t.merchant == merchant && t.day == day && !t.provisional)
            .unwrap()
            .id
    }

    /// Every pending pair as `(manual id, bank id)`; panics if a bank row is used twice.
    async fn pairs(&self) -> Vec<(String, String)> {
        let mut pairs: Vec<(String, String)> = self
            .december()
            .await
            .transactions
            .into_iter()
            .filter_map(|t| t.duplicate_of.map(|bank| (t.id, bank)))
            .collect();
        pairs.sort();
        let banks: std::collections::HashSet<&String> = pairs.iter().map(|(_, b)| b).collect();
        assert_eq!(
            banks.len(),
            pairs.len(),
            "a bank row is used twice: {pairs:?}"
        );
        pairs
    }
}

fn no_patch(version: i32) -> PatchTransactionRequest {
    PatchTransactionRequest {
        expected_version: version,
        flow: None,
        category: PatchField::Missing,
        note: None,
        merchant: None,
        amount: None,
        day: None,
    }
}

#[tokio::test]
async fn review_round2_duplicate_pairs_survive_unrelated_writes() {
    let Some(base_url) = std::env::var("PENATIA_TEST_DATABASE_URL")
        .ok()
        .filter(|v| !v.is_empty())
    else {
        eprintln!("skipped: PENATIA_TEST_DATABASE_URL is not set");
        return;
    };
    let lock = RoleLock::acquire(&base_url).await;
    let db = TestDb::create("r2_dup").await.unwrap();
    let (_store, _) = db.connect_store().await;
    db.load_base().await;
    let idb = db.connect_insights().await;
    let ledger = Ledger { idb: &idb };

    // The seeded pair (24 and 25 December) survives an entry six days before it.
    let seeded = ledger.december().await;
    ledger.manual("Six Days Before", "2.00", "2026-12-18").await;
    let after = ledger.december().await;
    let row = after.transactions.iter().find(|t| t.id == "116").unwrap();
    assert_eq!(row.duplicate_of.as_deref(), Some("117"));
    assert_eq!(row.version, 1);
    assert_eq!(
        after.summary.spent.unwrap().cents() - seeded.summary.spent.unwrap().cents(),
        200
    );

    // An unrelated write on the 13th looks back as far as the 7th, and one on the
    // 1st looks forward as far as the 7th. Each case puts one row of a pair on the
    // 7th and its partner just outside.
    //   split:   the pair's manual row is on the edge and its bank row is beyond it.
    //   waiting: the pair's bank row is on the edge, its manual row is beyond it, and
    //            a second matching manual row waits inside.
    for (case, unrelated_day, beyond, inside) in [
        ("later", "2026-12-13", "2026-12-06", "2026-12-08"),
        ("earlier", "2026-12-01", "2026-12-08", "2026-12-06"),
    ] {
        let csv_day = |d: &str| format!("{} Dec 2026", &d[8..]);
        let edge = "2026-12-07";

        let split = format!("Split {case}");
        ledger.import(&[(&csv_day(beyond), &split, "15.00")]).await;
        let split_manual = ledger.manual(&split, "15.00", edge).await.tx;

        let waiting = format!("Waiting {case}");
        ledger.import(&[(&csv_day(edge), &waiting, "16.00")]).await;
        let holder = ledger.manual(&waiting, "16.00", beyond).await.tx;
        let waiter = ledger.manual(&waiting, "16.00", inside).await.tx;
        assert!(split_manual.duplicate_of.is_some());
        assert!(holder.duplicate_of.is_some());
        assert_eq!(waiter.duplicate_of, None, "the only bank row is taken");

        let pairs = ledger.pairs().await;
        let versions = |rows: &PersonalResponse| -> Vec<(String, i32)> {
            [&split_manual, &holder, &waiter]
                .iter()
                .map(|m| {
                    let row = rows.transactions.iter().find(|t| t.id == m.id).unwrap();
                    (row.id.clone(), row.version)
                })
                .collect()
        };
        let before = ledger.december().await;

        // Create, preview + confirm, and edit, all of an unrelated purchase.
        let other = ledger.manual("Unrelated Shop", "3.00", unrelated_day).await;
        assert_eq!(ledger.pairs().await, pairs, "{case}: create changed a pair");
        let preview = ledger
            .import(&[(&csv_day(unrelated_day), "Unrelated Bank Shop", "4.00")])
            .await;
        assert_eq!(preview.items[0].result, ImportItemResult::New);
        assert_eq!(ledger.pairs().await, pairs, "{case}: import changed a pair");
        ledger
            .patch(
                &other.tx,
                PatchTransactionRequest {
                    amount: Some("5.00".to_owned()),
                    ..no_patch(other.tx.version)
                },
            )
            .await;
        assert_eq!(ledger.pairs().await, pairs, "{case}: edit changed a pair");

        let after = ledger.december().await;
        assert_eq!(versions(&after), versions(&before), "{case}");
        assert_eq!(
            after.summary.spent.unwrap().cents() - before.summary.spent.unwrap().cents(),
            400 + 500,
            "{case}: only the two unrelated purchases may change the total"
        );

        // A bank row that does match the waiting row is previewed and stored as its pair.
        let preview = ledger
            .import(&[(&csv_day(inside), &waiting, "16.00")])
            .await;
        assert_eq!(preview.items[0].result, ImportItemResult::NewManualMatch);
        assert_eq!(preview.items[0].manual_match.as_ref(), Some(&waiter.id));
        let new_bank = ledger.bank_id(&waiting, inside).await;
        assert_eq!(ledger.row(&waiter.id).await.duplicate_of, Some(new_bank));
        assert_eq!(ledger.row(&holder.id).await.version, holder.version);
    }

    // An edit far away releases the old bank row to the row that was waiting for it,
    // without touching the days in between.
    ledger.import(&[("02 Dec 2026", "Mover", "21.00")]).await;
    let bank = ledger.bank_id("Mover", "2026-12-02").await;
    let mover = ledger.manual("Mover", "21.00", "2026-12-02").await.tx;
    let next = ledger.manual("Mover", "21.00", "2026-12-04").await.tx;
    assert_eq!(mover.duplicate_of.as_ref(), Some(&bank));
    assert_eq!(next.duplicate_of, None);
    let moved = ledger
        .patch(
            &mover,
            PatchTransactionRequest {
                day: Some("2026-12-27".to_owned()),
                ..no_patch(mover.version)
            },
        )
        .await;
    assert_eq!(moved.duplicate_of, None);
    assert_eq!(moved.version, mover.version + 1);
    let next_now = ledger.row(&next.id).await;
    assert_eq!(next_now.duplicate_of.as_ref(), Some(&bank));
    assert_eq!(next_now.version, next.version + 1);
    // The version the owner saw before that pairing is refused.
    let stale = idb
        .patch_transaction(
            T_MS,
            next.id.parse().unwrap(),
            no_patch(next.version),
            allow_commit(),
        )
        .await
        .unwrap_err();
    assert!(matches!(stale, InsightsError::Conflict(_)));

    // A bank row the owner merged with one purchase is not offered to another.
    idb.resolve_duplicate(
        T_MS,
        next.id.parse().unwrap(),
        ResolveDuplicateRequest {
            resolution: DuplicateResolution::Same,
            expected_version: next_now.version,
            original_expected_version: ledger.row(&bank).await.version,
        },
        allow_commit(),
    )
    .await
    .unwrap();
    let another = ledger.manual("Mover", "21.00", "2026-12-02").await;
    assert!(!another.possible_duplicate);

    // The database itself refuses a second claim on one bank row.
    let owner = db.connect_owner().await;
    let claimed = ledger.pairs().await[0].1.parse::<i64>().unwrap();
    let twice = owner
        .execute(
            "UPDATE ledger.transaction SET duplicate_of = $1 WHERE id = $2",
            &[&claimed, &another.tx.id.parse::<i64>().unwrap()],
        )
        .await
        .unwrap_err();
    assert_eq!(twice.code().unwrap().code(), "23505");

    drop((owner, idb));
    lock.release().await;
    db.drop_db().await;
}

#[tokio::test]
async fn review_round2_cross_flow_resolution_and_rule_attribution() {
    let Some(base_url) = std::env::var("PENATIA_TEST_DATABASE_URL")
        .ok()
        .filter(|v| !v.is_empty())
    else {
        eprintln!("skipped: PENATIA_TEST_DATABASE_URL is not set");
        return;
    };
    let lock = RoleLock::acquire(&base_url).await;
    let db = TestDb::create("r2_flow").await.unwrap();
    let (_store, _) = db.connect_store().await;
    db.load_base().await;
    let idb = db.connect_insights().await;
    let ledger = Ledger { idb: &idb };

    // A purchase categorised by hand turns out to be a bank transfer or work charge.
    // "Same" keeps the bank row's flow, so nothing is spent and no category is stored.
    for (n, (merchant, flow, manual_first)) in [
        ("Card Repayment", TxFlow::Transfer, true),
        ("Card Repayment", TxFlow::Transfer, false),
        ("Anthropic", TxFlow::Work, true),
        ("Anthropic", TxFlow::Work, false),
    ]
    .into_iter()
    .enumerate()
    {
        let amount = format!("{}.25", 71 + n);
        let spent = ledger.december().await.summary.spent.unwrap();
        let bank_row = [("11 Dec 2026", merchant, amount.as_str())];
        let make_manual = || {
            ledger.manual_as(
                merchant,
                &amount,
                "2026-12-10",
                TxFlow::Spend,
                Some("Dining"),
                "typed by hand",
            )
        };
        let manual_id = if manual_first {
            let id = make_manual().await.tx.id;
            ledger.import(&bank_row).await;
            id
        } else {
            ledger.import(&bank_row).await;
            make_manual().await.tx.id
        };
        let manual = ledger.row(&manual_id).await;
        let bank = ledger.row(manual.duplicate_of.as_ref().unwrap()).await;
        assert_eq!(bank.flow, flow);
        assert_eq!(ledger.december().await.summary.spent, Some(spent));

        let kept = idb
            .resolve_duplicate(
                T_MS,
                manual_id.parse().unwrap(),
                ResolveDuplicateRequest {
                    resolution: DuplicateResolution::Same,
                    expected_version: manual.version,
                    original_expected_version: bank.version,
                },
                allow_commit(),
            )
            .await
            .unwrap()
            .kept;
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].id, bank.id);
        assert_eq!(kept[0].flow, flow);
        assert_eq!(kept[0].category, None);
        assert_eq!(kept[0].note, "typed by hand");
        assert_eq!(kept[0].category_source, bank.category_source);
        let after = ledger.december().await;
        assert_eq!(after.summary.spent, Some(spent));
        assert!(after.transactions.iter().all(|t| t.id != manual_id));
    }

    // A note does not change who decided the flow or the category; overriding the flow does.
    let csv = concat!(
        "Transaction Date,Reference,Debit Amount,Credit Amount,Transaction Ref1,Transaction Ref2,Transaction Ref3\n",
        "09 Dec 2026,ICT,,901.00,Salary,,\n",
        "09 Dec 2026,ICT,902.00,,Card Repayment,,\n",
        "09 Dec 2026,POS,903.00,,Anthropic,,\n",
        // This one's category comes from a rule, not its flow.
        "09 Dec 2026,POS,904.00,,GRAB,,\n",
    );
    let params = ImportPreviewParams {
        account: "dbs-savings".to_owned(),
        name: "rules.csv".to_owned(),
        period: None,
    };
    let preview = idb
        .preview_import(T_MS, params, csv.as_bytes().to_vec())
        .await
        .unwrap();
    idb.commit_import(
        T_MS,
        ImportCommitParams {
            account: "dbs-savings".to_owned(),
            name: "rules.csv".to_owned(),
            period: None,
            sha256: preview.sha256,
            preview: preview.preview,
        },
        csv.as_bytes().to_vec(),
        allow_commit(),
    )
    .await
    .unwrap();
    for (merchant, override_flow, override_category) in [
        ("Salary", TxFlow::Refund, None),
        ("Card Repayment", TxFlow::Spend, Some("Shopping")),
        ("Anthropic", TxFlow::Spend, None),
        ("GRAB", TxFlow::Transfer, None),
    ] {
        let id = ledger.bank_id(merchant, "2026-12-09").await;
        let before = ledger.row(&id).await;
        assert!(before.category_source.is_some(), "{merchant} has no rule");
        let noted = ledger
            .patch(
                &before,
                PatchTransactionRequest {
                    note: Some("checked".to_owned()),
                    ..no_patch(before.version)
                },
            )
            .await;
        assert_eq!(noted.note, "checked");
        assert_eq!(noted.flow, before.flow);
        assert_eq!(noted.category, before.category);
        assert_eq!(before.category.is_some(), merchant == "GRAB");
        assert_eq!(
            noted.category_source, before.category_source,
            "{merchant}: note edit lost the rule"
        );
        assert_eq!(ledger.row(&id).await, noted);

        let overridden = ledger
            .patch(
                &noted,
                PatchTransactionRequest {
                    flow: Some(override_flow),
                    category: override_category.map_or(PatchField::Missing, |c: &str| {
                        PatchField::Value(c.to_owned())
                    }),
                    ..no_patch(noted.version)
                },
            )
            .await;
        assert_eq!(overridden.flow, override_flow);
        assert_eq!(
            overridden.category_source,
            override_category.map(|_| CategorySource::Manual),
            "{merchant}: the rule did not decide this"
        );
        assert_eq!(overridden.category.as_deref(), override_category);
        assert_eq!(ledger.row(&id).await, overridden);
    }

    drop(idb);
    lock.release().await;
    db.drop_db().await;
}

#[tokio::test]
async fn review_round2_ineligible_wealth_setters_are_not_found() {
    let Some(base_url) = std::env::var("PENATIA_TEST_DATABASE_URL")
        .ok()
        .filter(|v| !v.is_empty())
    else {
        eprintln!("skipped: PENATIA_TEST_DATABASE_URL is not set");
        return;
    };
    let lock = RoleLock::acquire(&base_url).await;
    let db = TestDb::create("r2_set").await.unwrap();
    let (_store, _) = db.connect_store().await;
    db.load_base().await;
    let idb = db.connect_insights().await;
    let owner = db.connect_owner().await;
    owner
        .batch_execute(
            "INSERT INTO wealth.holding (id, account_id, name, class, ccy, liquid, kind, symbol, price_source, sort, opened_on, closed_on)
             VALUES ('m_closed', 'brokerage', 'C', 'equities', 'USD', true, 'market', 'MC', 'manual', 40, DATE '2025-12-23', DATE '2026-12-01'),
                    ('m_today',  'brokerage', 'T', 'equities', 'USD', true, 'market', 'MT', 'manual', 41, DATE '2025-12-23', DATE '2026-12-28'),
                    ('m_future', 'brokerage', 'F', 'equities', 'USD', true, 'market', 'MF', 'manual', 42, DATE '2026-12-29', NULL),
                    ('m_none',   'brokerage', 'N', 'equities', 'USD', true, 'market', 'MN', 'manual', 43, DATE '2025-12-23', NULL),
                    ('m_zero',   'brokerage', 'Z', 'equities', 'USD', true, 'market', 'MZ', 'manual', 44, DATE '2025-12-23', NULL),
                    ('m_late',   'brokerage', 'L', 'equities', 'USD', true, 'market', 'ML', 'manual', 45, DATE '2025-12-23', NULL),
                    ('b_closed', 'dbs-savings', 'C', 'cash', 'SGD', true, 'manual', NULL, NULL, 46, DATE '2025-12-23', DATE '2026-12-01'),
                    ('b_today',  'dbs-savings', 'T', 'cash', 'SGD', true, 'manual', NULL, NULL, 47, DATE '2025-12-23', DATE '2026-12-28'),
                    ('b_future', 'dbs-savings', 'F', 'cash', 'SGD', true, 'manual', NULL, NULL, 48, DATE '2026-12-29', NULL);
             INSERT INTO wealth.position (holding_id, as_of, quantity)
             VALUES ('m_closed', DATE '2025-12-23', 5), ('m_today', DATE '2025-12-23', 5),
                    ('m_zero', DATE '2025-12-23', 5), ('m_zero', DATE '2026-12-20', 0),
                    ('m_late', DATE '2026-12-20', 5);",
        )
        .await
        .unwrap();
    let valuations = || async {
        owner
            .query_one(
                "SELECT count(*), md5(string_agg(v::text, '|' ORDER BY v::text)) FROM wealth.valuation v",
                &[],
            )
            .await
            .map(|r| (r.get::<_, i64>(0), r.get::<_, String>(1)))
            .unwrap()
    };
    let before = valuations().await;

    // An ineligible holding is not found even when the value is bad as well.
    for (id, day) in [
        ("unknown", "2026-12-28"),
        ("cpf", "2026-12-28"),
        ("m_closed", "2026-11-15"),
        ("m_today", "2026-12-27"),
        ("m_future", "2026-12-28"),
        ("m_none", "2026-12-28"),
        ("m_zero", "2026-12-28"),
        ("m_late", "2026-12-19"),
    ] {
        for price in ["50.00", "0"] {
            if (id, price) == ("m_late", "0") {
                continue; // Held today, so its bad price is the first problem.
            }
            let err = idb
                .set_manual_price(
                    T_MS,
                    PostManualPriceRequest {
                        holding_id: id.to_owned(),
                        price: price.to_owned(),
                        day: day.to_owned(),
                    },
                    allow_commit(),
                )
                .await
                .unwrap_err();
            assert!(
                matches!(err, InsightsError::NotFound(_)),
                "price {id} {price}: {err:?}"
            );
        }
    }
    for id in ["unknown", "qqq", "b_closed", "b_today", "b_future"] {
        for amount in ["50.00", "-1.00"] {
            let err = idb
                .set_manual_balance(
                    T_MS,
                    PostManualBalanceRequest {
                        holding_id: id.to_owned(),
                        amount: amount.to_owned(),
                        day: "2026-11-15".to_owned(),
                    },
                    allow_commit(),
                )
                .await
                .unwrap_err();
            assert!(
                matches!(err, InsightsError::NotFound(_)),
                "balance {id} {amount}: {err:?}"
            );
        }
    }
    // On an eligible holding the same mistakes are invalid input.
    for (value, day, want) in [
        ("0", "2026-12-28", "price"),
        ("1.123456789", "2026-12-28", "price"),
        ("50.00", "2026-12-29", "day"),
        ("50.00", "2025-12-22", "day"),
    ] {
        let err = idb
            .set_manual_price(
                T_MS,
                PostManualPriceRequest {
                    holding_id: "qqq".to_owned(),
                    price: value.to_owned(),
                    day: day.to_owned(),
                },
                allow_commit(),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(&err, InsightsError::Invalid { field: Some(f), .. } if f == want),
            "{value} {day}: {err:?}"
        );
    }
    for (value, day, want) in [
        ("-1.00", "2026-12-28", "amount"),
        ("1.001", "2026-12-28", "amount"),
        ("50.00", "2026-12-29", "day"),
    ] {
        let err = idb
            .set_manual_balance(
                T_MS,
                PostManualBalanceRequest {
                    holding_id: "sgd".to_owned(),
                    amount: value.to_owned(),
                    day: day.to_owned(),
                },
                allow_commit(),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(&err, InsightsError::Invalid { field: Some(f), .. } if f == want),
            "{value} {day}: {err:?}"
        );
    }
    assert_eq!(
        valuations().await,
        before,
        "a refused request stored something"
    );

    drop(idb);
    drop(owner);
    lock.release().await;
    db.drop_db().await;
}

#[tokio::test]
async fn review_round2_reads_compare_instants_and_ignore_later_records() {
    let Some(base_url) = std::env::var("PENATIA_TEST_DATABASE_URL")
        .ok()
        .filter(|v| !v.is_empty())
    else {
        eprintln!("skipped: PENATIA_TEST_DATABASE_URL is not set");
        return;
    };
    let lock = RoleLock::acquire(&base_url).await;
    let db = TestDb::create("r2_asof").await.unwrap();
    let (_store, _) = db.connect_store().await;
    db.load_base().await;
    let idb = db.connect_insights().await;
    let owner = db.connect_owner().await;

    // Merges count by their instant, however it is written, for a pull request
    // opened long before. December and the 7-day range start at midnight UTC.
    let merged = |act: &penatia_insights::types::ActivityResponse| {
        let prs = act.pull_requests.clone().unwrap();
        (
            prs.merged_in_range.unwrap(),
            prs.merged_opened_earlier.unwrap(),
        )
    };
    let denominator = || async {
        let work = idb.get_spending_work(T_MS, "mtd", true).await.unwrap();
        work.month.cost_per_merged_pr.merged_prs.unwrap()
    };
    let activity = || async { idb.get_activity(T_MS, "7d", None).await.unwrap() };
    let (act_base, work_base) = (merged(&activity().await), denominator().await);
    let (mut in_range, mut in_month) = (0, 0);
    for (n, (merged_at, ranged, monthly)) in [
        ("2026-12-01T00:00:00.500Z", 0, 1),
        ("2026-11-30T20:00:00-05:00", 0, 1),
        ("2026-12-01T05:00:00+08:00", 0, 0),
        ("2026-11-30T23:59:59.999Z", 0, 0),
        ("2026-12-22T00:00:00.500Z", 1, 1),
        ("2026-12-21T22:00:00-05:00", 1, 1),
        ("2026-12-22T05:00:00+08:00", 0, 1),
        // GitHub's clock may run ahead of the collector's: only the time the pull
        // request occurred is compared with the time it was fetched.
        ("2026-12-28T01:06:00Z", 1, 1),
        // At the instant of the report, and after it on the same day.
        ("2026-12-28T01:12:00Z", 1, 1),
        ("2026-12-27T20:12:00-05:00", 1, 1),
        ("2026-12-28T01:12:00.000500Z", 0, 0),
        ("2026-12-28T09:12:00.000500+08:00", 0, 0),
        ("2026-12-28T01:12:00.001Z", 0, 0),
        ("2026-12-28T01:13:00Z", 0, 0),
        ("2026-12-28T09:30:00+08:00", 0, 0),
        // A merge on a later day belongs to that day's report.
        ("2026-12-29T00:00:10Z", 0, 0),
    ]
    .into_iter()
    .enumerate()
    {
        let number = 9_000 + n;
        owner
            .batch_execute(&format!(
                "INSERT INTO activity.event (source, external_id, kind, entity, occurred_at, title, url, attrs, fetched_at)
                 VALUES ('github', 'pr:R{number}', 'pull_request', 'fixture/penatia', TIMESTAMPTZ '2026-10-01T00:00:00Z',
                         'Old PR', 'https://github.com/fixture/penatia/pull/{number}',
                         '{{\"number\":{number},\"state\":\"merged\",\"reviewed\":true,\"closed_at\":null,\"opened_at\":\"2026-10-01T00:00:00Z\",\"merged_at\":\"{merged_at}\"}}'::jsonb,
                         TIMESTAMPTZ '2026-12-28T01:05:00Z')"
            ))
            .await
            .unwrap();
        in_range += ranged;
        in_month += monthly;
        assert_eq!(
            merged(&activity().await),
            (act_base.0 + in_range, act_base.1 + in_range),
            "activity after a merge at {merged_at}"
        );
        assert_eq!(
            denominator().await,
            work_base + in_month,
            "work after a merge at {merged_at}"
        );
    }

    // Wealth at T uses only what was recorded by T, in totals and quotes alike.
    let wealth = |at: i64| {
        let idb = &idb;
        async move {
            let mut all = Vec::new();
            for (range, ccy, scope) in [
                ("12m", WealthCcy::Sgd, WealthScope::All),
                ("30d", WealthCcy::Usd, WealthScope::Liquid),
            ] {
                let got = idb.get_wealth(at, range, ccy, scope).await.unwrap();
                all.push(serde_json::to_value(got).unwrap());
            }
            all
        }
    };
    let later_ms = T_MS + 6 * 3_600_000;
    let before = wealth(T_MS).await;
    // A late record for something not held forces every day to be computed from
    // its inputs, which must agree with the stored snapshots.
    owner
        .batch_execute(
            "INSERT INTO wealth.valuation (subject, ccy, day, source, value, fetched_at)
             VALUES ('px:NOTHELD', 'USD', DATE '2025-12-23', 'yahoo', 1.00, TIMESTAMPTZ '2026-12-28T05:00:00Z')",
        )
        .await
        .unwrap();
    assert_eq!(
        wealth(T_MS).await,
        before,
        "computed days differ from stored days"
    );
    for (what, sql) in [
        ("price", "INSERT INTO wealth.valuation (subject, ccy, day, source, value, fetched_at)
                   VALUES ('px:QQQ', 'USD', DATE '2026-12-28', 'manual', 9999.00, TIMESTAMPTZ '2026-12-28T05:00:00Z')"),
        ("balance", "INSERT INTO wealth.valuation (subject, ccy, day, source, value, fetched_at)
                     VALUES ('bal:sgd', 'SGD', DATE '2026-12-28', 'manual', 1.00, TIMESTAMPTZ '2026-12-28T05:00:00Z')"),
        ("rate", "INSERT INTO activity.observation (source, metric, entity, day, value, unit, estimated, fetched_at)
                  VALUES ('fx', 'rate', 'USD/SGD', DATE '2026-12-28', 2.00, 'SGD', false, TIMESTAMPTZ '2026-12-28T05:00:00Z')"),
    ] {
        let earlier_view = wealth(later_ms).await;
        owner
            .batch_execute(&format!(
                "BEGIN; {sql}; SELECT wealth.rebuild_snapshots(DATE '2026-12-28', DATE '2026-12-28'); COMMIT;"
            ))
            .await
            .unwrap();
        assert_eq!(wealth(T_MS).await, before, "a later {what} changed the past");
        assert_ne!(
            wealth(later_ms).await,
            earlier_view,
            "the later {what} must count once it is recorded"
        );
    }

    // Import batches and subscription decisions recorded after T.
    let december = Some(Month::parse("2026-12").unwrap());
    let personal = |at: i64| {
        let idb = &idb;
        async move {
            let view = idb.get_spending_personal(at, december).await.unwrap();
            serde_json::to_value(view).unwrap()
        }
    };
    let (seen, sources) = (
        personal(T_MS).await,
        serde_json::to_value(idb.get_sources(T_MS).await.unwrap()).unwrap(),
    );
    owner
        .batch_execute(
            "INSERT INTO ledger.import_batch
                 (account, file_sha256, parser, file_name, period_from, period_to, rows_from, rows_to,
                  rows_new, rows_duplicate, rows_rejected, imported_at)
             VALUES ('dbs-savings', decode(repeat('ab', 32), 'hex'), 'dbs', 'later.csv',
                     DATE '2026-12-01', DATE '2026-12-28', DATE '2026-12-01', DATE '2026-12-28', 0, 1, 0,
                     TIMESTAMPTZ '2026-12-28T05:00:00Z');
             INSERT INTO ledger.subscription_decision (merchant_key, decision, decided_at)
             VALUES ('NETFLIX', 'dismissed', TIMESTAMPTZ '2026-12-28T05:00:00Z');",
        )
        .await
        .unwrap();
    assert_eq!(personal(T_MS).await, seen);
    assert_eq!(
        serde_json::to_value(idb.get_sources(T_MS).await.unwrap()).unwrap(),
        sources
    );
    let later = idb.get_spending_personal(later_ms, december).await.unwrap();
    assert!(
        later
            .subscriptions
            .items
            .iter()
            .all(|i| i.merchant_key != "NETFLIX")
    );

    drop((owner, idb));
    lock.release().await;
    db.drop_db().await;
}

#[tokio::test]
async fn review_round2_today_allowance_covers_a_block_and_sources_keep_the_ledger() {
    let Some(base_url) = std::env::var("PENATIA_TEST_DATABASE_URL")
        .ok()
        .filter(|v| !v.is_empty())
    else {
        eprintln!("skipped: PENATIA_TEST_DATABASE_URL is not set");
        return;
    };
    let lock = RoleLock::acquire(&base_url).await;
    let db = TestDb::create("r2_blk").await.unwrap();
    let (_store, _) = db.connect_store().await;
    db.load_base().await;
    let idb = db.connect_insights().await;
    let owner = db.connect_owner().await;

    // Two waits of 0.8 s each stay below any one statement's limit, but not below
    // the allowance of the block that runs both.
    let mut repo_cli = db.connect_owner().await;
    let mut event_cli = db.connect_owner().await;
    let repo_tx = repo_cli.transaction().await.unwrap();
    repo_tx
        .batch_execute("LOCK TABLE activity.repo IN ACCESS EXCLUSIVE MODE")
        .await
        .unwrap();
    let event_tx = event_cli.transaction().await.unwrap();
    event_tx
        .batch_execute("LOCK TABLE activity.event IN ACCESS EXCLUSIVE MODE")
        .await
        .unwrap();
    let release = async {
        loop {
            let waiting: bool = owner
                .query_one(
                    "SELECT EXISTS (SELECT 1 FROM pg_locks
                     WHERE NOT granted AND relation = 'activity.repo'::regclass)",
                    &[],
                )
                .await
                .unwrap()
                .get(0);
            if waiting {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        tokio::time::sleep(std::time::Duration::from_millis(800)).await;
        repo_tx.rollback().await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(800)).await;
        event_tx.rollback().await.unwrap();
    };
    let (today, ()) = tokio::join!(idb.get_today(T_MS), release);
    let today = today.unwrap();
    assert_eq!(
        today.envelope.errors.get("shipped"),
        Some(&penatia_insights::types::BlockError::Timeout)
    );
    assert!(today.shipped.is_none());
    assert!(today.work.is_some());
    assert!(today.personal.is_some());
    assert!(today.assets.is_some());

    // `/sources` loses only its review counts when just those cannot be read.
    let web = db.connect_role("insights_web", WEB_PASSWORD).await;
    let jit = web.query_one("SHOW jit", &[]).await.unwrap();
    assert_eq!(
        jit.get::<_, &str>(0),
        "off",
        "compiling costs more than a block has"
    );
    drop(web);
    let healthy = idb.get_sources(T_MS).await.unwrap();
    assert!(healthy.review.is_some());
    owner
        .batch_execute(
            "DO $$
             DECLARE cols text;
             BEGIN
               SELECT string_agg(quote_ident(attname), ', ') INTO cols
               FROM pg_attribute
               WHERE attrelid = 'ledger.transaction'::regclass AND attnum > 0
                 AND NOT attisdropped AND attname <> 'category';
               SET LOCAL ROLE penatia_insights_owner;
               REVOKE SELECT ON ledger.transaction FROM insights_web;
               EXECUTE format('GRANT SELECT (%s) ON ledger.transaction TO insights_web', cols);
             END$$;",
        )
        .await
        .unwrap();
    let degraded = idb.get_sources(T_MS).await.unwrap();
    assert_eq!(degraded.review, None);
    assert_eq!(
        degraded.envelope.errors.get("review"),
        Some(&penatia_insights::types::BlockError::Unavailable)
    );
    let ledger_source = |r: &penatia_insights::types::SourcesResponse| {
        let found = r.envelope.sources.iter().find(|s| s.id == "dbs_csv");
        found.cloned().unwrap()
    };
    assert_eq!(ledger_source(&degraded), ledger_source(&healthy));
    assert_eq!(degraded.issues, healthy.issues);
    assert_eq!(degraded.worst, healthy.worst);

    drop((owner, idb));
    lock.release().await;
    db.drop_db().await;
}

#[tokio::test]
async fn review_round2_subscriptions_use_the_whole_history() {
    let Some(base_url) = std::env::var("PENATIA_TEST_DATABASE_URL")
        .ok()
        .filter(|v| !v.is_empty())
    else {
        eprintln!("skipped: PENATIA_TEST_DATABASE_URL is not set");
        return;
    };
    let lock = RoleLock::acquire(&base_url).await;
    let db = TestDb::create("r2_subs").await.unwrap();
    let (_store, _) = db.connect_store().await;
    db.load_base().await;
    let idb = db.connect_insights().await;
    let owner = db.connect_owner().await;

    let charge = |merchant: &str, day: &str, amount: &str, category: &str| {
        let fp = format!("subs-{merchant}-{day}-{amount}");
        format!(
            "INSERT INTO ledger.transaction
                 (account, booked_on, amount, description, merchant, category, category_by, origin, fingerprint, created_at, updated_at)
             VALUES ('dbs-savings', DATE '{day}', {amount}, '{merchant}', '{merchant}', '{category}', 'manual', 'csv', '{fp}',
                     TIMESTAMPTZ '2026-12-27T00:00:00Z', TIMESTAMPTZ '2026-12-27T00:00:00Z');"
        )
    };
    // "AAA Gym" sorts first. Its three charges ended in September, and one spelling
    // differs. "Old News" had two consecutive months, then three charges in October.
    let mut sql = String::new();
    for (merchant, day, amount, category) in [
        ("AAA Gym", "2026-07-05", "-30.00", "Health"),
        ("aaa  gym", "2026-08-06", "-31.00", "Health"),
        ("AAA Gym", "2026-09-05", "-30.00", "Health"),
        ("Old News", "2026-08-02", "-7.00", "Subscriptions"),
        ("Old News", "2026-09-02", "-7.00", "Subscriptions"),
        ("Old News", "2026-10-02", "-7.00", "Subscriptions"),
        ("Old News", "2026-10-03", "-7.50", "Subscriptions"),
        ("Old News", "2026-10-04", "-8.00", "Subscriptions"),
    ] {
        sql.push_str(&charge(merchant, day, amount, category));
    }
    owner.batch_execute(&sql).await.unwrap();

    let month = Month::parse("2026-12").unwrap();
    let block = || async {
        idb.get_spending_personal(T_MS, Some(month))
            .await
            .unwrap()
            .subscriptions
    };
    let decide = |action: SubscriptionAction| {
        idb.put_subscription(
            T_MS,
            "AAA GYM",
            month,
            PutSubscriptionRequest { decision: action },
            allow_commit(),
        )
    };
    let start = block().await;
    let news = start
        .items
        .iter()
        .find(|i| i.merchant_key == "OLD NEWS")
        .unwrap();
    assert_eq!((news.amount, news.delta), (Money(800), Some(Money(50))));
    assert_eq!(news.last_charged, Day::parse("2026-10-04").unwrap());
    let candidate = start.candidate.clone().unwrap();
    assert_eq!(candidate.merchant_key, "AAA GYM");
    assert_eq!(candidate.amount, Money(3000));
    assert_eq!(
        candidate.charges,
        ["2026-07-05", "2026-08-06", "2026-09-05"].map(|d| Day::parse(d).unwrap())
    );

    for (action, listed) in [
        (SubscriptionAction::Confirmed, true),
        (SubscriptionAction::Dismissed, false),
    ] {
        let decided = decide(action).await.unwrap().subscriptions;
        assert_eq!(block().await, decided, "a reload shows the same");
        let item = decided.items.iter().find(|i| i.merchant_key == "AAA GYM");
        assert_eq!(item.is_some(), listed);
        if let Some(item) = item {
            assert_eq!((item.amount, item.delta), (Money(3000), Some(Money(-100))));
        }
        assert_ne!(decided.candidate.unwrap().merchant_key, "AAA GYM");

        let undone = decide(SubscriptionAction::Undo)
            .await
            .unwrap()
            .subscriptions;
        assert_eq!(undone.candidate, start.candidate);
        assert_eq!(undone.items, start.items);
        assert_eq!(block().await, start);
    }

    drop((owner, idb));
    lock.release().await;
    db.drop_db().await;
}

#[tokio::test]
async fn review_round2_holdings_with_positions_stay_market_holdings() {
    let Some(base_url) = std::env::var("PENATIA_TEST_DATABASE_URL")
        .ok()
        .filter(|v| !v.is_empty())
    else {
        eprintln!("skipped: PENATIA_TEST_DATABASE_URL is not set");
        return;
    };
    let lock = RoleLock::acquire(&base_url).await;
    let db = TestDb::create("r2_kind").await.unwrap();
    let (_store, _) = db.connect_store().await;
    db.load_base().await;
    let idb = db.connect_insights().await;
    let owner = db.connect_owner().await;

    let to_manual = "UPDATE wealth.holding SET kind = 'manual', symbol = NULL, price_source = NULL WHERE id = $1";
    let add_position = "INSERT INTO wealth.position (holding_id, as_of, quantity) VALUES ($1, DATE '2026-12-20', 1)";
    const STAYS: &str = "a holding with positions must stay a market holding";
    const ONLY_MARKET: &str = "positions apply only to market holdings";
    owner
        .batch_execute(
            "INSERT INTO wealth.holding (id, account_id, name, class, ccy, liquid, kind, symbol, price_source, sort, opened_on)
             VALUES ('k_free', 'brokerage', 'K1', 'equities', 'USD', true, 'market', 'K1', 'manual', 50, DATE '2025-12-23'),
                    ('k_pos', 'brokerage', 'K2', 'equities', 'USD', true, 'market', 'K2', 'manual', 51, DATE '2025-12-23'),
                    ('k_kind', 'brokerage', 'K3', 'equities', 'USD', true, 'market', 'K3', 'manual', 52, DATE '2025-12-23');",
        )
        .await
        .unwrap();
    let mut one = db.connect_role("insights_config", CONFIG_PASSWORD).await;
    let two = db.connect_role("insights_config", CONFIG_PASSWORD).await;

    assert_refused(
        two.execute(to_manual, &[&"qqq"]).await,
        "22023",
        STAYS,
        "qqq",
    );
    assert_eq!(two.execute(to_manual, &[&"k_free"]).await.unwrap(), 1);
    assert_refused(
        two.execute(add_position, &[&"k_free"]).await,
        "22023",
        ONLY_MARKET,
        "k_free",
    );

    // Whichever of the two changes commits first, the other waits and is refused.
    for (id, first, second, reason) in [
        ("k_pos", add_position, to_manual, STAYS),
        ("k_kind", to_manual, add_position, ONLY_MARKET),
    ] {
        let tx = one.transaction().await.unwrap();
        assert_eq!(tx.execute(first, &[&id]).await.unwrap(), 1);
        let commit_when_blocked = async {
            for _ in 0..1_000 {
                let blocked: bool = owner
                    .query_one(
                        "SELECT EXISTS (SELECT 1 FROM pg_stat_activity
                         WHERE datname = current_database() AND usename = 'insights_config'
                           AND wait_event_type = 'Lock')",
                        &[],
                    )
                    .await
                    .unwrap()
                    .get(0);
                if blocked {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            tx.commit().await.unwrap();
        };
        let params: [&(dyn tokio_postgres::types::ToSql + Sync); 1] = [&id];
        let (refused, ()) = tokio::join!(two.execute(second, &params), commit_when_blocked);
        assert_refused(refused, "22023", reason, id);
    }
    drop((one, two));

    drop((owner, idb));
    lock.release().await;
    db.drop_db().await;
}

// ============================================================================
// 12. Review Round 3: reports at an instant, bounded reads, calendar limits
// ============================================================================

const LATER_MS: i64 = T_MS + 6 * 3_600_000;

fn csv_file(rows: &[(&str, &str, &str)]) -> Vec<u8> {
    let mut csv = String::from(
        "Transaction Date,Reference,Debit Amount,Credit Amount,Transaction Ref1,Transaction Ref2,Transaction Ref3\n",
    );
    for (day, merchant, amount) in rows {
        csv.push_str(&format!("{day},POS,{amount},,{merchant},,\n"));
    }
    csv.into_bytes()
}

/// Preview and confirm debits `(day, merchant, amount)` at `now_ms`.
async fn import_at(
    idb: &InsightsDb,
    now_ms: i64,
    account: &str,
    period: Option<(&str, &str)>,
    rows: &[(&str, &str, &str)],
) -> ImportPreview {
    let csv = csv_file(rows);
    let name = format!("r3-{}.csv", CLIENT_SEQ.fetch_add(1, Ordering::Relaxed));
    let period = period.map(|(f, t)| (Day::parse(f).unwrap(), Day::parse(t).unwrap()));
    let params = ImportPreviewParams {
        account: account.to_owned(),
        name: name.clone(),
        period,
    };
    let preview = idb
        .preview_import(now_ms, params, csv.clone())
        .await
        .unwrap();
    let params = ImportCommitParams {
        account: account.to_owned(),
        name,
        period,
        sha256: preview.sha256.clone(),
        preview: preview.preview.clone(),
    };
    idb.commit_import(now_ms, params, csv, allow_commit())
        .await
        .unwrap();
    preview
}

/// Personal for December, Today and Sources at one instant. Row versions are
/// left out: they are the tokens for the next write, so they are always current.
async fn reports_at(idb: &InsightsDb, now_ms: i64) -> [serde_json::Value; 3] {
    fn drop_versions(v: &mut serde_json::Value) {
        match v {
            serde_json::Value::Object(map) => {
                map.remove("version");
                map.values_mut().for_each(drop_versions);
            }
            serde_json::Value::Array(list) => list.iter_mut().for_each(drop_versions),
            _ => {}
        }
    }
    let december = Some(Month::parse("2026-12").unwrap());
    let personal = idb.get_spending_personal(now_ms, december).await.unwrap();
    let today = idb.get_today(now_ms).await.unwrap();
    assert!(
        today.envelope.errors.is_empty(),
        "{:?}",
        today.envelope.errors
    );
    let mut all = [
        serde_json::to_value(personal).unwrap(),
        serde_json::to_value(today).unwrap(),
        serde_json::to_value(idb.get_sources(now_ms).await.unwrap()).unwrap(),
    ];
    all.iter_mut().for_each(drop_versions);
    all
}

#[tokio::test]
async fn review_round3_later_imports_leave_earlier_reports_alone() {
    let Some(base_url) = std::env::var("PENATIA_TEST_DATABASE_URL")
        .ok()
        .filter(|v| !v.is_empty())
    else {
        eprintln!("skipped: PENATIA_TEST_DATABASE_URL is not set");
        return;
    };
    let lock = RoleLock::acquire(&base_url).await;
    let db = TestDb::create("r3_asof").await.unwrap();
    let (_store, _) = db.connect_store().await;
    db.load_base().await;
    let idb = db.connect_insights().await;
    let ledger = Ledger { idb: &idb };
    let manual = ledger.manual("Corner Shop", "12.34", "2026-12-20").await.tx;

    let at_t = reports_at(&idb, T_MS).await;
    let unchanged = |what: &'static str| {
        let (idb, at_t) = (&idb, &at_t);
        async move {
            let now = reports_at(idb, T_MS).await;
            for (view, (now, then)) in ["Personal", "Today", "Sources"]
                .iter()
                .zip(now.iter().zip(at_t))
            {
                assert_eq!(now, then, "{view} at T changed after {what}");
            }
        }
    };
    let later_personal = || async {
        let december = Some(Month::parse("2026-12").unwrap());
        idb.get_spending_personal(LATER_MS, december).await.unwrap()
    };
    let before = later_personal().await;

    // A debit booked weeks before T, for an account not known at T.
    let period = Some(("2026-12-01", "2026-12-28"));
    import_at(
        &idb,
        LATER_MS,
        "dbs-later",
        period,
        &[("05 Dec 2026", "Unknown Shop", "77.70")],
    )
    .await;
    unchanged("an import for a new account").await;
    let after = later_personal().await;
    assert_eq!(
        after.summary.spent.unwrap(),
        Money(before.summary.spent.unwrap().cents() + 7_770)
    );
    assert_eq!(
        after.review.total_all_months,
        before.review.total_all_months + 1
    );
    assert!(after.accounts.contains(&"dbs-later".to_owned()));
    assert!(
        after
            .coverage
            .accounts
            .iter()
            .any(|a| a.account == "dbs-later")
    );
    let [_, today, sources] = reports_at(&idb, LATER_MS).await;
    assert_ne!(today["personal"], at_t[1]["personal"]);
    assert_ne!(sources["review"], at_t[2]["review"]);

    // A file without rows still names an account.
    import_at(&idb, LATER_MS, "dbs-empty", None, &[]).await;
    unchanged("an import without rows").await;
    assert!(
        later_personal()
            .await
            .accounts
            .contains(&"dbs-empty".to_owned())
    );

    // Charges of earlier months that make a merchant the first candidate.
    import_at(
        &idb,
        LATER_MS,
        "dbs-savings",
        None,
        &[
            ("03 Sep 2026", "AAA First", "15.00"),
            ("03 Oct 2026", "AAA First", "15.00"),
            ("03 Nov 2026", "AAA First", "15.00"),
        ],
    )
    .await;
    unchanged("an import of older charges").await;
    let candidate = later_personal().await.subscriptions.candidate.unwrap();
    assert_eq!(candidate.merchant_key, "AAA FIRST");

    // The bank row of a purchase entered by hand arrives, and then replaces it.
    // At T there was only the entry, counted once.
    let spent = later_personal().await.summary.spent;
    import_at(
        &idb,
        LATER_MS,
        "dbs-savings",
        None,
        &[("20 Dec 2026", "Corner Shop", "12.34")],
    )
    .await;
    unchanged("the arrival of the bank row").await;
    let paired = later_personal().await;
    assert_eq!(paired.summary.spent, spent);
    let find = |view: &PersonalResponse, id: &str| {
        let found = view.transactions.iter().find(|t| t.id == id);
        found.cloned()
    };
    let entry = find(&paired, &manual.id).unwrap();
    let bank = find(&paired, entry.duplicate_of.as_ref().unwrap()).unwrap();
    idb.resolve_duplicate(
        LATER_MS,
        manual.id.parse().unwrap(),
        ResolveDuplicateRequest {
            resolution: DuplicateResolution::Same,
            expected_version: entry.version,
            original_expected_version: bank.version,
        },
        allow_commit(),
    )
    .await
    .unwrap();
    unchanged("the bank row replaced the entry").await;
    let merged = later_personal().await;
    assert!(find(&merged, &manual.id).is_none());
    assert_eq!(merged.summary.spent, spent);

    // What the owner corrects in a row that was known at T is meant to show in
    // every report: the ledger keeps one current version of a row.
    let target = merged
        .transactions
        .iter()
        .find(|t| t.merchant == "Netflix" || t.category.as_deref() == Some("Dining"))
        .unwrap();
    let patched = idb
        .patch_transaction(
            LATER_MS,
            target.id.parse().unwrap(),
            PatchTransactionRequest {
                category: PatchField::Value("Travel".to_owned()),
                ..no_patch(target.version)
            },
            allow_commit(),
        )
        .await
        .unwrap();
    assert_eq!(ledger.row(&patched.tx.id).await, patched.tx);

    drop(idb);
    lock.release().await;
    db.drop_db().await;
}

/// The fixture holds a pair: an entry of 24 December and the bank row of the 25th.
/// Neither a closer bank row nor a closer entry, recorded later, may part them.
#[tokio::test]
async fn review_round4_later_rows_leave_an_existing_pair_alone() {
    let Some(base_url) = std::env::var("PENATIA_TEST_DATABASE_URL")
        .ok()
        .filter(|v| !v.is_empty())
    else {
        eprintln!("skipped: PENATIA_TEST_DATABASE_URL is not set");
        return;
    };
    let lock = RoleLock::acquire(&base_url).await;
    let db = TestDb::create("r4_pair").await.unwrap();
    let (_store, _) = db.connect_store().await;
    db.load_base().await;
    let idb = db.connect_insights().await;
    let ledger = Ledger { idb: &idb };
    let (entry, bank) = ("116".to_owned(), "117".to_owned());
    let pair = (entry.clone(), bank.clone());
    assert!(ledger.pairs().await.contains(&pair));

    let at_t = reports_at(&idb, T_MS).await;
    assert_eq!(at_t[0]["summary"]["spent"], "2066.25");
    let unchanged = |what: &'static str| {
        let (idb, at_t) = (&idb, &at_t);
        async move {
            let now = reports_at(idb, T_MS).await;
            let views = ["Personal", "Today", "Sources"];
            for (view, (now, then)) in views.iter().zip(now.iter().zip(at_t)) {
                assert_eq!(
                    now["summary"]["spent"], then["summary"]["spent"],
                    "{view}: spent at T after {what}"
                );
                assert_eq!(now, then, "{view} at T changed after {what}");
            }
        }
    };
    let december = || Some(Month::parse("2026-12").unwrap());
    let later = || async {
        idb.get_spending_personal(LATER_MS, december())
            .await
            .unwrap()
    };
    let partner = |view: &PersonalResponse, id: &str| {
        let row = view.transactions.iter().find(|t| t.id == id).unwrap();
        row.duplicate_of.clone()
    };
    let spent = later().await.summary.spent.unwrap().cents();

    // A bank row on the very day of the entry: another purchase of its own.
    let preview = import_at(
        &idb,
        LATER_MS,
        "dbs-savings",
        None,
        &[("24 Dec 2026", "Burnt Ends", "186.20")],
    )
    .await;
    unchanged("the import of a closer bank row").await;
    assert_eq!(preview.items[0].result, ImportItemResult::New);
    let view = later().await;
    assert_eq!(partner(&view, &entry).as_ref(), Some(&bank));
    assert_eq!(view.summary.spent.unwrap().cents(), spent + 18_620);

    // An entry on the day of the paired bank row takes the bank row that is free.
    let new_bank = ledger
        .bank_id_at(LATER_MS, "Burnt Ends", "2026-12-24")
        .await;
    let second = ledger
        .manual_at(LATER_MS, "Burnt Ends", "186.20", "2026-12-25")
        .await
        .tx;
    unchanged("a closer entry").await;
    let view = later().await;
    assert_eq!(partner(&view, &entry).as_ref(), Some(&bank));
    assert_eq!(partner(&view, &second.id).as_ref(), Some(&new_bank));
    // A third one finds none, and waits for its own bank row.
    let third = ledger
        .manual_at(LATER_MS, "Burnt Ends", "186.20", "2026-12-25")
        .await
        .tx;
    unchanged("an entry without a bank row").await;
    assert_eq!(partner(&later().await, &third.id), None);

    let row = |view: &PersonalResponse, id: &str| {
        let found = view.transactions.iter().find(|t| t.id == id);
        found.cloned().unwrap()
    };
    let resolve = |id: String, resolution: DuplicateResolution| {
        let (idb, later, row) = (&idb, &later, &row);
        async move {
            let view = later().await;
            let entry = row(&view, &id);
            let bank = row(&view, entry.duplicate_of.as_ref().unwrap());
            idb.resolve_duplicate(
                LATER_MS,
                id.parse().unwrap(),
                ResolveDuplicateRequest {
                    resolution,
                    expected_version: entry.version,
                    original_expected_version: bank.version,
                },
                allow_commit(),
            )
            .await
            .unwrap();
        }
    };
    // The owner's decisions about the later rows stay out of the earlier report.
    resolve(second.id.clone(), DuplicateResolution::Both).await;
    unchanged("a later pair kept apart").await;
    let view = later().await;
    assert_eq!(partner(&view, &entry).as_ref(), Some(&bank));
    assert_eq!(partner(&view, &second.id), None);

    // The second of two equal purchases in a file goes to the older entry of the
    // two that wait, which was kept apart only from the first.
    import_at(
        &idb,
        LATER_MS,
        "dbs-savings",
        None,
        &[
            ("24 Dec 2026", "Burnt Ends", "186.20"),
            ("24 Dec 2026", "Burnt Ends", "186.20"),
        ],
    )
    .await;
    unchanged("the import of a second closer bank row").await;
    let view = later().await;
    assert_eq!(partner(&view, &entry).as_ref(), Some(&bank));
    assert!(partner(&view, &second.id).is_some_and(|b| b != new_bank));
    assert_eq!(partner(&view, &third.id), None);
    resolve(second.id.clone(), DuplicateResolution::Same).await;
    unchanged("a later pair merged").await;

    // A note is no reason to look for another partner, though a closer one is free.
    let version = row(&later().await, &entry).version;
    let patched = idb
        .patch_transaction(
            LATER_MS,
            entry.parse().unwrap(),
            PatchTransactionRequest {
                note: Some("with friends".to_owned()),
                ..no_patch(version)
            },
            allow_commit(),
        )
        .await
        .unwrap();
    assert_eq!(patched.tx.duplicate_of.as_ref(), Some(&bank));
    let spent_at_t = &reports_at(&idb, T_MS).await[0]["summary"]["spent"];
    assert_eq!(spent_at_t, "2066.25", "spent at T after a note");

    drop(idb);
    lock.release().await;
    db.drop_db().await;
}

/// Rows, index entries and index searches of the ledger schema that `work` makes
/// the web role read, as PostgreSQL counts them. Independent of time and load.
async fn ledger_rows_read<T, F: Future<Output = T>>(
    db: &TestDb,
    owner: &tokio_postgres::Client,
    work: impl FnOnce(InsightsDb) -> F,
) -> (i64, T) {
    async fn count(owner: &tokio_postgres::Client) -> i64 {
        // A session reports its counts at the latest when it ends.
        for _ in 0..500 {
            let open: i64 = owner
                .query_one(
                    "SELECT count(*) FROM pg_stat_activity
                     WHERE usename = 'insights_web' AND datname = current_database()",
                    &[],
                )
                .await
                .unwrap()
                .get(0);
            if open == 0 {
                return read(owner).await;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let left = owner
            .query_one(
                "SELECT string_agg(pid || ' ' || coalesce(state, '?') || ': ' || query, '; ')
                 FROM pg_stat_activity
                 WHERE usename = 'insights_web' AND datname = current_database()",
                &[],
            )
            .await
            .unwrap();
        panic!(
            "sessions of insights_web did not end, so the counts are not complete: {:?}",
            left.get::<_, Option<String>>(0)
        );
    }
    async fn read(owner: &tokio_postgres::Client) -> i64 {
        owner
            .query_one(
                "SELECT ((SELECT sum(seq_tup_read) FROM pg_stat_user_tables WHERE schemaname = 'ledger')
                       + (SELECT sum(idx_tup_read) + sum(idx_scan)
                          FROM pg_stat_user_indexes WHERE schemaname = 'ledger'))::bigint",
                &[],
            )
            .await
            .unwrap()
            .get(0)
    }
    let before = count(owner).await;
    let out = work(db.connect_insights().await).await;
    (count(owner).await - before, out)
}

#[tokio::test]
async fn review_round3_reads_do_not_grow_with_unrelated_history() {
    let Some(base_url) = std::env::var("PENATIA_TEST_DATABASE_URL")
        .ok()
        .filter(|v| !v.is_empty())
    else {
        eprintln!("skipped: PENATIA_TEST_DATABASE_URL is not set");
        return;
    };
    let lock = RoleLock::acquire(&base_url).await;
    let db = TestDb::create("r3_grow").await.unwrap();
    let (_store, _) = db.connect_store().await;
    db.load_base().await;
    let owner = db.connect_owner().await;

    // Months from 2023 on, so that both sizes list the same months: the answer
    // itself does not grow. One purchase per month belongs to a regular merchant
    // that never qualifies as a subscription.
    owner
        .batch_execute(
            "INSERT INTO ledger.transaction
                 (account, booked_on, amount, description, merchant, category, category_by, origin, fingerprint, created_at, updated_at)
             SELECT 'dbs-savings', (DATE '2023-01-01' + make_interval(months => m))::date, -(10 + 7 * (m % 3)), 'x', 'Regular ' || n,
                    'Shopping', 'manual', 'csv', 'small-' || m || '-' || n,
                    TIMESTAMPTZ '2026-12-27T00:00:00Z', TIMESTAMPTZ '2026-12-27T00:00:00Z'
             FROM generate_series(0, 40) m, generate_series(1, 20) n;",
        )
        .await
        .unwrap();

    // Writes that decide nothing about SINGTEL, until nothing is queued: one write has
    // time for a part of a long queue only.
    let settle_only = || {
        let (db, owner) = (&db, &owner);
        async move {
            let idb = db.connect_insights().await;
            let december = Month::parse("2026-12").unwrap();
            loop {
                let req = PutSubscriptionRequest {
                    decision: SubscriptionAction::Undo,
                };
                idb.put_subscription(T_MS, "SINGTEL", december, req, allow_commit())
                    .await
                    .unwrap();
                let sql = "SELECT EXISTS (SELECT 1 FROM ledger.merchant_queue)
                               OR EXISTS (SELECT 1 FROM ledger.month_queue)";
                if !owner.query_one(sql, &[]).await.unwrap().get::<_, bool>(0) {
                    break;
                }
            }
            // As autovacuum does after a bulk load: the emptied queue goes too. While
            // autovacuum itself reads any table, its snapshot keeps the dead rows.
            let size = "SELECT pg_relation_size('ledger.merchant_queue')
                               + pg_relation_size('ledger.month_queue')";
            for _ in 0..100 {
                db.exec_owner("VACUUM ANALYZE").await;
                if owner.query_one(size, &[]).await.unwrap().get::<_, i64>(0) == 0 {
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
            panic!("dead rows stay in the emptied queue");
        }
    };
    // The same with a new row.
    let settle = |seq: u32| {
        let (db, settle_only) = (&db, &settle_only);
        async move {
            let idb = db.connect_insights().await;
            let ledger = Ledger { idb: &idb };
            ledger
                .manual(&format!("Settle {seq}"), "1.00", "2026-12-02")
                .await;
            settle_only().await;
        }
    };
    let wrong_previews = std::cell::Cell::new(0);
    let old_month = || {
        let (db, owner) = (&db, &owner);
        async move {
            ledger_rows_read(db, owner, |idb| async move {
                let month = Month::parse("2022-12").unwrap();
                idb.get_spending_personal(T_MS, Some(month)).await.unwrap()
            })
            .await
        }
    };
    let measure = || {
        let (db, owner, old_month, wrong_previews) = (&db, &owner, &old_month, &wrong_previews);
        async move {
            let december = Month::parse("2026-12").unwrap();
            let mut reads: Vec<(&'static str, i64)> = Vec::new();
            let (n, personal) = ledger_rows_read(db, owner, |idb| async move {
                idb.get_spending_personal(T_MS, Some(december))
                    .await
                    .unwrap()
            })
            .await;
            reads.push(("Personal", n));
            // Before any merchant was charged three months in a row.
            let (n, old) = old_month().await;
            assert!(old.subscriptions.candidate.is_none());
            reads.push(("Personal for an old month", n));
            let (n, today) = ledger_rows_read(db, owner, |idb| async move {
                idb.get_today(T_MS).await.unwrap()
            })
            .await;
            reads.push(("Today", n));
            let (n, sources) = ledger_rows_read(db, owner, |idb| async move {
                idb.get_sources(T_MS).await.unwrap()
            })
            .await;
            reads.push(("Sources", n));
            let (n, rule) = ledger_rows_read(db, owner, |idb| async move {
                idb.preview_rule(T_MS, 93, "Dining").await.unwrap()
            })
            .await;
            let matched: Vec<&str> = rule.matches.iter().map(|t| t.id.as_str()).collect();
            // Reported at the end, so that every stage is measured.
            if matched != ["114"] {
                wrong_previews.set(wrong_previews.get() + 1);
            }
            reads.push(("a rule preview", n));
            let answers = [
                serde_json::to_value(&personal).unwrap(),
                serde_json::to_value(old).unwrap(),
                serde_json::to_value(today).unwrap(),
                serde_json::to_value(sources).unwrap(),
                serde_json::to_value(rule).unwrap(),
            ];
            let (n, _) = ledger_rows_read(db, owner, |idb| async move {
                for action in [SubscriptionAction::Dismissed, SubscriptionAction::Undo] {
                    let req = PutSubscriptionRequest { decision: action };
                    idb.put_subscription(T_MS, "SINGTEL", december, req, allow_commit())
                        .await
                        .unwrap();
                }
            })
            .await;
            reads.push(("a subscription decision", n));
            // An entry in the middle of a purchase repeated every day.
            let (n, _) = ledger_rows_read(db, owner, |idb| async move {
                let ledger = Ledger { idb: &idb };
                ledger.manual("Daily Coffee", "4.50", "2026-06-15").await
            })
            .await;
            reads.push(("an entry", n));
            // Two rows eighty years apart.
            let (n, preview) = ledger_rows_read(db, owner, |idb| async move {
                let params = ImportPreviewParams {
                    account: "dbs-savings".to_owned(),
                    name: "sparse.csv".to_owned(),
                    period: None,
                };
                let csv = csv_file(&[
                    ("03 Jan 1946", "Old Shop", "1.00"),
                    ("20 Dec 2026", "Sparse Shop", "2.00"),
                ]);
                idb.preview_import(T_MS, params, csv).await.unwrap()
            })
            .await;
            let months: Vec<String> = preview
                .coverage_after
                .iter()
                .map(|c| c.month.to_string())
                .collect();
            assert_eq!(months, ["1946-01", "2026-12"]);
            reads.push(("a sparse import preview", n));
            (reads, personal, answers)
        }
    };
    type Reads = Vec<(&'static str, i64)>;
    let grown = |stage: &str, small: &Reads, large: &Reads| -> Vec<String> {
        println!("ledger rows read, {stage}, before: {small:?}");
        println!("ledger rows read, {stage}, after:  {large:?}");
        small
            .iter()
            .zip(large)
            .filter(|((_, small), (_, large))| *large > small * 3 / 2 + 300)
            .map(|((what, small), (_, large))| {
                format!("{stage}: {what}: {small} rows, then {large}")
            })
            .collect()
    };
    settle(1).await;
    let (small, small_view, _) = measure().await;

    // Rows that wait for a category, at a merchant that the previewed rule does
    // not match.
    let wait = |from: u32, to: u32| {
        let db = &db;
        async move {
            db.exec_owner(&format!(
                "INSERT INTO ledger.transaction
                     (account, booked_on, amount, description, merchant, origin, fingerprint, created_at, updated_at)
                 SELECT 'dbs-savings', DATE '2024-05-01' + n % 31, -(1 + n / 100.0), 'x',
                        CASE WHEN n % 2 = 0 THEN 'Old Shop' ELSE 'Old Shop ' || n || ' KIOSK' END,
                        'csv', 'waiting-' || n, TIMESTAMPTZ '2026-12-27T00:00:00Z', TIMESTAMPTZ '2026-12-27T00:00:00Z'
                 FROM generate_series({from}, {to}) n"
            ))
            .await;
        }
    };
    wait(1, 100).await;
    settle_only().await;
    let (few, _, _) = measure().await;
    wait(101, 10_000).await;
    settle_only().await;
    let (many, _, _) = measure().await;
    let mut all_grown = grown("100, then 10,000 rows wait for a category", &few, &many);

    // Fifty times the purchases, in the same months: at regular merchants, at
    // merchants seen once, at accounts whose months are never verified, waiting
    // for review, and one bought every day and never resolved.
    owner
        .batch_execute(
            "INSERT INTO ledger.transaction
                 (account, booked_on, amount, description, merchant, category, category_by, origin, fingerprint, created_at, updated_at)
             SELECT 'dbs-savings', DATE '2023-01-01' + (i % 1240), -(10 + (i * 7919) % 90000 / 100.0), 'x',
                    CASE WHEN i % 4 = 0 THEN 'Once ' || i ELSE 'Regular ' || (1 + i % 20) END,
                    CASE WHEN i % 5 = 0 THEN NULL ELSE 'Shopping' END, CASE WHEN i % 5 = 0 THEN NULL ELSE 'manual' END,
                    'csv', 'big-' || i, TIMESTAMPTZ '2026-12-27T00:00:00Z', TIMESTAMPTZ '2026-12-27T00:00:00Z'
             FROM generate_series(1, 40000) i;
             INSERT INTO ledger.transaction
                 (account, booked_on, amount, description, merchant, origin, status, fingerprint, created_at, updated_at)
             SELECT 'dbs-savings', DATE '2023-01-01' + d, -4.50, 'x', 'Daily Coffee',
                    'csv', 'posted', 'coffee-csv-' || d, TIMESTAMPTZ '2026-12-27T00:00:00Z', TIMESTAMPTZ '2026-12-27T00:00:00Z'
             FROM generate_series(0, 1300) d;
             INSERT INTO ledger.transaction
                 (account, booked_on, amount, description, merchant, origin, status, fingerprint, duplicate_of, created_at, updated_at)
             SELECT 'dbs-savings', b.booked_on, -4.50, 'x', 'Daily Coffee',
                    'manual', 'provisional', 'coffee-manual-' || b.id, b.id, TIMESTAMPTZ '2026-12-27T00:00:00Z', TIMESTAMPTZ '2026-12-27T00:00:00Z'
             FROM ledger.transaction b WHERE b.fingerprint LIKE 'coffee-csv-%';",
        )
        .await
        .unwrap();
    // Merchants that can never be listed or offered: charged once in the category
    // Subscriptions, or in months apart; charged every month but dismissed, in that
    // category or not; and dismissed without any charge. Then merchants that left
    // the category again, and merchants that became regular in 2024 and come after
    // the candidate.
    owner
        .batch_execute(
            "INSERT INTO ledger.transaction
                 (account, booked_on, amount, description, merchant, category, category_by, origin, fingerprint, created_at, updated_at)
             SELECT 'dbs-savings', DATE '2024-03-01' + (n % 28), -9.90, 'x', 'Trial ' || n,
                    'Subscriptions', 'manual', 'csv', 'trial-' || n, TIMESTAMPTZ '2026-12-27T00:00:00Z', TIMESTAMPTZ '2026-12-27T00:00:00Z'
             FROM generate_series(1, 3000) n
             UNION ALL
             SELECT 'dbs-savings', (DATE '2024-01-05' + make_interval(months => 3 * m))::date, -9.90, 'x', 'Quarterly ' || n,
                    'Subscriptions', 'manual', 'csv', 'quarterly-' || m || '-' || n, TIMESTAMPTZ '2026-12-27T00:00:00Z', TIMESTAMPTZ '2026-12-27T00:00:00Z'
             FROM generate_series(0, 3) m, generate_series(1, 500) n
             UNION ALL
             SELECT 'dbs-savings', (DATE '2024-05-10' + make_interval(months => m))::date, -19.90, 'x', 'A Dismissed ' || n,
                    CASE WHEN n % 2 = 0 THEN 'Subscriptions' ELSE 'Shopping' END, 'manual', 'csv', 'dismissed-' || m || '-' || n,
                    TIMESTAMPTZ '2026-12-27T00:00:00Z', TIMESTAMPTZ '2026-12-27T00:00:00Z'
             FROM generate_series(0, 3) m, generate_series(1, 1000) n
             UNION ALL
             SELECT 'dbs-savings', (DATE '2024-05-10' + make_interval(months => m))::date, -19.90, 'x', kind || n,
                    CASE WHEN m = 0 AND kind = 'Z Reclassified ' THEN 'Subscriptions' ELSE 'Shopping' END, 'manual', 'csv', kind || m || '-' || n,
                    TIMESTAMPTZ '2026-12-27T00:00:00Z', TIMESTAMPTZ '2026-12-27T00:00:00Z'
             FROM generate_series(0, 3) m, generate_series(1, 1000) n, unnest(ARRAY['Z Reclassified ', 'Later ']) kind;
             INSERT INTO ledger.subscription_decision (merchant_key, decision, decided_at)
             SELECT kind || n, 'dismissed', TIMESTAMPTZ '2026-01-01T00:00:00Z' + make_interval(mins => n)
             FROM generate_series(1, 1000) n, unnest(ARRAY['A DISMISSED ', 'GONE ']) kind;",
        )
        .await
        .unwrap();
    let started = std::time::Instant::now();
    settle(2).await;
    println!(
        "the load was judged and vacuumed in {:?}",
        started.elapsed()
    );
    let (large, large_view, _) = measure().await;

    assert_eq!(
        large_view.transactions.len(),
        small_view.transactions.len() + 1
    );
    assert!(large_view.review.total_all_months > 9_000);
    assert_eq!(
        large_view.subscriptions.items,
        small_view.subscriptions.items
    );
    let decided = large_view.subscriptions.decided.as_ref().unwrap();
    assert_eq!(decided.merchant_key, "GONE 1000");
    let candidate = large_view.subscriptions.candidate.as_ref().unwrap();
    assert_eq!(candidate.merchant_key, "DAILY COFFEE");
    all_grown.extend(grown("fifty times the history", &small, &large));
    // Two rows eighty years apart cost two months, not the thousand between them.
    let sparse = small.last().unwrap().1;
    assert!(sparse < 500, "a sparse file read {sparse} rows");

    // Bank rows whose day has not come: next month and this month, at one merchant,
    // at new ones and at known ones, some of which the previewed rule matches.
    let book_ahead = |from: u32, to: u32| {
        let db = &db;
        async move {
            db.exec_owner(&format!(
                "INSERT INTO ledger.transaction
                     (account, booked_on, amount, description, merchant, category, category_by, origin, fingerprint, created_at, updated_at)
                 SELECT 'dbs-savings', CASE WHEN n % 3 = 0 THEN DATE '2026-12-30' ELSE DATE '2027-01-02' END, -(1 + n / 100.0), 'x',
                        (ARRAY['Future Shop', 'Regular ' || (1 + n % 20), 'Soon ' || n, 'SQ *KIOSK ' || n])[1 + n % 4],
                        CASE WHEN n % 5 = 0 THEN 'Shopping' END, CASE WHEN n % 5 = 0 THEN 'manual' END,
                        'csv', 'ahead-' || n, TIMESTAMPTZ '2026-12-27T00:00:00Z', TIMESTAMPTZ '2026-12-27T00:00:00Z'
                 FROM generate_series({from}, {to}) n"
            ))
            .await;
        }
    };
    book_ahead(1, 100).await;
    settle_only().await;
    let (few, _, few_answers) = measure().await;
    book_ahead(101, 10_000).await;
    settle_only().await;
    let (many, _, many_answers) = measure().await;
    all_grown.extend(grown("100, then 10,000 rows booked ahead", &few, &many));
    if few_answers != many_answers {
        all_grown.push("rows booked ahead changed an answer".to_owned());
    }

    // Confirmed merchants that were first charged long after the viewed month.
    let mut confirmed_reads = Vec::new();
    let mut confirmed_answers = Vec::new();
    for (from, to) in [(1, 0), (1, 100), (101, 1_000), (1_001, 2_000)] {
        db.exec_owner(&format!(
            "INSERT INTO ledger.subscription_decision (merchant_key, decision, decided_at)
             SELECT CASE WHEN n <= 1000 THEN 'LATER ' || n ELSE 'Z RECLASSIFIED ' || (n - 1000) END,
                    'confirmed', TIMESTAMPTZ '2025-01-01T00:00:00Z' + make_interval(mins => n)
             FROM generate_series({from}, {to}) n"
        ))
        .await;
        settle_only().await;
        let (n, view) = old_month().await;
        confirmed_reads.push(n);
        confirmed_answers.push(serde_json::to_value(view).unwrap());
    }
    println!(
        "ledger rows read for an old month, 0, 100, 1,000 and 2,000 confirmed later: {confirmed_reads:?}"
    );
    assert!(confirmed_answers.windows(2).all(|w| w[0] == w[1]));
    if confirmed_reads
        .iter()
        .any(|n| *n > confirmed_reads[0] + 100)
    {
        all_grown.push(format!(
            "confirmed later: an old month: {confirmed_reads:?}"
        ));
    }
    // They are all listed in a month in which they had been charged.
    let idb = db.connect_insights().await;
    let august = Some(Month::parse("2024-08").unwrap());
    let view = idb.get_spending_personal(T_MS, august).await.unwrap();
    assert!(view.subscriptions.items.len() >= 2_000);
    drop(idb);
    assert_eq!(wrong_previews.get(), 0, "a preview with other matches");
    assert!(all_grown.is_empty(), "reads grew: {all_grown:#?}");

    drop(owner);
    lock.release().await;
    db.drop_db().await;
}

/// The prepared evidence must give the same answers as judging every row anew.
#[tokio::test]
async fn review_round3_prepared_evidence_equals_a_fresh_judgement() {
    let Some(base_url) = std::env::var("PENATIA_TEST_DATABASE_URL")
        .ok()
        .filter(|v| !v.is_empty())
    else {
        eprintln!("skipped: PENATIA_TEST_DATABASE_URL is not set");
        return;
    };
    let lock = RoleLock::acquire(&base_url).await;
    let db = TestDb::create("r3_evid").await.unwrap();
    let (_store, _) = db.connect_store().await;
    db.load_base().await;
    let idb = db.connect_insights().await;
    let owner = db.connect_owner().await;
    let ledger = Ledger { idb: &idb };

    let views = || async {
        let mut all = Vec::new();
        for month in [
            "2026-08", "2026-09", "2026-10", "2026-11", "2026-12", "2027-01",
        ] {
            let month = Some(Month::parse(month).unwrap());
            for at in [T_MS, LATER_MS, JANUARY_2_MS] {
                if at == JANUARY_2_MS && month < Month::parse("2026-12").ok() {
                    continue;
                }
                let view = idb.get_spending_personal(at, month).await.unwrap();
                all.push(serde_json::to_value(view).unwrap());
            }
        }
        for at in [T_MS, JANUARY_2_MS] {
            all.push(serde_json::to_value(idb.get_sources(at).await.unwrap()).unwrap());
            all.push(serde_json::to_value(idb.get_today(at).await.unwrap().review).unwrap());
        }
        all
    };
    let count = |sql: &'static str| {
        let owner = &owner;
        async move { owner.query_one(sql, &[]).await.unwrap().get::<_, i64>(0) }
    };
    let check = |step: &'static str| {
        let (owner, views, count, idb) = (&owner, &views, &count, &idb);
        async move {
            assert_eq!(
                count("SELECT (SELECT count(*) FROM ledger.merchant_queue) + (SELECT count(*) FROM ledger.month_queue)").await,
                0,
                "{step}: a write leaves nothing to judge"
            );
            let prepared = views().await;
            // A write on a later day takes in the rows whose day has come, and one on
            // an earlier day leaves them out again. No answer depends on it.
            assert_eq!(
                ledger_probe(idb, JANUARY_2_MS).await,
                SubscriptionsState::Ok
            );
            assert_eq!(views().await, prepared, "{step}: prepared on a later day");
            assert_eq!(ledger_probe(idb, T_MS).await, SubscriptionsState::Ok);
            // A spelling that no row uses any more stays known, without a last row.
            let dump = "SELECT (SELECT coalesce(string_agg(r::text, ';' ORDER BY r::text), '') FROM ledger.merchant_run r)
                     || (SELECT coalesce(string_agg(g::text, ';' ORDER BY g::text), '') FROM ledger.regular_merchant g)
                     || (SELECT coalesce(string_agg(c::text, ';' ORDER BY c::text), '') FROM ledger.month_coverage c)
                     || (SELECT coalesce(string_agg(m::text, ';' ORDER BY m::text), '') FROM ledger.merchant m
                         WHERE EXISTS (SELECT 1 FROM ledger.transaction t WHERE t.merchant = m.merchant
                                       AND t.booked_on <= (SELECT prepared_to FROM ledger.state)))";
            let stored: String = owner.query_one(dump, &[]).await.unwrap().get(0);
            // Review counts are kept by the trigger alone.
            let wrong = count(
                "SELECT count(*) FROM (
                     SELECT date_trunc('month', booked_on::timestamp)::date AS month,
                            count(*) FILTER (WHERE duplicate_of IS NULL) AS uncategorised,
                            count(*) FILTER (WHERE duplicate_of IS NOT NULL) AS duplicates
                     FROM ledger.transaction
                     WHERE status <> 'superseded'
                       AND booked_on <= (SELECT prepared_to FROM ledger.state)
                       AND (duplicate_of IS NOT NULL OR (flow = 'spend' AND category IS NULL))
                     GROUP BY 1
                 ) t FULL JOIN ledger.month_review r USING (month)
                 WHERE (t.uncategorised, t.duplicates) IS DISTINCT FROM (r.uncategorised::bigint, r.duplicates::bigint)",
            )
            .await;
            assert_eq!(wrong, 0, "{step}: review counts");

            // Forget the evidence and queue every row, as the operator is told to.
            let docs = include_str!("../../../docs/insights.md");
            let (_, block) = docs
                .split_once("<!-- The storage tests run this block. -->\n```sql\n")
                .unwrap();
            let (rebuild, _) = block.split_once("```").unwrap();
            owner.batch_execute(rebuild).await.unwrap();
            assert_eq!(views().await, prepared, "{step}: judged while reading");
            // The next write judges what is queued and stores the same evidence.
            let probe = ledger_probe(idb, T_MS).await;
            let restored: String = owner.query_one(dump, &[]).await.unwrap().get(0);
            assert_eq!(restored, stored, "{step}: judged again by a write");
            assert_eq!(probe, SubscriptionsState::Ok);
            assert_eq!(views().await, prepared, "{step}: after judging again");
        }
    };
    /// A write that changes no row.
    async fn ledger_probe(idb: &InsightsDb, now_ms: i64) -> SubscriptionsState {
        let req = PutSubscriptionRequest {
            decision: SubscriptionAction::Undo,
        };
        let month = Month::parse("2026-12").unwrap();
        idb.put_subscription(now_ms, "SINGTEL", month, req, allow_commit())
            .await
            .unwrap()
            .subscriptions
            .state
    }

    ledger_probe(&idb, T_MS).await;
    check("the fixture").await;

    // A run that appears with its middle charge, in two spellings.
    let gym = ledger.manual("AAA Gym", "30.00", "2026-08-05").await.tx;
    ledger.manual("aaa  gym", "31.00", "2026-10-04").await;
    check("two of three charges").await;
    let middle = ledger.manual("Aaa Gym", "29.00", "2026-09-06").await.tx;
    check("a complete run").await;
    let december = Some(Month::parse("2026-12").unwrap());
    let candidate = |view: PersonalResponse| view.subscriptions.candidate.unwrap().merchant_key;
    let view = idb.get_spending_personal(T_MS, december).await.unwrap();
    assert_eq!(candidate(view), "AAA GYM");

    // An edit that breaks it, and one that moves a charge to another merchant.
    let middle = ledger
        .patch(
            &middle,
            PatchTransactionRequest {
                day: Some("2026-09-25".to_owned()),
                ..no_patch(middle.version)
            },
        )
        .await;
    check("a charge on another day").await;
    let view = idb.get_spending_personal(T_MS, december).await.unwrap();
    assert_ne!(candidate(view), "AAA GYM");
    ledger
        .patch(
            &middle,
            PatchTransactionRequest {
                day: Some("2026-09-06".to_owned()),
                ..no_patch(middle.version)
            },
        )
        .await;
    ledger
        .patch(
            &gym,
            PatchTransactionRequest {
                merchant: Some("Other Gym".to_owned()),
                ..no_patch(gym.version)
            },
        )
        .await;
    check("a charge at another merchant").await;

    // Bank rows that pair with entries, verify an account and leave one unverified.
    import_at(
        &idb,
        T_MS,
        "dbs-savings",
        Some(("2026-08-01", "2026-10-31")),
        &[
            ("05 Oct 2026", "aaa  gym", "31.00"),
            ("07 Oct 2026", "New Shop", "5.00"),
        ],
    )
    .await;
    check("an import with a pair").await;
    import_at(
        &idb,
        LATER_MS,
        "dbs-other",
        None,
        &[("07 Nov 2026", "New Shop", "5.00")],
    )
    .await;
    check("an account without a verified day").await;

    // The owner's decisions: about pairs, a category, and a subscription.
    let find = |merchant: &'static str, month: &'static str| {
        let idb = &idb;
        async move {
            let month = Some(Month::parse(month).unwrap());
            let view = idb.get_spending_personal(LATER_MS, month).await.unwrap();
            let rows = view.transactions;
            move |provisional: bool| {
                rows.iter()
                    .find(|t| merchant_key(&t.merchant) == merchant && t.provisional == provisional)
                    .cloned()
                    .unwrap()
            }
        }
    };
    let resolve = |merchant: &'static str, month: &'static str, resolution| {
        let (idb, find) = (&idb, &find);
        async move {
            let row = find(merchant, month).await;
            let (entry, bank) = (row(true), row(false));
            assert_eq!(entry.duplicate_of.as_ref(), Some(&bank.id));
            idb.resolve_duplicate(
                LATER_MS,
                entry.id.parse().unwrap(),
                ResolveDuplicateRequest {
                    resolution,
                    expected_version: entry.version,
                    original_expected_version: bank.version,
                },
                allow_commit(),
            )
            .await
            .unwrap();
        }
    };
    resolve("AAA GYM", "2026-10", DuplicateResolution::Same).await;
    check("a pair merged").await;
    resolve("BURNT ENDS", "2026-12", DuplicateResolution::Both).await;
    check("a pair kept apart").await;

    // Bank rows booked ahead: a third charge, the partner of an entry of today, a
    // charge in Subscriptions, and one that waits, at an account of its own.
    ledger.manual("Ahead Plan", "6.00", "2026-10-30").await;
    ledger.manual("Ahead Plan", "6.00", "2026-11-30").await;
    ledger.manual("Ahead Pair", "7.00", "2026-12-28").await;
    import_at(
        &idb,
        T_MS,
        "dbs-savings",
        None,
        &[
            ("30 Dec 2026", "Ahead Plan", "6.00"),
            ("30 Dec 2026", "Ahead Pair", "7.00"),
            ("02 Jan 2027", "SINGTEL", "48.00"),
            ("03 Jan 2027", "SINGTEL", "48.00"),
        ],
    )
    .await;
    import_at(
        &idb,
        T_MS,
        "dbs-ahead",
        None,
        &[("01 Jan 2027", "Ahead Shop", "9.00")],
    )
    .await;
    check("rows booked ahead").await;
    owner
        .batch_execute(
            "UPDATE ledger.transaction SET category = 'Subscriptions', category_by = 'manual', version = version + 1
             WHERE merchant = 'Ahead Plan' AND booked_on = '2026-12-30';
             DELETE FROM ledger.transaction WHERE booked_on = '2027-01-03'",
        )
        .await
        .unwrap();
    ledger_probe(&idb, T_MS).await;
    check("rows booked ahead that changed").await;

    // The category decides whether a regular merchant is listed or offered.
    let shown_in = |month: &'static str| async {
        let month = Some(Month::parse(month).unwrap());
        let view = idb.get_spending_personal(LATER_MS, month).await.unwrap();
        let block = view.subscriptions;
        let listed = block.items.iter().any(|i| i.merchant_key == "AAA PLAN");
        let offered = block
            .candidate
            .is_some_and(|c| c.merchant_key == "AAA PLAN");
        (listed, offered)
    };
    let shown = || shown_in("2026-12");
    ledger.manual("AAA Plan", "8.00", "2026-10-02").await;
    let second = ledger.manual("AAA Plan", "8.00", "2026-11-02").await.tx;
    let newest = ledger.manual("AAA Plan", "8.00", "2026-12-02").await.tx;
    assert_eq!(shown().await, (false, true));
    let set_category = |id: &str, category: &'static str, version: i32| {
        let (idb, id) = (&idb, id.parse().unwrap());
        async move {
            let req = SetCategoryRequest {
                category: category.to_owned(),
                rule: false,
                expected_version: version,
                preview: None,
            };
            let done = idb.set_transaction_category(LATER_MS, id, req, allow_commit());
            done.await.unwrap().tx.version
        }
    };
    let categorise = |category, version| set_category(&newest.id, category, version);
    let version = categorise("Subscriptions", newest.version).await;
    assert_eq!(shown().await, (true, false));
    check("a charge moved to Subscriptions").await;
    let version = categorise("Shopping", version).await;
    assert_eq!(shown().await, (false, true));
    check("a charge moved out of Subscriptions").await;
    // Each month follows the newest charge up to it.
    let back = set_category(&second.id, "Subscriptions", second.version).await;
    assert_eq!(shown_in("2026-11").await, (true, false));
    assert_eq!(shown().await, (false, true));
    check("an older charge in Subscriptions").await;
    set_category(&second.id, "Shopping", back).await;
    assert_eq!(shown_in("2026-11").await, (false, false));
    categorise("Subscriptions", version).await;
    for (decision, expected) in [
        (SubscriptionAction::Dismissed, (false, false)),
        (SubscriptionAction::Undo, (true, false)),
        (SubscriptionAction::Confirmed, (true, false)),
    ] {
        let req = PutSubscriptionRequest { decision };
        let month = Month::parse("2026-12").unwrap();
        idb.put_subscription(LATER_MS, "AAA PLAN", month, req, allow_commit())
            .await
            .unwrap();
        assert_eq!(shown().await, expected);
        check("a subscription decision").await;
    }

    // Rows and a decision removed with SQL by the owner.
    let gone = owner
        .execute(
            "DELETE FROM ledger.transaction
             WHERE merchant = 'AAA Plan' AND booked_on = '2026-11-02'
                OR merchant = 'New Shop' AND account = 'dbs-other'",
            &[],
        )
        .await
        .unwrap();
    assert_eq!(gone, 2);
    owner
        .execute("DELETE FROM ledger.subscription_decision", &[])
        .await
        .unwrap();
    assert_eq!(shown().await, (false, false));
    ledger_probe(&idb, T_MS).await;
    assert_eq!(shown().await, (false, false));
    check("rows deleted by the owner").await;

    drop((owner, idb));
    lock.release().await;
    db.drop_db().await;
}

#[tokio::test]
async fn review_round3_dates_outside_the_calendar_are_refused() {
    let Some(base_url) = std::env::var("PENATIA_TEST_DATABASE_URL")
        .ok()
        .filter(|v| !v.is_empty())
    else {
        eprintln!("skipped: PENATIA_TEST_DATABASE_URL is not set");
        return;
    };
    let lock = RoleLock::acquire(&base_url).await;
    let db = TestDb::create("r3_dates").await.unwrap();
    let (_store, _) = db.connect_store().await;
    db.load_base().await;
    let idb = db.connect_insights().await;

    // The last supported month is an ordinary, empty month.
    let last = Some(Month::parse("9999-12").unwrap());
    let view = tokio::time::timeout(
        std::time::Duration::from_secs(20),
        idb.get_spending_personal(T_MS, last),
    )
    .await
    .expect("Personal for 9999-12 must finish")
    .unwrap();
    assert_eq!(view.summary.spent, None);

    for day in ["0000-01-01", "0001-01-01", "1899-12-31"] {
        let seq = CLIENT_SEQ.fetch_add(1, Ordering::Relaxed);
        let refused = idb
            .create_transaction(
                T_MS,
                CreateTransactionRequest {
                    client_id: format!("22222222-0000-4000-8000-{seq:012}"),
                    merchant: "Old".to_owned(),
                    amount: "1.00".to_owned(),
                    day: day.to_owned(),
                    flow: TxFlow::Spend,
                    category: None,
                    note: String::new(),
                    account: None,
                },
                allow_commit(),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(&refused, InsightsError::Invalid { field: Some(f), message }
                if f == "day" && message == "year must be 1900 or later"),
            "{day}: {refused:?}"
        );
    }

    // In a file such a row is rejected by itself. A row far ahead is an ordinary
    // row of a day that has not come yet.
    let params = ImportPreviewParams {
        account: "dbs-savings".to_owned(),
        name: "absurd.csv".to_owned(),
        period: None,
    };
    let csv = csv_file(&[
        ("0001-01-05", "A", "1.00"),
        ("05 Jan 0001", "B", "1.00"),
        ("9999-12-31", "C", "1.00"),
        ("2028-01-01", "D", "1.00"),
        ("2026-12-20", "E", "1.00"),
    ]);
    let preview = idb.preview_import(T_MS, params, csv).await.unwrap();
    let results: Vec<(ImportItemResult, Option<&str>)> = preview
        .items
        .iter()
        .map(|i| (i.result, i.reason.as_deref()))
        .collect();
    assert_eq!(
        results,
        [
            (
                ImportItemResult::Rejected,
                Some("year must be 1900 or later")
            ),
            (
                ImportItemResult::Rejected,
                Some("year must be 1900 or later")
            ),
            (ImportItemResult::New, None),
            (ImportItemResult::New, None),
            (ImportItemResult::New, None),
        ]
    );
    let months: Vec<String> = preview
        .coverage_after
        .iter()
        .map(|c| c.month.to_string())
        .collect();
    assert_eq!(months, ["2026-12", "2028-01", "9999-12"]);

    // Stored, such a row changes no report until its day has come. Only the time of
    // the import and the evidence of the account are new.
    let content = |view: PersonalResponse| {
        let view = serde_json::to_value(view).unwrap();
        [
            "summary",
            "transactions",
            "review",
            "months",
            "subscriptions",
        ]
        .map(|k| view[k].clone())
    };
    let december = Some(Month::parse("2026-12").unwrap());
    let before = content(idb.get_spending_personal(T_MS, december).await.unwrap());
    assert!(before.iter().all(|block| !block.is_null()));
    let empty = ["2028-01", "9999-12"].map(|m| Some(Month::parse(m).unwrap()));
    import_at(
        &idb,
        T_MS,
        "dbs-savings",
        None,
        &[("01 Jan 2028", "D", "1.00"), ("31 Dec 9999", "C", "1.00")],
    )
    .await;
    let after = content(idb.get_spending_personal(T_MS, december).await.unwrap());
    assert_eq!(after, before, "a row of a later day is shown");
    for month in empty {
        let view = idb.get_spending_personal(T_MS, month).await.unwrap();
        assert!(view.transactions.is_empty(), "{month:?}");
    }
    const JAN_2028_MS: i64 = T_MS + 370 * 86_400_000;
    let view = idb
        .get_spending_personal(JAN_2028_MS, empty[0])
        .await
        .unwrap();
    let shown: Vec<&str> = view
        .transactions
        .iter()
        .map(|t| t.merchant.as_str())
        .collect();
    assert_eq!(shown, ["D"]);

    drop(idb);
    lock.release().await;
    db.drop_db().await;
}

/// The database itself refuses what the gateway could not read back or keep right.
#[tokio::test]
async fn review_round4_tables_refuse_early_dates_and_truncation() {
    let Some(base_url) = std::env::var("PENATIA_TEST_DATABASE_URL")
        .ok()
        .filter(|v| !v.is_empty())
    else {
        eprintln!("skipped: PENATIA_TEST_DATABASE_URL is not set");
        return;
    };
    let lock = RoleLock::acquire(&base_url).await;
    let db = TestDb::create("r4_tables").await.unwrap();
    let (_store, _) = db.connect_store().await;
    db.load_base().await;
    let owner = db.connect_owner().await;
    let refused = |sql: String| {
        let owner = &owner;
        async move {
            let e = owner.batch_execute(&sql).await.unwrap_err();
            let e = e.as_db_error().unwrap_or_else(|| panic!("{sql}: {e:?}"));
            (e.code().code().to_owned(), e.message().to_owned())
        }
    };

    for (day, accepted) in [("1899-12-31", false), ("1900-01-01", true)] {
        for sql in [
            format!(
                "INSERT INTO wealth.holding (id, account_id, name, class, ccy, liquid, kind, sort, opened_on)
                 SELECT 'old', id, 'Old', 'cash', 'SGD', true, 'manual', 99, '{day}' FROM wealth.account LIMIT 1"
            ),
            format!(
                "INSERT INTO activity.bill (id, starts_on, name, amount, ccy, interval, day_of_month)
                 VALUES ('old', '{day}', 'Old', 1, 'USD', 'monthly', 1)"
            ),
            format!(
                "INSERT INTO ledger.transaction (account, booked_on, amount, description, merchant, origin, fingerprint, created_at, updated_at)
                 VALUES ('dbs-savings', '{day}', -1, 'x', 'Old', 'csv', 'old', '2026-12-27Z', '2026-12-27Z')"
            ),
        ] {
            if accepted {
                owner.batch_execute(&sql).await.unwrap();
            } else {
                assert_eq!(refused(sql.clone()).await.0, "23514", "{sql}");
            }
        }
    }

    let count = "SELECT (SELECT count(*) FROM ledger.transaction) + (SELECT count(*) FROM ledger.import_batch)";
    let before: i64 = owner.query_one(count, &[]).await.unwrap().get(0);
    for table in ["transaction", "import_batch", "subscription_decision"] {
        let (code, message) = refused(format!("TRUNCATE ledger.{table} CASCADE")).await;
        assert_eq!(code, "22023", "{table}");
        assert_eq!(
            message, "invalid: delete ledger rows instead of truncating the table",
            "{table}"
        );
    }
    let after: i64 = owner.query_one(count, &[]).await.unwrap().get(0);
    assert_eq!(after, before);

    drop(owner);
    lock.release().await;
    db.drop_db().await;
}

/// Every write answers the review total that the pages show, also while a bank row
/// of a later day waits in the ledger.
#[tokio::test]
async fn review_round4_writes_and_pages_agree_on_the_review_total() {
    let Some(base_url) = std::env::var("PENATIA_TEST_DATABASE_URL")
        .ok()
        .filter(|v| !v.is_empty())
    else {
        eprintln!("skipped: PENATIA_TEST_DATABASE_URL is not set");
        return;
    };
    let lock = RoleLock::acquire(&base_url).await;
    let db = TestDb::create("r4_total").await.unwrap();
    let (_store, _) = db.connect_store().await;
    db.load_base().await;
    let idb = db.connect_insights().await;
    let ledger = Ledger { idb: &idb };
    let december = Month::parse("2026-12").unwrap();
    let agrees = |what: &'static str, total: i64| {
        let idb = &idb;
        async move {
            let page = idb.get_spending_personal(T_MS, Some(december)).await;
            let page = page.unwrap().review.total_all_months;
            assert_eq!(total, page, "{what}");
            let today = idb.get_today(T_MS).await.unwrap().review.unwrap().total;
            assert_eq!(total, today, "{what}: Today");
            page
        }
    };
    let before = ledger.december().await.review.total_all_months;

    // One uncategorised row of tomorrow, and one of today.
    let csv = csv_file(&[
        ("29 Dec 2026", "Unknown Tomorrow", "3.00"),
        ("28 Dec 2026", "Unknown Today", "4.00"),
    ]);
    let (account, name) = ("dbs-savings".to_owned(), "tomorrow.csv".to_owned());
    let params = ImportPreviewParams {
        account: account.clone(),
        name: name.clone(),
        period: None,
    };
    let preview = idb.preview_import(T_MS, params, csv.clone()).await.unwrap();
    let params = ImportCommitParams {
        account,
        name,
        period: None,
        sha256: preview.sha256,
        preview: preview.preview,
    };
    let done = idb
        .commit_import(T_MS, params, csv, allow_commit())
        .await
        .unwrap();
    let total = agrees("an import", done.review_total).await;
    assert_eq!(total, before + 1);

    let added = ledger.manual("Agree", "1.00", "2026-12-20").await;
    agrees("an entry", added.review_total).await;
    let id: i64 = added.tx.id.parse().unwrap();
    let patched = idb
        .patch_transaction(
            T_MS,
            id,
            PatchTransactionRequest {
                category: PatchField::Null,
                ..no_patch(added.tx.version)
            },
            allow_commit(),
        )
        .await
        .unwrap();
    assert_eq!(agrees("an edit", patched.review_total).await, total + 1);
    let request = SetCategoryRequest {
        category: "Dining".to_owned(),
        rule: false,
        expected_version: patched.tx.version,
        preview: None,
    };
    let set = idb
        .set_transaction_category(T_MS, id, request, allow_commit())
        .await
        .unwrap();
    assert_eq!(agrees("a category", set.review_total).await, total);
    let request = PutSubscriptionRequest {
        decision: SubscriptionAction::Dismissed,
    };
    let put = idb
        .put_subscription(T_MS, "SINGTEL", december, request, allow_commit())
        .await
        .unwrap();
    agrees("a subscription decision", put.review_total).await;
    let (entry, bank) = (ledger.row("116").await, ledger.row("117").await);
    let resolved = idb
        .resolve_duplicate(
            T_MS,
            116,
            ResolveDuplicateRequest {
                resolution: DuplicateResolution::Both,
                expected_version: entry.version,
                original_expected_version: bank.version,
            },
            allow_commit(),
        )
        .await
        .unwrap();
    agrees("a decided pair", resolved.review_total).await;

    drop(idb);
    lock.release().await;
    db.drop_db().await;
}

/// The tables take no day that the pages cannot show, at either end.
#[tokio::test]
async fn review_round5_tables_refuse_days_out_of_range() {
    let Some(base_url) = std::env::var("PENATIA_TEST_DATABASE_URL")
        .ok()
        .filter(|v| !v.is_empty())
    else {
        eprintln!("skipped: PENATIA_TEST_DATABASE_URL is not set");
        return;
    };
    let lock = RoleLock::acquire(&base_url).await;
    let db = TestDb::create("r5_dates").await.unwrap();
    let (_store, _) = db.connect_store().await;
    db.load_base().await;
    let owner = db.connect_owner().await;

    let statements = |n: usize, day: &str| {
        [
            format!(
                "INSERT INTO wealth.holding (id, account_id, name, class, ccy, liquid, kind, sort, opened_on)
                 SELECT 'edge-{n}', id, 'Edge', 'cash', 'SGD', true, 'manual', 99, '{day}' FROM wealth.account LIMIT 1"
            ),
            format!(
                "INSERT INTO activity.bill (id, starts_on, name, amount, ccy, interval, day_of_month)
                 VALUES ('edge-{n}', '{day}', 'Edge', 1, 'USD', 'monthly', 1)"
            ),
            format!(
                "INSERT INTO ledger.transaction (account, booked_on, amount, description, merchant, origin, fingerprint, created_at, updated_at)
                 VALUES ('dbs-savings', '{day}', -1, 'x', 'Edge', 'csv', 'edge-{n}', '2026-12-27Z', '2026-12-27Z')"
            ),
            format!(
                "INSERT INTO ledger.import_batch (account, file_sha256, parser, file_name, period_from, period_to, rows_new, rows_duplicate, rows_rejected, imported_at)
                 VALUES ('dbs-savings', sha256('edge-{n}'), 'dbs-v1', 'edge.csv', '{day}', '{day}', 0, 0, 0, '2026-12-27Z')"
            ),
            format!("UPDATE activity.source SET covered_through = '{day}' WHERE id = 'github'"),
        ]
    };
    for (n, (day, accepted)) in [
        ("1899-12-31", false),
        ("1900-01-01", true),
        ("9999-12-31", true),
        ("10000-01-01", false),
        ("infinity", false),
        ("-infinity", false),
    ]
    .into_iter()
    .enumerate()
    {
        for sql in statements(n, day) {
            let sql = format!("BEGIN; {sql}; ROLLBACK");
            match owner.batch_execute(&sql).await {
                Ok(()) => assert!(accepted, "{sql}"),
                Err(e) => {
                    owner.batch_execute("ROLLBACK").await.unwrap();
                    let code = e.as_db_error().unwrap().code().code().to_owned();
                    assert!(!accepted, "{sql}: {e:?}");
                    assert_eq!(code, "23514", "{sql}");
                }
            }
        }
    }

    drop(owner);
    lock.release().await;
    db.drop_db().await;
}

// ============================================================================
// 15. Review Round 6: previews at an instant, replaced values
// ============================================================================

/// 2027-01-02T01:00:00Z, the first day on which the row booked ahead counts.
const JANUARY_2_MS: i64 = T_MS + 5 * 86_400_000 - 12 * 60_000;

/// A preview of a rule shows what the reports of the same instant show: neither rows
/// recorded later nor rows booked after today.
#[tokio::test]
async fn review_round6_rule_previews_see_what_reports_see() {
    let Some(base_url) = std::env::var("PENATIA_TEST_DATABASE_URL")
        .ok()
        .filter(|v| !v.is_empty())
    else {
        eprintln!("skipped: PENATIA_TEST_DATABASE_URL is not set");
        return;
    };
    let lock = RoleLock::acquire(&base_url).await;
    let db = TestDb::create("r6_prev").await.unwrap();
    let (_store, _) = db.connect_store().await;
    db.load_base().await;
    let idb = db.connect_insights().await;

    let preview = |now_ms: i64| {
        let idb = &idb;
        async move {
            let seen = idb.preview_rule(now_ms, 93, "Dining").await.unwrap();
            let days: Vec<String> = seen.matches.iter().map(|t| t.day.to_string()).collect();
            (days, seen.preview)
        }
    };
    let at_first = preview(T_MS).await;
    assert_eq!(at_first.0.len(), 1);

    // Recorded a second later, for a day before today.
    let later = T_MS + 1_000;
    let row = [("20 Dec 2026", "SQ *KIOSK 5555", "3.45")];
    import_at(&idb, later, "dbs-savings", None, &row).await;
    assert_eq!(preview(T_MS).await, at_first, "a later import");
    let after_import = preview(later).await;
    assert_eq!(after_import.0.len(), 2);
    assert!(after_import.0.contains(&"2026-12-20".to_owned()));
    assert_ne!(after_import.1, at_first.1);

    // Recorded in time, for a day that has not come. An entry of today is its pair.
    let row = [
        ("29 Dec 2026", "SQ *KIOSK 6666", "4.45"),
        ("02 Jan 2027", "SQ *KIOSK 7777", "5.45"),
    ];
    let entry = Ledger { idb: &idb }
        .create(
            T_MS,
            "SQ *KIOSK 6666",
            "4.45",
            "2026-12-28",
            TxFlow::Spend,
            None,
            "",
        )
        .await
        .tx;
    let with_entry = preview(later).await;
    assert_eq!(with_entry.0.len(), 3);
    import_at(&idb, T_MS, "dbs-savings", None, &row).await;
    let ahead = preview(later).await;
    // The entry stands alone until the day of its bank row, as in the reports.
    assert_eq!(ahead.0, with_entry.0, "rows booked ahead");
    let january_1 = JANUARY_2_MS - 86_400_000;
    let days = preview(january_1).await.0;
    assert_eq!(days.len(), 3, "the bank row counts instead of its entry");
    assert!(days.contains(&"2026-12-29".to_owned()));
    let days = preview(JANUARY_2_MS).await.0;
    assert_eq!(days.len(), 4);
    assert_eq!(days[0], "2027-01-02");

    // A row that is not in the reports has no preview either.
    let owner = db.connect_owner().await;
    let id_of = |merchant: &'static str| {
        let owner = &owner;
        async move {
            let sql = "SELECT id FROM ledger.transaction WHERE merchant = $1 AND origin = 'csv'";
            let row = owner.query_one(sql, &[&merchant]).await.unwrap();
            row.get::<_, i64>(0)
        }
    };
    let ahead_id = id_of("SQ *KIOSK 7777").await;
    let later_id = id_of("SQ *KIOSK 5555").await;
    for (id, now_ms) in [(ahead_id, later), (later_id, T_MS)] {
        let refused = idb.preview_rule(now_ms, id, "Dining").await;
        assert!(matches!(refused, Err(InsightsError::NotFound(_))));
    }
    assert!(
        idb.preview_rule(JANUARY_2_MS, ahead_id, "Dining")
            .await
            .is_ok()
    );

    // Confirming checks the same rows: the import that the first preview left out
    // is a conflict, the rows booked ahead are none, and they are not touched.
    let confirm = |now_ms: i64, preview: String| {
        let idb = &idb;
        let req = SetCategoryRequest {
            category: "Dining".to_owned(),
            rule: true,
            expected_version: 1,
            preview: Some(preview),
        };
        async move {
            idb.set_transaction_category(now_ms, 93, req, allow_commit())
                .await
        }
    };
    let refused = confirm(later, at_first.1.clone()).await;
    assert!(matches!(refused, Err(InsightsError::PreviewChanged(_))));
    let done = confirm(later, ahead.1.clone()).await.unwrap();
    assert_eq!(done.rule_applied_to, 3);
    let waiting: i64 = owner
        .query_one(
            "SELECT count(*) FROM ledger.transaction
             WHERE merchant LIKE 'SQ *KIOSK%' AND category IS NULL AND booked_on > '2026-12-28'",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(waiting, 2);
    let entry_id: i64 = entry.id.parse().unwrap();
    let by: Option<String> = owner
        .query_one(
            "SELECT category_by FROM ledger.transaction WHERE id = $1",
            &[&entry_id],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(by.as_deref(), Some("rule"));

    drop((owner, idb));
    lock.release().await;
    db.drop_db().await;
}

/// The preview finds its rows by an index. It must find exactly the rows whose
/// upper-cased merchant contains the pattern, whatever the text.
#[tokio::test]
async fn review_round6_rule_previews_find_every_match() {
    let Some(base_url) = std::env::var("PENATIA_TEST_DATABASE_URL")
        .ok()
        .filter(|v| !v.is_empty())
    else {
        eprintln!("skipped: PENATIA_TEST_DATABASE_URL is not set");
        return;
    };
    let lock = RoleLock::acquire(&base_url).await;
    let db = TestDb::create("r6_match").await.unwrap();
    let (_store, _) = db.connect_store().await;
    let idb = db.connect_insights().await;
    let owner = db.connect_owner().await;

    // Texts of 1 to 12 characters over a small alphabet, so that many contain each
    // other, with a few long ones. The generator is fixed: the run repeats exactly.
    let alphabet: Vec<char> = "aAbB  7é漢ß*%_'".chars().collect();
    let mut state = 17_u64;
    let mut next = |below: usize| {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1);
        (state >> 33) as usize % below
    };
    let mut merchants: Vec<String> = Vec::new();
    while merchants.len() < 400 {
        let length = if merchants.len() % 50 == 0 {
            70
        } else {
            1 + next(12)
        };
        let text: String = (0..length)
            .map(|_| alphabet[next(alphabet.len())])
            .collect();
        if !text.trim().is_empty() {
            merchants.push(text.trim().to_owned());
        }
    }
    let waits: Vec<bool> = (0..merchants.len()).map(|_| next(4) != 0).collect();
    owner
        .execute(
            "INSERT INTO ledger.transaction
                 (id, account, booked_on, amount, description, merchant, category, category_by, origin, fingerprint, created_at, updated_at)
             SELECT n, 'dbs-savings', DATE '2026-01-01' + (n % 300)::int, -1, 'x', m,
                    CASE WHEN NOT w THEN 'Dining' END, CASE WHEN NOT w THEN 'manual' END, 'csv', 'm-' || n,
                    TIMESTAMPTZ '2026-12-27T00:00:00Z', TIMESTAMPTZ '2026-12-27T00:00:00Z'
             FROM unnest($1::text[], $2::bool[]) WITH ORDINALITY AS q(m, w, n)",
            &[&merchants, &waits],
        )
        .await
        .unwrap();

    let compare = |stage: &'static str| {
        let (idb, merchants, waits) = (&idb, &merchants, &waits);
        async move {
            let mut lengths = std::collections::BTreeSet::new();
            for target in (0..merchants.len()).step_by(7) {
                let seen = idb
                    .preview_rule(T_MS, target as i64 + 1, "Dining")
                    .await
                    .unwrap();
                let key = seen.pattern.to_uppercase();
                lengths.insert(key.chars().count().min(4));
                let mut found: Vec<usize> = seen
                    .matches
                    .iter()
                    .map(|t| t.id.parse::<usize>().unwrap() - 1)
                    .collect();
                found.sort_unstable();
                let expected: Vec<usize> = (0..merchants.len())
                    .filter(|&n| {
                        n != target && waits[n] && merchants[n].to_uppercase().contains(&key)
                    })
                    .collect();
                assert_eq!(found, expected, "{stage}: pattern {:?}", seen.pattern);
            }
            assert_eq!(lengths.into_iter().collect::<Vec<_>>(), [1, 2, 3, 4]);
        }
    };
    compare("queued").await;
    owner
        .execute("SELECT setval('ledger.transaction_id_seq', 1000)", &[])
        .await
        .unwrap();
    Ledger { idb: &idb }
        .manual("Settle", "1.00", "2026-12-02")
        .await;
    compare("prepared").await;

    drop((owner, idb));
    lock.release().await;
    db.drop_db().await;
}

// ============================================================================
// 16. Review Round 6: writes of any size within the time of a request
// ============================================================================

/// What the HTTP layer leaves for the work of one request. The gateway is built with
/// optimisation; a build without it gets twice the time for its slower code.
const REQUEST_WORK: std::time::Duration =
    std::time::Duration::from_millis(if cfg!(debug_assertions) { 7_500 } else { 3_750 });

/// The answer of one request, which must come within its time.
async fn in_time<T>(what: &str, work: impl Future<Output = Result<T, InsightsError>>) -> T {
    let started = std::time::Instant::now();
    let answer = tokio::time::timeout(REQUEST_WORK, work).await;
    println!("{what}: {:?}", started.elapsed());
    match answer {
        Ok(Ok(answer)) => answer,
        Ok(Err(e)) => panic!("{what}: {e:?}"),
        Err(_) => panic!("{what}: not done in {REQUEST_WORK:?}"),
    }
}

#[tokio::test]
async fn review_round6_a_rule_for_thousands_of_rows_is_applied() {
    apply_a_rule_for_thousands_of_rows("r6_rule", 0).await;
}

/// PostgreSQL keeps the plans of a trigger for the whole session. Those made for an
/// edit of one row must also serve a rule for thousands.
#[tokio::test]
async fn review_round7_a_rule_after_small_edits_is_applied() {
    apply_a_rule_for_thousands_of_rows("r7_rule", 12).await;
}

/// `edits` small edits come before the rule, on the same connection.
async fn apply_a_rule_for_thousands_of_rows(tag: &str, edits: usize) {
    let Some(base_url) = std::env::var("PENATIA_TEST_DATABASE_URL")
        .ok()
        .filter(|v| !v.is_empty())
    else {
        eprintln!("skipped: PENATIA_TEST_DATABASE_URL is not set");
        return;
    };
    let lock = RoleLock::acquire(&base_url).await;
    let db = TestDb::create(tag).await.unwrap();
    let (_store, _) = db.connect_store().await;
    db.load_base().await;
    let idb = db.connect_insights().await;
    let owner = db.connect_owner().await;

    const ROWS: i64 = 6_000;
    owner
        .execute(
            "INSERT INTO ledger.transaction
                 (id, account, booked_on, amount, description, merchant, origin, fingerprint, created_at, updated_at)
             SELECT 10000 + n, 'dbs-savings', DATE '2024-01-01' + (n % 1000)::int, -(1 + n / 100.0), 'x',
                    'Corner Shop ' || n % 700, 'csv', 'corner-' || n,
                    TIMESTAMPTZ '2026-12-27T00:00:00Z', TIMESTAMPTZ '2026-12-27T00:00:00Z'
             FROM generate_series(0::bigint, $1) n",
            &[&ROWS],
        )
        .await
        .unwrap();
    let ledger = Ledger { idb: &idb };
    let mut settle = ledger.manual("Settle", "1.00", "2026-12-02").await.tx;
    db.exec_owner("VACUUM ANALYZE").await;
    for n in 0..edits {
        let mut edit = no_patch(settle.version);
        edit.note = Some(format!("edit {n}"));
        if n % 3 == 2 {
            edit.category = if settle.category.is_some() {
                PatchField::Null
            } else {
                PatchField::Value("Dining".to_owned())
            };
        }
        settle = ledger.patch(&settle, edit).await;
    }

    let waiting = ledger.december().await.review.total_all_months;
    let seen = in_time("preview", idb.preview_rule(T_MS, 10_000, "Dining")).await;
    assert_eq!(seen.pattern, "Corner Shop");
    assert_eq!(seen.matches.len() as i64, ROWS);
    let req = SetCategoryRequest {
        category: "Dining".to_owned(),
        rule: true,
        expected_version: 1,
        preview: Some(seen.preview),
    };
    let write = idb.set_transaction_category(T_MS, 10_000, req, allow_commit());
    let done = in_time("a rule for 6,000 rows", write).await;
    assert_eq!(done.rule_applied_to, ROWS);
    assert_eq!(done.review_total, waiting - ROWS - 1);
    let row = owner
        .query_one(
            "SELECT count(*) FILTER (WHERE category_by = 'rule' AND rule_id IS NOT NULL),
                    count(*) FILTER (WHERE category_by = 'manual' AND rule_id IS NULL)
             FROM ledger.transaction
             WHERE id >= 10000 AND category = 'Dining' AND version = 2",
            &[],
        )
        .await
        .unwrap();
    assert_eq!((row.get::<_, i64>(0), row.get::<_, i64>(1)), (ROWS, 1));

    drop((owner, idb));
    lock.release().await;
    db.drop_db().await;
}

/// Contract §2.1: a CSV body has at most 1 MiB.
#[tokio::test]
async fn review_round6_a_file_of_one_mebibyte_is_imported() {
    let Some(base_url) = std::env::var("PENATIA_TEST_DATABASE_URL")
        .ok()
        .filter(|v| !v.is_empty())
    else {
        eprintln!("skipped: PENATIA_TEST_DATABASE_URL is not set");
        return;
    };
    let lock = RoleLock::acquire(&base_url).await;
    let db = TestDb::create("r6_file").await.unwrap();
    let (_store, _) = db.connect_store().await;
    db.load_base().await;
    let idb = db.connect_insights().await;
    let ledger = Ledger { idb: &idb };
    let entry = ledger
        .manual("Shop 7 Orchard", "1.07", "2026-01-08")
        .await
        .tx;
    // The planner now takes the emptied queue for empty, as it does in daily use.
    db.exec_owner("ANALYZE").await;

    // Every purchase at a merchant of its own, over a year.
    const LIMIT: usize = 1024 * 1024;
    let first = Day::parse("2026-01-01").unwrap();
    let mut csv = String::from("Transaction Date,Reference,Debit Amount,Credit Amount\n");
    let mut rows = 0_i64;
    loop {
        let day = first.add_days(rows % 360);
        let line = format!(
            "{day},Shop {rows} Orchard,{}.{:02},\n",
            1 + rows / 100,
            rows % 100
        );
        if csv.len() + line.len() > LIMIT {
            break;
        }
        csv.push_str(&line);
        rows += 1;
    }
    csv.push_str(&"\n".repeat(LIMIT - csv.len()));
    assert_eq!(csv.len(), LIMIT);
    let period = Some((first, Day::parse("2026-12-26").unwrap()));
    let params = ImportPreviewParams {
        account: "dbs-savings".to_owned(),
        name: "limit.csv".to_owned(),
        period,
    };
    let what = format!("preview of {rows} rows");
    let preview = in_time(
        &what,
        idb.preview_import(T_MS, params, csv.clone().into_bytes()),
    )
    .await;
    assert_eq!((preview.new, preview.rejected), (rows, 0));
    let matched = preview
        .items
        .iter()
        .filter(|i| i.manual_match.is_some())
        .collect::<Vec<_>>();
    assert_eq!(matched.len(), 1);
    assert_eq!(matched[0].manual_match.as_ref(), Some(&entry.id));
    let params = ImportCommitParams {
        account: "dbs-savings".to_owned(),
        name: "limit.csv".to_owned(),
        period,
        sha256: preview.sha256.clone(),
        preview: preview.preview.clone(),
    };
    // Another program may take the processor for a while. An import that comes too late
    // stores nothing and is asked for again, as the owner would; it has the same time.
    let owner = db.connect_owner().await;
    let mut attempt = 1;
    let done = loop {
        let started = std::time::Instant::now();
        let bytes = csv.clone().into_bytes();
        let write = idb.commit_import(T_MS, params.clone(), bytes, allow_commit());
        let answer = tokio::time::timeout(REQUEST_WORK, write).await;
        println!("the import, attempt {attempt}: {:?}", started.elapsed());
        match answer {
            Ok(Ok(done)) => break done,
            Err(_) | Ok(Err(InsightsError::Timeout(_))) if attempt < 3 => attempt += 1,
            Err(_) => panic!("the import: not done in {REQUEST_WORK:?}, three times"),
            Ok(Err(e)) => panic!("the import: {e:?}"),
        }
        // Whatever still runs in the database ends first.
        owner
            .batch_execute("BEGIN; SELECT id FROM ledger.state FOR UPDATE; COMMIT")
            .await
            .unwrap();
        let stored: i64 = owner
            .query_one(
                "SELECT count(*) FROM ledger.import_batch WHERE file_name = 'limit.csv'",
                &[],
            )
            .await
            .unwrap()
            .get(0);
        assert_eq!(stored, 0, "a late import stored something");
    };
    assert_eq!((done.rows_new, done.rows_duplicate), (rows, 0));

    // The rows have ascending ids in the order of the file, and the pages work.
    let ordered: bool = owner
        .query_one(
            "SELECT bool_and(split_part(merchant, ' ', 2)::int = id - (SELECT min(id) FROM ledger.transaction WHERE batch_id = $1))
             FROM ledger.transaction WHERE batch_id = $1",
            &[&done.batch_id.parse::<i64>().unwrap()],
        )
        .await
        .unwrap()
        .get(0);
    assert!(ordered);
    let november = Some(Month::parse("2026-11").unwrap());
    let view = in_time("Personal", idb.get_spending_personal(T_MS, november)).await;
    assert!(view.transactions.len() > 1_000);
    assert_eq!(view.review.total_all_months, done.review_total);

    drop((owner, idb));
    lock.release().await;
    db.drop_db().await;
}

/// A load by SQL queues what it touches. Every write judges a part of the queue, and
/// every answer is the same before, between and after.
#[tokio::test]
async fn review_round6_writes_work_through_a_long_queue() {
    let Some(base_url) = std::env::var("PENATIA_TEST_DATABASE_URL")
        .ok()
        .filter(|v| !v.is_empty())
    else {
        eprintln!("skipped: PENATIA_TEST_DATABASE_URL is not set");
        return;
    };
    let lock = RoleLock::acquire(&base_url).await;
    let db = TestDb::create("r6_queue").await.unwrap();
    let (_store, _) = db.connect_store().await;
    db.load_base().await;
    let idb = db.connect_insights().await;
    let owner = db.connect_owner().await;
    let ledger = Ledger { idb: &idb };
    ledger.manual("Settle", "1.00", "2026-12-02").await;

    // Merchants seen once and merchants charged for months, in two spellings.
    owner
        .batch_execute(
            "INSERT INTO ledger.transaction
                 (account, booked_on, amount, description, merchant, category, category_by, origin, fingerprint, created_at, updated_at)
             SELECT 'dbs-savings', DATE '2023-01-01' + n % 1300, -(1 + n / 100.0), 'x', 'Seen Once ' || n,
                    'Shopping', 'manual', 'csv', 'once-' || n, TIMESTAMPTZ '2026-12-27T00:00:00Z', TIMESTAMPTZ '2026-12-27T00:00:00Z'
             FROM generate_series(1, 32000) n
             UNION ALL
             SELECT 'dbs-savings', (DATE '2026-05-10' + make_interval(months => m))::date, -9.90, 'x',
                    CASE WHEN m % 2 = 0 THEN 'Plan ' ELSE 'PLAN  ' END || n,
                    CASE WHEN n % 2 = 0 THEN 'Subscriptions' ELSE 'Shopping' END, 'manual', 'csv', 'plan-' || m || '-' || n,
                    TIMESTAMPTZ '2026-12-27T00:00:00Z', TIMESTAMPTZ '2026-12-27T00:00:00Z'
             FROM generate_series(0, 6) m, generate_series(1, 100) n;
             ANALYZE",
        )
        .await
        .unwrap();
    let queued = || async {
        let sql = "SELECT count(*) FROM ledger.merchant_queue";
        owner.query_one(sql, &[]).await.unwrap().get::<_, i64>(0)
    };
    let december = Month::parse("2026-12").unwrap();
    let page = |stage: String| {
        let idb = &idb;
        async move {
            let read = idb.get_spending_personal(T_MS, Some(december));
            let view = in_time(&format!("Personal, {stage}"), read).await;
            serde_json::to_value(view).unwrap()
        }
    };
    let mut left = queued().await;
    assert!(left >= 16_000, "{left}");
    let before = page(format!("{left} queued")).await;
    let items = before["subscriptions"]["items"].as_array().unwrap();
    assert!(items.iter().any(|i| i["merchant_key"] == "PLAN 100"));

    let mut writes = 0;
    while left > 0 {
        let what = format!("a write with {left} queued");
        // Writes that change nothing, so that the page must stay the same.
        let req = PutSubscriptionRequest {
            decision: SubscriptionAction::Undo,
        };
        let write = idb.put_subscription(T_MS, "SINGTEL", december, req, allow_commit());
        let answer = in_time(&what, write).await;
        let block = serde_json::to_value(answer.subscriptions).unwrap();
        assert_eq!(block, before["subscriptions"], "{what}");
        let now = queued().await;
        assert!(now < left, "{what}: no progress");
        left = now;
        writes += 1;
        assert_eq!(page(format!("{left} queued")).await, before);
    }
    println!("the queue took {writes} writes");
    assert!(writes > 1, "one write judged everything");

    drop((owner, idb));
    lock.release().await;
    db.drop_db().await;
}

// ============================================================================
// 17. Review Round 6: a correction replaces the earlier value
// ============================================================================

fn holdings_of(view: &WealthResponse) -> impl Iterator<Item = &Holding> {
    view.accounts.iter().flat_map(|a| &a.holdings)
}

/// Every place of a wealth answer that a value reaches shows the same value.
fn assert_one_moment(view: &WealthResponse, what: &str) {
    let total = view.total.unwrap();
    let parts = Money::checked_sum(holdings_of(view).filter_map(|h| h.value)).unwrap();
    assert_eq!(parts, total, "{what}: the holdings and the total");
    let series = view.series.as_ref().unwrap();
    let last = series.values.last().copied().flatten();
    assert_eq!(last, Some(total), "{what}: the series and the total");
    let sgd = holdings_of(view).find(|h| h.id == "sgd").unwrap();
    let recorded = &sgd.history.iter().max_by_key(|e| e.day).unwrap().value;
    let shown = sgd.native_value.unwrap().to_wire();
    assert_eq!(*recorded, shown, "{what}: the history and the value");
    let mut offered = view.manual_holdings.iter();
    let offered = offered.find(|h| h.holding_id == "sgd").unwrap();
    let latest = offered.latest.as_ref().unwrap().amount.to_wire();
    assert_eq!(latest, shown, "{what}: the form and the value");
}

/// The contract keeps one row per day (§2.3 `POST /wealth/balances`: "it replaces that
/// day's value and rebuilds snapshots from `day` through today"; §3.3: the setters
/// "upsert" the row of `(subject, ccy, day, source)`, and a complete run of the
/// collector deletes "the source's observations and coverage for the day" and inserts
/// the new rows). So a report for an earlier moment shows the latest correction,
/// everywhere alike. A value for a day that had none was not known before it came.
#[tokio::test]
async fn review_round6_a_correction_replaces_the_value_in_every_report() {
    let Some(base_url) = std::env::var("PENATIA_TEST_DATABASE_URL")
        .ok()
        .filter(|v| !v.is_empty())
    else {
        eprintln!("skipped: PENATIA_TEST_DATABASE_URL is not set");
        return;
    };
    let lock = RoleLock::acquire(&base_url).await;
    let db = TestDb::create("r6_repl").await.unwrap();
    let (_store, _) = db.connect_store().await;
    db.load_base().await;
    let idb = db.connect_insights().await;

    const MINUTE: i64 = 60_000;
    let total = |at: i64, what: String| {
        let idb = &idb;
        async move {
            let view = idb
                .get_wealth(at, "30d", WealthCcy::Sgd, WealthScope::All)
                .await
                .unwrap();
            assert_one_moment(&view, &what);
            let today = idb.get_today(at).await.unwrap();
            let assets = serde_json::to_value(&today).unwrap()["assets"].clone();
            let shown = view.total.unwrap().to_wire();
            let trend = assets["trend"]["values"].as_array().unwrap();
            assert_eq!(trend.last().unwrap(), shown.as_str(), "{what}: Today");
            shown
        }
    };
    let record = |what: &'static str, at: i64, value: &'static str| {
        let (idb, db) = (&idb, &db);
        async move {
            let day = "2026-12-28".to_owned();
            match what {
                "balance" => {
                    let req = PostManualBalanceRequest {
                        holding_id: "sgd".to_owned(),
                        amount: value.to_owned(),
                        day,
                    };
                    let done = idb.set_manual_balance(at, req, allow_commit()).await;
                    done.map(drop).unwrap();
                }
                "price" => {
                    let req = PostManualPriceRequest {
                        holding_id: "qqq".to_owned(),
                        price: value.to_owned(),
                        day,
                    };
                    let done = idb.set_manual_price(at, req, allow_commit()).await;
                    done.map(drop).unwrap();
                }
                // As a run of the collector does it.
                _ => {
                    db.exec_owner(&format!(
                        "BEGIN;
                         DELETE FROM activity.observation WHERE source = 'fx' AND day = '2026-12-28';
                         INSERT INTO activity.observation (source, metric, entity, day, value, unit, estimated, fetched_at)
                         VALUES ('fx', 'rate', 'USD/SGD', '2026-12-28', {value}, 'SGD', false,
                                 TIMESTAMPTZ '1970-01-01T00:00:00Z' + {at} * INTERVAL '1 millisecond');
                         SELECT wealth.rebuild_snapshots(DATE '2026-12-28', DATE '2026-12-28');
                         COMMIT;"
                    ))
                    .await;
                }
            }
        }
    };

    let mut before = total(T_MS, "at first".to_owned()).await;
    for (what, first, second) in [
        ("balance", "100.00", "125.00"),
        ("price", "700", "800"),
        ("rate", "1.35", "1.55"),
    ] {
        record(what, T_MS - MINUTE, first).await;
        let known = total(T_MS, format!("{what}: known at T")).await;
        assert_ne!(known, before, "{what}: known at T");
        // Before the first value of the day came, there was none.
        let early = total(T_MS - 2 * MINUTE, format!("{what}: earlier")).await;
        assert_ne!(early, known, "{what}: not known two minutes earlier");
        record(what, T_MS + MINUTE, second).await;
        let now = total(T_MS + MINUTE, format!("{what}: corrected")).await;
        assert_ne!(now, known, "{what}: corrected");
        let at_t = total(T_MS, format!("{what}: at T, corrected later")).await;
        assert_eq!(at_t, now, "{what}: at T, corrected later");
        let still = total(T_MS - 2 * MINUTE, format!("{what}: earlier")).await;
        assert_eq!(still, early, "{what}: still not known two minutes earlier");
        before = now;
    }

    drop(idb);
    lock.release().await;
    db.drop_db().await;
}

/// Reads whose clock is behind the corrections that are written meanwhile. The live
/// check saw such a read fall back to the balance of an older day.
#[tokio::test]
async fn review_round6_reads_during_corrections_show_one_moment() {
    let Some(base_url) = std::env::var("PENATIA_TEST_DATABASE_URL")
        .ok()
        .filter(|v| !v.is_empty())
    else {
        eprintln!("skipped: PENATIA_TEST_DATABASE_URL is not set");
        return;
    };
    let lock = RoleLock::acquire(&base_url).await;
    let db = TestDb::create("r6_live").await.unwrap();
    let (_store, _) = db.connect_store().await;
    db.load_base().await;
    let idb = db.connect_insights().await;

    let correct = |n: i64| {
        let idb = &idb;
        async move {
            let req = PostManualBalanceRequest {
                holding_id: "sgd".to_owned(),
                amount: format!("{}.00", 5_000 + n),
                day: "2026-12-28".to_owned(),
            };
            let done = idb.set_manual_balance(T_MS + n, req, allow_commit()).await;
            done.map(drop).unwrap();
        }
    };
    correct(0).await;
    let done = std::sync::atomic::AtomicBool::new(false);
    let write = async {
        for n in 1..=60 {
            correct(n).await;
        }
        done.store(true, std::sync::atomic::Ordering::SeqCst);
    };
    let read = async {
        let (mut reads, mut last) = (0, 5_000);
        while !done.load(std::sync::atomic::Ordering::SeqCst) {
            let view = idb
                .get_wealth(T_MS, "30d", WealthCcy::Sgd, WealthScope::All)
                .await
                .unwrap();
            assert_one_moment(&view, "during corrections");
            let sgd = holdings_of(&view).find(|h| h.id == "sgd").unwrap();
            let shown = sgd.native_value.unwrap().cents() / 100;
            assert!((last..=5_060).contains(&shown), "{shown} after {last}");
            (reads, last) = (reads + 1, shown);
        }
        (reads, last)
    };
    let ((), (reads, last)) = tokio::join!(write, read);
    println!("{reads} reads during 60 corrections, the last one saw {last}");
    assert!(reads > 5 && last > 5_000);

    drop(idb);
    lock.release().await;
    db.drop_db().await;
}

// ============================================================================
// 17. Review Round 7
// ============================================================================

/// Equal purchases of one day are numbered within a file (Contract §2.3). The guide
/// therefore splits a file between two days: nothing may be lost then.
#[tokio::test]
async fn review_round7_a_file_split_between_days_keeps_equal_purchases() {
    let Some(base_url) = std::env::var("PENATIA_TEST_DATABASE_URL")
        .ok()
        .filter(|v| !v.is_empty())
    else {
        eprintln!("skipped: PENATIA_TEST_DATABASE_URL is not set");
        return;
    };
    let lock = RoleLock::acquire(&base_url).await;
    let db = TestDb::create("r7_split").await.unwrap();
    let (_store, _) = db.connect_store().await;
    let idb = db.connect_insights().await;

    let coffee = |day| (day, "Coffee", "1.00");
    let first = [coffee("01 Dec 2026"); 5];
    let second = [coffee("02 Dec 2026"); 2];
    let whole = [&first[..], &second[..]].concat();
    let new_in = |account: &'static str, rows: Vec<(&'static str, &'static str, &'static str)>| {
        let idb = &idb;
        async move { import_at(idb, T_MS, account, None, &rows).await.new }
    };
    assert_eq!(new_in("dbs-savings", whole).await, 7);
    let parts =
        new_in("dbs-cards", first.to_vec()).await + new_in("dbs-cards", second.to_vec()).await;
    assert_eq!(parts, 7, "split between two days");

    // Why the guide says so: a cut within a day repeats the numbers of the first part.
    let cut =
        new_in("other", first[..3].to_vec()).await + new_in("other", first[3..].to_vec()).await;
    assert_eq!(cut, 3);
    let guide = include_str!("../../../docs/insights.md");
    assert!(guide.contains("Split it only between two days"));

    drop(idb);
    lock.release().await;
    db.drop_db().await;
}
