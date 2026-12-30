//! Pinned HTTP tests, gate matrix, module ticket tests, redaction checks,
//! block-error isolation, and golden JSON manifest verification for Penatia
//! Insights (penatia#17, Contract §§2.1–2.4, §6.1, §8.1, §8.5, §8.7).
//!
//! Runs the REAL merged router (`penatia_app_http::router(app).merge(insights::router(state))`)
//! against the REAL `InsightsDb` on PostgreSQL at pinned clock T = 2026-12-28T01:12:00Z.
//!
//! Set `UPDATE_INSIGHTS_GOLDENS=1` to write/refresh `tests/golden/insights/`.

#[path = "golden/insights/manifest.rs"]
mod manifest;

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Method, Request, StatusCode, header};
use http_body_util::BodyExt;
use penatia_app_http::insights::{InsightsState, parse_canonical_origin};
use penatia_app_http::{App, Tokens};
use penatia_core::Core;
use penatia_core::grants::Scope;
use penatia_core::model::{Principal, Privilege};
use penatia_insights::dates::{Day, Month};
use penatia_insights::ports::{
    BoxFuture, CommitGate, ImportCommitParams, ImportPreviewParams, InsightsError, InsightsStore,
    OwnerHoldResult, OwnerLivePort,
};
use penatia_insights::types::{
    ActivityDayResponse, ActivityRepoResponse, ActivityResponse, CreateTransactionRequest,
    ImportCommitResponse, ImportPreview, PatchTransactionRequest, PersonalResponse,
    PostManualBalanceRequest, PostManualPriceRequest, PutSubscriptionRequest,
    PutSubscriptionResponse, ResolveDuplicateRequest, ResolveDuplicateResponse,
    RulePreviewResponse, SetCategoryRequest, SetCategoryResponse, SourcesResponse, TodayResponse,
    TransactionMutationResponse, WealthCcy, WealthMutationResponse, WealthResponse, WealthScope,
    WorkResponse,
};
use penatia_store::insights::tokio_postgres::{self, NoTls};
use penatia_store::insights::{InsightsDb, InsightsDbConfig};
use penatia_store::{DbConfig, Store};
use serde_json::{Value, json};
use tokio::sync::{Mutex as AsyncMutex, Notify};
use tower::ServiceExt;

use crate::manifest::{Manifest, ManifestEntry, ManifestRequest, canonical_query, entry_file_name};

const APP_PASSWORD: &str = "app' password";
const TELEMETRY_PASSWORD: &str = "telemetry-password";
const WEB_PASSWORD: &str = "test-insights-web";
const CONFIG_PASSWORD: &str = "test-insights-config";
const COLLECTOR_PASSWORD: &str = "test-insights-collector";
const ROLE_LOCK_KEY: i64 = 7_310_017;

/// Pinned clock T = 2026-12-28T01:12:00Z.
const T_MS: i64 = 1_798_420_320_000;

const ORIGIN: &str = "http://127.0.0.1:18080";
const HOST: &str = "127.0.0.1:18080";

const OWNER_TOKEN: &str = "tok-owner-secret-penatia-17";
const ADMIN2_TOKEN: &str = "tok-admin2-secret-penatia-17";
const READER_TOKEN: &str = "tok-reader-secret-penatia-17";
const AGENT_TOKEN: &str = "tok-agent-secret-penatia-17";

static DB_SEQ: AtomicU64 = AtomicU64::new(1);
static DIR_SEQ: AtomicU64 = AtomicU64::new(1);
static CONNECT_LOCK: AsyncMutex<()> = AsyncMutex::const_new(());

fn store_fixtures_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../penatia-store/tests/fixtures/insights")
}

fn read_store_fixture(rel: &str) -> String {
    let p = store_fixtures_dir().join(rel);
    std::fs::read_to_string(&p).unwrap_or_else(|e| panic!("read {}: {e}", p.display()))
}

fn read_store_fixture_bytes(rel: &str) -> Vec<u8> {
    let p = store_fixtures_dir().join(rel);
    std::fs::read(&p).unwrap_or_else(|e| panic!("read {}: {e}", p.display()))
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

struct RoleLock {
    client: tokio_postgres::Client,
    url: String,
    released: bool,
}

impl RoleLock {
    async fn acquire(base_url: &str) -> Self {
        let url = replace_db_name(base_url, "postgres");
        let (client, conn) = tokio_postgres::connect(&url, NoTls).await.unwrap();
        tokio::spawn(conn);
        client
            .execute("SELECT pg_advisory_lock($1)", &[&ROLE_LOCK_KEY])
            .await
            .unwrap();
        Self {
            client,
            url,
            released: false,
        }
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

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        let seq = DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "penatia-ins-http-{tag}-{}-{seq}",
            std::process::id()
        ));
        std::fs::create_dir_all(&path).unwrap();
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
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
        let db_name = format!("penatia_http_{tag}_{}_{seq}", std::process::id());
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

    async fn connect_owner(&self) -> tokio_postgres::Client {
        let (client, conn) = tokio_postgres::connect(&self.owner_url, NoTls)
            .await
            .unwrap();
        tokio::spawn(conn);
        client
    }

    async fn exec_owner(&self, sql: &str) {
        let c = self.connect_owner().await;
        c.batch_execute(sql).await.unwrap();
    }

    async fn connect_store(&self) -> Store {
        let _guard = CONNECT_LOCK.lock().await;
        let cfg = DbConfig {
            owner_url: self.owner_url.clone(),
            app_password: APP_PASSWORD.to_owned(),
            telemetry_password: TELEMETRY_PASSWORD.to_owned(),
        };
        for attempt in 0..8 {
            match Store::connect(&cfg).await {
                Ok((s, _)) => return s,
                Err(e)
                    if attempt < 7 && format!("{e:?}").contains("tuple concurrently updated") =>
                {
                    tokio::time::sleep(std::time::Duration::from_millis(50 * (attempt + 1))).await;
                }
                Err(e) => panic!("Store::connect failed: {e:?}"),
            }
        }
        unreachable!()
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

struct Harness {
    db: TestDb,
    store: Store,
    idb: InsightsDb,
    app: App,
    owner_id: i64,
    clock: Arc<AtomicI64>,
    router: Router,
}

impl Harness {
    async fn build(
        tag: &str,
        seed_base: bool,
        overlay: Option<&str>,
        private_dir: Option<PathBuf>,
        custom_store: Option<Arc<dyn InsightsStore>>,
    ) -> Option<Self> {
        let db = TestDb::create(tag).await?;
        let store = db.connect_store().await;
        if seed_base {
            db.exec_owner(&read_store_fixture("base.sql")).await;
        }
        if let Some(ov) = overlay {
            db.exec_owner(&read_store_fixture(&format!("overlays/{ov}.sql")))
                .await;
        }
        let idb = db.connect_insights().await;

        // Seed 4 principals into DB (app.principals + app.grants) and in-memory Core + Tokens
        let owner_digest = Tokens::digest(OWNER_TOKEN);
        let admin2_digest = Tokens::digest(ADMIN2_TOKEN);
        let reader_digest = Tokens::digest(READER_TOKEN);
        let agent_digest = Tokens::digest(AGENT_TOKEN);

        let owner_id = store
            .ensure_principal("user", "owner", &owner_digest)
            .await
            .unwrap();
        let admin2_id = store
            .ensure_principal("user", "admin2", &admin2_digest)
            .await
            .unwrap();
        let reader_id = store
            .ensure_principal("user", "reader", &reader_digest)
            .await
            .unwrap();
        let agent_id = store
            .ensure_principal("agent", "agent1", &agent_digest)
            .await
            .unwrap();

        let owner_p = Principal::User(owner_id);
        let admin2_p = Principal::User(admin2_id);
        let reader_p = Principal::User(reader_id);
        let agent_p = Principal::Agent(agent_id);

        store
            .ensure_grant_on_all(owner_id, Privilege::Admin)
            .await
            .unwrap();
        store
            .ensure_grant_on_all(admin2_id, Privilege::Admin)
            .await
            .unwrap();
        store
            .ensure_grant_on_all(reader_id, Privilege::View)
            .await
            .unwrap();
        store
            .ensure_grant_on_all(agent_id, Privilege::View)
            .await
            .unwrap();

        let mut core = Core::in_memory();
        core.grants_mut()
            .grant(owner_p.clone(), Scope::All, Privilege::Admin, None);
        core.grants_mut()
            .grant(admin2_p.clone(), Scope::All, Privilege::Admin, None);
        core.grants_mut()
            .grant(reader_p.clone(), Scope::All, Privilege::View, None);
        core.grants_mut()
            .grant(agent_p.clone(), Scope::All, Privilege::View, None);

        let mut tokens = Tokens::new();
        tokens.insert(OWNER_TOKEN, owner_p);
        tokens.insert(ADMIN2_TOKEN, admin2_p);
        tokens.insert(READER_TOKEN, reader_p);
        tokens.insert(AGENT_TOKEN, agent_p);

        let app = App {
            core: Arc::new(Mutex::new(core)),
            tokens: Arc::new(tokens),
            provision: None,
            catalog: Arc::new(HashMap::new()),
            dispatch: None,
            history: None,
            locations: None,
            updates: None,
            web: None,
        };

        let clock = Arc::new(AtomicI64::new(T_MS));
        let clk_clone = clock.clone();
        let db_port: Arc<dyn InsightsStore> = custom_store.unwrap_or_else(|| Arc::new(idb.clone()));
        let state = InsightsState::with_clock(
            app.clone(),
            Arc::new(store.clone()),
            db_port,
            owner_id,
            ORIGIN.to_owned(),
            private_dir,
            Arc::new(move || clk_clone.load(Ordering::SeqCst)),
        );
        let router =
            penatia_app_http::router(app.clone()).merge(penatia_app_http::insights::router(state));

        Some(Self {
            db,
            store,
            idb,
            app,
            owner_id,
            clock,
            router,
        })
    }

    async fn send(&self, req: Request<Body>) -> (StatusCode, HeaderMap, Vec<u8>) {
        let resp = self.router.clone().oneshot(req).await.unwrap();
        let status = resp.status();
        let headers = resp.headers().clone();
        let bytes = resp
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec();
        (status, headers, bytes)
    }

    fn owner_req(&self, method: Method, uri: &str) -> Request<Body> {
        let mut b = Request::builder()
            .method(method.clone())
            .uri(uri)
            .header(header::HOST, HOST)
            .header(header::AUTHORIZATION, format!("Bearer {OWNER_TOKEN}"));
        if method != Method::GET && method != Method::HEAD {
            b = b.header(header::ORIGIN, ORIGIN);
        }
        b.body(Body::empty()).unwrap()
    }

    fn owner_json(&self, method: Method, uri: &str, body: &Value) -> Request<Body> {
        Request::builder()
            .method(method)
            .uri(uri)
            .header(header::HOST, HOST)
            .header(header::ORIGIN, ORIGIN)
            .header(header::AUTHORIZATION, format!("Bearer {OWNER_TOKEN}"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(serde_json::to_vec(body).unwrap()))
            .unwrap()
    }

    fn owner_csv(&self, uri: &str, bytes: Vec<u8>) -> Request<Body> {
        Request::builder()
            .method(Method::POST)
            .uri(uri)
            .header(header::HOST, HOST)
            .header(header::ORIGIN, ORIGIN)
            .header(header::AUTHORIZATION, format!("Bearer {OWNER_TOKEN}"))
            .header(header::CONTENT_TYPE, "text/csv")
            .body(Body::from(bytes))
            .unwrap()
    }

    async fn teardown(self) {
        drop(self.router);
        drop(self.idb);
        drop(self.store);
        drop(self.app);
        self.db.drop_db().await;
    }
}

fn normalized_headers(h: &HeaderMap) -> BTreeMap<String, Vec<String>> {
    let mut map: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (k, v) in h {
        let name = k.as_str().to_ascii_lowercase();
        if name == "date" {
            continue;
        }
        map.entry(name)
            .or_default()
            .push(v.to_str().unwrap_or("<non-utf8>").to_owned());
    }
    map
}

fn assert_eq_fallback(
    actual: &(StatusCode, HeaderMap, Vec<u8>),
    fallback: &(StatusCode, HeaderMap, Vec<u8>),
    label: &str,
) {
    assert_eq!(actual.0, fallback.0, "{label}: status mismatch");
    assert_eq!(
        normalized_headers(&actual.1),
        normalized_headers(&fallback.1),
        "{label}: headers mismatch"
    );
    assert_eq!(actual.2, fallback.2, "{label}: body mismatch");
}

/// Every money and rate field of the read responses, by endpoint.
const MONEY_FIELDS: &[(&str, &[&str])] = &[
    ("ledger/rules/preview", &["matches[].amount"]),
    (
        "spending/personal",
        &[
            "categories[].matched",
            "categories[].previous",
            "categories[].spent",
            "review.items[].original.amount",
            "review.items[].tx.amount",
            "subscriptions.candidate.amount",
            "subscriptions.items[].amount",
            "subscriptions.items[].delta",
            "subscriptions.monthly_total",
            "summary.after_spending",
            "summary.budget",
            "summary.compared.current",
            "summary.compared.previous",
            "summary.income",
            "summary.income_recorded",
            "summary.later",
            "summary.spent",
            "transactions[].amount",
        ],
    ),
    (
        "spending/work",
        &[
            "daily.series[].values[]",
            "daily.total",
            "month.budget",
            "month.cost_per_merged_pr.amount",
            "month.fx.converted",
            "month.fx.rate",
            "month.left",
            "month.previous.amount",
            "month.projection.amount",
            "month.spent",
            "providers[].budget",
            "providers[].parts[].due.amount",
            "providers[].parts[].previous",
            "providers[].parts[].spent",
            "providers[].parts[].usage.value",
            "providers[].previous.amount",
            "providers[].projection",
            "providers[].spent",
        ],
    ),
    (
        "today",
        &[
            "assets.change_day.amount",
            "assets.change_month.amount",
            "assets.total",
            "assets.trend.values[]",
            "attention[].budget",
            "attention[].spent",
            "pace.personal.current.cumulative[]",
            "pace.personal.delta",
            "pace.personal.previous.cumulative[]",
            "pace.work.current.cumulative[]",
            "pace.work.delta",
            "pace.work.previous.cumulative[]",
            "personal.budget",
            "personal.compared.current",
            "personal.compared.previous",
            "personal.daily.values[]",
            "personal.later",
            "personal.spent",
            "work.budget",
            "work.spent",
            "work.trend.values[]",
        ],
    ),
    (
        "wealth",
        &[
            "accounts[].holdings[].cost",
            "accounts[].holdings[].history[].value",
            "accounts[].holdings[].last_good.unit_price",
            "accounts[].holdings[].native_value",
            "accounts[].holdings[].pl.amount",
            "accounts[].holdings[].quantity",
            "accounts[].holdings[].unit_price",
            "accounts[].holdings[].value",
            "accounts[].value",
            "allocation[].holdings[].value",
            "allocation[].value",
            "changes.day.amount",
            "changes.month.amount",
            "changes.year.amount",
            "excluded_illiquid",
            "fx.rate",
            "manual_holdings[].latest.amount",
            "other_ccy.total",
            "series.fx[]",
            "series.values[]",
            "total",
        ],
    ),
];

/// Assert that every value at `path` below `val` is a decimal string or null.
/// Returns how many such values the path reached.
fn assert_money_at(val: &Value, path: &str, label: &str) -> usize {
    if path.is_empty() {
        if val.is_null() {
            return 1;
        }
        let text = val
            .as_str()
            .unwrap_or_else(|| panic!("{label}: money must be a string or null, got {val}"));
        let digits = text.strip_prefix('-').unwrap_or(text);
        assert!(
            !digits.is_empty()
                && digits.split('.').count() <= 2
                && digits
                    .split('.')
                    .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit())),
            "{label}: not a plain decimal: {text}"
        );
        return 1;
    }
    if let Some(rest) = path.strip_prefix("[]") {
        let rest = rest.strip_prefix('.').unwrap_or(rest);
        return match val {
            Value::Null => 0,
            Value::Array(items) => items.iter().map(|v| assert_money_at(v, rest, label)).sum(),
            other => panic!("{label}: expected an array, got {other}"),
        };
    }
    let end = path.find(['.', '[']).unwrap_or(path.len());
    let (key, rest) = path.split_at(end);
    let rest = rest.strip_prefix('.').unwrap_or(rest);
    match val {
        Value::Null => 0,
        // Variants of one list, such as attention items, differ in their keys.
        Value::Object(map) => map.get(key).map_or(0, |v| assert_money_at(v, rest, label)),
        other => panic!("{label}: expected an object, got {other}"),
    }
}

/// Assert the type of every money field in `body`, the response of `path`.
fn assert_money_fields(body: &Value, path: &str, label: &str, seen: &mut BTreeMap<String, usize>) {
    let endpoint = path.trim_start_matches("/api/v1/insights/");
    for (_, fields) in MONEY_FIELDS.iter().filter(|(e, _)| *e == endpoint) {
        for field in *fields {
            let found = assert_money_at(body, field, &format!("{label} {field}"));
            *seen.entry(format!("{endpoint} {field}")).or_default() += found;
        }
    }
}

fn build_uri(path: &str, query: &str) -> String {
    if query.is_empty() {
        path.to_owned()
    } else {
        format!("{path}?{query}")
    }
}

// ============================================================================
// 1. Golden manifest replay & all 9 §8.5 Shared write scripts
// ============================================================================

#[tokio::test]
async fn golden_manifest_and_shared_write_scripts() {
    manifest::assert_check_values();

    let Some(base_url) = std::env::var("PENATIA_TEST_DATABASE_URL")
        .ok()
        .filter(|v| !v.is_empty())
    else {
        eprintln!("skipped: PENATIA_TEST_DATABASE_URL is not set");
        return;
    };
    let lock = RoleLock::acquire(&base_url).await;
    let update = std::env::var("UPDATE_INSIGHTS_GOLDENS").ok().as_deref() == Some("1");
    let root = manifest::golden_root();
    let existing_manifest = if update {
        None
    } else {
        Some(Manifest::load(&root))
    };

    let mut recorded_entries: Vec<ManifestEntry> = Vec::new();
    let mut recorded_bodies: BTreeMap<String, Value> = BTreeMap::new();
    let mut money_seen: BTreeMap<String, usize> = BTreeMap::new();

    // Helper closure to execute a GET, assert headers/money, and record or verify golden
    #[allow(clippy::too_many_arguments)]
    async fn check_get(
        h: &Harness,
        overlay: &str,
        path: &str,
        query_pairs: &[(&str, &str)],
        step: &str,
        existing_manifest: Option<&Manifest>,
        root: &Path,
        recorded_entries: &mut Vec<ManifestEntry>,
        recorded_bodies: &mut BTreeMap<String, Value>,
        money_seen: &mut BTreeMap<String, usize>,
    ) -> Value {
        let q = canonical_query(query_pairs);
        let uri = build_uri(path, &q);
        let (status, headers, bytes) = h.send(h.owner_req(Method::GET, &uri)).await;
        assert_eq!(status, StatusCode::OK, "GET {uri} ({overlay} {step})");
        assert_eq!(
            headers
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("no-store"),
            "Cache-Control must be no-store on {uri}"
        );
        let body: Value = serde_json::from_slice(&bytes)
            .unwrap_or_else(|e| panic!("invalid JSON from {uri}: {e}"));
        assert_money_fields(&body, path, &format!("{overlay}:{step}:{path}"), money_seen);

        let file = entry_file_name(overlay, "owner", "GET", path, &q, step);
        if let Some(m) = existing_manifest {
            let entry = m.find(overlay, "owner", "GET", path, &q, step);
            assert_eq!(entry.status, 200);
            assert_eq!(entry.file, file);
            let golden_raw = std::fs::read_to_string(root.join("bodies").join(&entry.file))
                .unwrap_or_else(|e| panic!("missing golden body {}: {e}", entry.file));
            let golden_val: Value = serde_json::from_str(&golden_raw).unwrap();
            assert_eq!(
                body, golden_val,
                "golden mismatch for ({overlay}, GET, {path}?{q}, step={step})"
            );
        }
        recorded_entries.push(ManifestEntry {
            overlay: overlay.to_owned(),
            role: "owner".to_owned(),
            method: "GET".to_owned(),
            path: path.to_owned(),
            query: q,
            step: step.to_owned(),
            request: ManifestRequest {
                content_type: None,
                body: None,
                body_file: None,
            },
            status: 200,
            file: file.clone(),
        });
        recorded_bodies.insert(file, body.clone());
        body
    }

    // --- A. Standalone GETs in `base` ---
    {
        let h = Harness::build("g_base", true, None, None, None)
            .await
            .unwrap();
        let base_gets: Vec<(&str, Vec<(&str, &str)>)> = vec![
            ("/api/v1/insights/sources", vec![]),
            ("/api/v1/insights/today", vec![]),
            ("/api/v1/insights/activity", vec![("range", "30d")]),
            ("/api/v1/insights/activity", vec![("range", "7d")]),
            ("/api/v1/insights/activity", vec![("range", "90d")]),
            ("/api/v1/insights/activity", vec![("range", "mtd")]),
            (
                "/api/v1/insights/activity",
                vec![("range", "30d"), ("repo", "fixture/penatia")],
            ),
            ("/api/v1/insights/activity/day", vec![("day", "2026-12-15")]),
            ("/api/v1/insights/activity/day", vec![("day", "2026-12-27")]),
            ("/api/v1/insights/activity/day", vec![("day", "2026-12-28")]),
            (
                "/api/v1/insights/activity/day",
                vec![("day", "2026-12-27"), ("repo", "fixture/penatia")],
            ),
            (
                "/api/v1/insights/activity/repo",
                vec![("range", "30d"), ("repo", "fixture/penatia")],
            ),
            (
                "/api/v1/insights/spending/work",
                vec![("fixed", "1"), ("range", "mtd")],
            ),
            (
                "/api/v1/insights/spending/work",
                vec![("fixed", "0"), ("range", "mtd")],
            ),
            (
                "/api/v1/insights/spending/work",
                vec![("fixed", "1"), ("range", "30d")],
            ),
            (
                "/api/v1/insights/spending/personal",
                vec![("month", "2026-12")],
            ),
            (
                "/api/v1/insights/spending/personal",
                vec![("month", "2026-11")],
            ),
            (
                "/api/v1/insights/spending/personal",
                vec![("month", "2026-10")],
            ),
            (
                "/api/v1/insights/wealth",
                vec![("ccy", "SGD"), ("range", "12m"), ("scope", "all")],
            ),
            (
                "/api/v1/insights/wealth",
                vec![("ccy", "SGD"), ("range", "12m"), ("scope", "liquid")],
            ),
            (
                "/api/v1/insights/wealth",
                vec![("ccy", "USD"), ("range", "12m"), ("scope", "all")],
            ),
        ];
        for (path, q) in &base_gets {
            let body = check_get(
                &h,
                "base",
                path,
                q,
                "",
                existing_manifest.as_ref(),
                &root,
                &mut recorded_entries,
                &mut recorded_bodies,
                &mut money_seen,
            )
            .await;
            // Independent literal assertions before freezing goldens (Finding 16):
            if *path == "/api/v1/insights/sources" {
                let srcs = body["sources"].as_array().unwrap();
                for sid in ["fx", "yahoo"] {
                    let s = srcs.iter().find(|x| x["id"] == sid).unwrap();
                    assert_ne!(
                        s["data_as_of"], s["last_success_at"],
                        "{sid} data_as_of must reflect market date (24 Dec), not fetch clock"
                    );
                }
            }
            if *path == "/api/v1/insights/spending/personal" && q == &[("month", "2026-12")] {
                let txs = body["transactions"].as_array().unwrap();
                let sal = txs.iter().find(|t| t["id"] == "113").unwrap();
                assert_eq!(
                    sal["counted"], true,
                    "Salary must have counted: true (§2.3)"
                );
                assert_eq!(sal["category_source"]["by"], "rule");
                assert_eq!(sal["category_source"]["pattern"], "SALARY");
                let card = txs.iter().find(|t| t["id"] == "112").unwrap();
                assert_eq!(card["counted"], false);
                assert_eq!(card["category_source"]["by"], "rule");
                assert_eq!(card["category_source"]["pattern"], "CARD REPAYMENT");
                let anth = txs.iter().find(|t| t["id"] == "102").unwrap();
                assert_eq!(anth["counted"], false);
                assert_eq!(anth["category_source"]["by"], "rule");
                assert_eq!(anth["category_source"]["pattern"], "ANTHROPIC");
            }
        }
        h.teardown().await;
    }

    // --- B. Standalone GETs across all 18 §8.7 server overlays ---
    type QuerySpec = (&'static str, Vec<(&'static str, &'static str)>);
    let overlay_specs: Vec<(&str, Vec<QuerySpec>)> = vec![
        (
            "stale-aws",
            vec![
                ("/api/v1/insights/sources", vec![]),
                ("/api/v1/insights/today", vec![]),
                (
                    "/api/v1/insights/spending/work",
                    vec![("fixed", "1"), ("range", "mtd")],
                ),
            ],
        ),
        (
            "error-openai",
            vec![
                ("/api/v1/insights/sources", vec![]),
                ("/api/v1/insights/today", vec![]),
                (
                    "/api/v1/insights/spending/work",
                    vec![("fixed", "1"), ("range", "mtd")],
                ),
            ],
        ),
        (
            "unset-openrouter",
            vec![
                ("/api/v1/insights/sources", vec![]),
                ("/api/v1/insights/today", vec![]),
                (
                    "/api/v1/insights/spending/work",
                    vec![("fixed", "1"), ("range", "mtd")],
                ),
            ],
        ),
        (
            "awaiting-fixed",
            vec![
                ("/api/v1/insights/sources", vec![]),
                ("/api/v1/insights/today", vec![]),
                (
                    "/api/v1/insights/spending/work",
                    vec![("fixed", "1"), ("range", "mtd")],
                ),
            ],
        ),
        (
            "partial-qqq",
            vec![
                ("/api/v1/insights/sources", vec![]),
                ("/api/v1/insights/today", vec![]),
                (
                    "/api/v1/insights/wealth",
                    vec![("ccy", "SGD"), ("range", "12m"), ("scope", "all")],
                ),
            ],
        ),
        (
            "no-github",
            vec![
                ("/api/v1/insights/sources", vec![]),
                ("/api/v1/insights/today", vec![]),
                ("/api/v1/insights/activity", vec![("range", "30d")]),
                (
                    "/api/v1/insights/spending/work",
                    vec![("fixed", "1"), ("range", "mtd")],
                ),
            ],
        ),
        (
            "no-prs",
            vec![
                ("/api/v1/insights/activity", vec![("range", "30d")]),
                (
                    "/api/v1/insights/spending/work",
                    vec![("fixed", "1"), ("range", "mtd")],
                ),
            ],
        ),
        (
            "pr-earlier",
            vec![("/api/v1/insights/activity", vec![("range", "7d")])],
        ),
        (
            "ci-mixed",
            vec![
                ("/api/v1/insights/today", vec![]),
                ("/api/v1/insights/activity", vec![("range", "30d")]),
            ],
        ),
        (
            "no-csv",
            vec![
                ("/api/v1/insights/sources", vec![]),
                ("/api/v1/insights/today", vec![]),
                (
                    "/api/v1/insights/spending/personal",
                    vec![("month", "2026-12")],
                ),
            ],
        ),
        (
            "empty-db",
            vec![
                ("/api/v1/insights/sources", vec![]),
                ("/api/v1/insights/today", vec![]),
                ("/api/v1/insights/activity", vec![("range", "30d")]),
                (
                    "/api/v1/insights/spending/work",
                    vec![("fixed", "1"), ("range", "mtd")],
                ),
                (
                    "/api/v1/insights/spending/personal",
                    vec![("month", "2026-12")],
                ),
                (
                    "/api/v1/insights/wealth",
                    vec![("ccy", "SGD"), ("range", "12m"), ("scope", "all")],
                ),
            ],
        ),
        (
            "awaiting-github",
            vec![
                ("/api/v1/insights/sources", vec![]),
                ("/api/v1/insights/today", vec![]),
                ("/api/v1/insights/activity", vec![("range", "30d")]),
            ],
        ),
        (
            "first-failure",
            vec![
                ("/api/v1/insights/sources", vec![]),
                ("/api/v1/insights/today", vec![]),
                ("/api/v1/insights/activity", vec![("range", "30d")]),
            ],
        ),
        (
            "new-repo",
            vec![
                ("/api/v1/insights/today", vec![]),
                ("/api/v1/insights/activity", vec![("range", "30d")]),
                (
                    "/api/v1/insights/spending/work",
                    vec![("fixed", "1"), ("range", "mtd")],
                ),
            ],
        ),
        (
            "partial-search",
            vec![
                ("/api/v1/insights/sources", vec![]),
                ("/api/v1/insights/today", vec![]),
                ("/api/v1/insights/activity", vec![("range", "7d")]),
                (
                    "/api/v1/insights/spending/work",
                    vec![("fixed", "1"), ("range", "mtd")],
                ),
            ],
        ),
        (
            "missing-usage",
            vec![(
                "/api/v1/insights/spending/work",
                vec![("fixed", "1"), ("range", "mtd")],
            )],
        ),
        (
            "gap-day",
            vec![(
                "/api/v1/insights/spending/work",
                vec![("fixed", "1"), ("range", "mtd")],
            )],
        ),
        (
            "clear",
            vec![
                ("/api/v1/insights/sources", vec![]),
                ("/api/v1/insights/today", vec![]),
            ],
        ),
    ];

    for (idx, (ov_name, gets)) in overlay_specs.iter().enumerate() {
        let h = Harness::build(&format!("g_ov{idx}"), true, Some(ov_name), None, None)
            .await
            .unwrap();
        for (path, q) in gets {
            let body = check_get(
                &h,
                ov_name,
                path,
                q,
                "",
                existing_manifest.as_ref(),
                &root,
                &mut recorded_entries,
                &mut recorded_bodies,
                &mut money_seen,
            )
            .await;
            // Independent literal assertions for Round 1 findings (Finding 16, Fable 9, Orchestrator 1)
            if *ov_name == "stale-aws" && *path == "/api/v1/insights/today" {
                let aws_att = body["attention"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|a| a["key"] == "source:aws")
                    .expect("stale-aws must have source:aws attention");
                assert_eq!(aws_att["reason"], "stale");
                assert_eq!(aws_att["from"], "2026-12-27");
                assert_eq!(aws_att["to"], "2026-12-28");
            }
            if matches!(*ov_name, "unset-openrouter" | "awaiting-fixed")
                && *path == "/api/v1/insights/today"
            {
                assert!(
                    body["pace"]["work"].is_object(),
                    "{ov_name} must preserve pace.work when Work spend was measured"
                );
                assert!(body["pace"]["work"]["delta"].is_null());
            }
            if *ov_name == "new-repo" && *path == "/api/v1/insights/today" {
                let gh_src = body["sources"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|s| s["id"] == "github")
                    .unwrap();
                assert_eq!(gh_src["status"], "current");
                let gh_att = body["attention"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|a| a["key"] == "source:github")
                    .expect("new-repo Today must include source:github attention pointer");
                assert_eq!(gh_att["level"], "warn");
                assert_eq!(gh_att["reason"], "incomplete");
                assert_eq!(gh_att["from"], "2026-12-22");
                assert_eq!(gh_att["to"], "2026-12-28");
            }
            if matches!(*ov_name, "new-repo" | "partial-search")
                && *path == "/api/v1/insights/spending/work"
            {
                assert_eq!(
                    body["month"]["cost_per_merged_pr"],
                    json!({ "amount": null, "merged_prs": null, "reason": "incomplete" }),
                    "{ov_name} Work cost_per_merged_pr must be incomplete"
                );
            }
        }
        h.teardown().await;
    }

    // --- C. All 9 §8.5 Shared write scripts (18 shared GETs recorded as goldens) ---
    let p_path = "/api/v1/insights/spending/personal";
    let p_q = [("month", "2026-12")];
    let w_path = "/api/v1/insights/wealth";
    let w_q = [("ccy", "SGD"), ("range", "12m"), ("scope", "all")];

    // 1. a09-success
    {
        let h = Harness::build("s_a09", true, None, None, None)
            .await
            .unwrap();
        check_get(
            &h,
            "base",
            p_path,
            &p_q,
            "a09-success/001",
            existing_manifest.as_ref(),
            &root,
            &mut recorded_entries,
            &mut recorded_bodies,
            &mut money_seen,
        )
        .await;
        let body = json!({
            "client_id": "00000000-0000-4000-8000-000000000009",
            "merchant": "Toast Box",
            "amount": "6.40",
            "day": "2026-12-28",
            "flow": "spend",
            "category": null,
            "note": "",
            "account": "dbs-savings"
        });
        let (st, _, raw) = h
            .send(h.owner_json(Method::POST, "/api/v1/insights/ledger/transactions", &body))
            .await;
        assert_eq!(st, StatusCode::CREATED);
        let wv: Value = serde_json::from_slice(&raw).unwrap();
        assert_eq!(wv["tx"]["id"], "1001");
        assert_eq!(wv["tx"]["version"], 1);
        assert_eq!(wv["tx"]["description"], "Toast Box");
        assert_eq!(wv["possible_duplicate"], false);

        let after = check_get(
            &h,
            "base",
            p_path,
            &p_q,
            "a09-success/003",
            existing_manifest.as_ref(),
            &root,
            &mut recorded_entries,
            &mut recorded_bodies,
            &mut money_seen,
        )
        .await;
        assert_eq!(after["summary"]["spent"], "2072.65");
        assert_eq!(after["summary"]["later"], "6.40");
        assert_eq!(after["review"]["total_all_months"], 7);
        h.teardown().await;
    }

    // 2. retry-add
    {
        let h = Harness::build("s_rtry", true, None, None, None)
            .await
            .unwrap();
        let create_body = json!({
            "client_id": "00000000-0000-4000-8000-000000000019",
            "merchant": "Toast Box",
            "amount": "6.40",
            "day": "2026-12-28",
            "flow": "spend",
            "category": null,
            "note": "",
            "account": "dbs-savings"
        });
        let (st1, _, _) = h
            .send(h.owner_json(
                Method::POST,
                "/api/v1/insights/ledger/transactions",
                &create_body,
            ))
            .await;
        assert_eq!(st1, StatusCode::CREATED);

        let (st2, _, raw2) = h
            .send(h.owner_json(
                Method::PATCH,
                "/api/v1/insights/ledger/transactions/1001",
                &json!({"expected_version": 1, "note": "Breakfast"}),
            ))
            .await;
        assert_eq!(st2, StatusCode::OK);
        let p2: Value = serde_json::from_slice(&raw2).unwrap();
        assert_eq!(p2["tx"]["version"], 2);
        assert_eq!(p2["tx"]["note"], "Breakfast");

        let (st3, _, raw3) = h
            .send(h.owner_json(
                Method::POST,
                "/api/v1/insights/ledger/transactions",
                &create_body,
            ))
            .await;
        assert_eq!(st3, StatusCode::OK);
        let p3: Value = serde_json::from_slice(&raw3).unwrap();
        assert_eq!(p3["tx"]["id"], "1001");
        assert_eq!(p3["tx"]["version"], 2);
        assert_eq!(p3["tx"]["note"], "Breakfast");

        let after = check_get(
            &h,
            "base",
            p_path,
            &p_q,
            "retry-add/004",
            existing_manifest.as_ref(),
            &root,
            &mut recorded_entries,
            &mut recorded_bodies,
            &mut money_seen,
        )
        .await;
        assert_eq!(after["summary"]["spent"], "2072.65");
        h.teardown().await;
    }

    // 3. a10-success
    {
        let h = Harness::build("s_a10", true, None, None, None)
            .await
            .unwrap();
        check_get(
            &h,
            "base",
            p_path,
            &p_q,
            "a10-success/001",
            existing_manifest.as_ref(),
            &root,
            &mut recorded_entries,
            &mut recorded_bodies,
            &mut money_seen,
        )
        .await;
        let (st, _, raw) = h
            .send(h.owner_json(
                Method::PATCH,
                "/api/v1/insights/ledger/transactions/108",
                &json!({"expected_version": 1, "note": "Gift"}),
            ))
            .await;
        assert_eq!(st, StatusCode::OK);
        let v: Value = serde_json::from_slice(&raw).unwrap();
        assert_eq!(v["tx"]["version"], 2);
        assert_eq!(v["tx"]["note"], "Gift");
        check_get(
            &h,
            "base",
            p_path,
            &p_q,
            "a10-success/003",
            existing_manifest.as_ref(),
            &root,
            &mut recorded_entries,
            &mut recorded_bodies,
            &mut money_seen,
        )
        .await;
        h.teardown().await;
    }

    // 4. a11-success
    {
        let h = Harness::build("s_a11", true, None, None, None)
            .await
            .unwrap();
        check_get(
            &h,
            "base",
            p_path,
            &p_q,
            "a11-success/001",
            existing_manifest.as_ref(),
            &root,
            &mut recorded_entries,
            &mut recorded_bodies,
            &mut money_seen,
        )
        .await;
        let prev = check_get(
            &h,
            "base",
            "/api/v1/insights/ledger/rules/preview",
            &[("category", "Dining"), ("transaction_id", "93")],
            "a11-success/002",
            existing_manifest.as_ref(),
            &root,
            &mut recorded_entries,
            &mut recorded_bodies,
            &mut money_seen,
        )
        .await;
        assert_eq!(prev["pattern"], "SQ *KIOSK");
        assert_eq!(
            prev["preview"],
            "b6007eb82d0cacd878b74ecd76f3ff6ddeadbe40467c2ec7d1e78f2e63b04d24"
        );
        let preview_str = prev["preview"].as_str().unwrap().to_owned();

        let (st, _, raw) = h
            .send(h.owner_json(
                Method::POST,
                "/api/v1/insights/ledger/transactions/93/category",
                &json!({
                    "category": "Dining",
                    "rule": true,
                    "expected_version": 1,
                    "preview": preview_str
                }),
            ))
            .await;
        assert_eq!(st, StatusCode::OK);
        let resp: Value = serde_json::from_slice(&raw).unwrap();
        assert_eq!(resp["tx"]["version"], 2);
        assert_eq!(resp["rule_applied_to"], 1);
        assert_eq!(resp["review_total"], 4);

        let after = check_get(
            &h,
            "base",
            p_path,
            &p_q,
            "a11-success/004",
            existing_manifest.as_ref(),
            &root,
            &mut recorded_entries,
            &mut recorded_bodies,
            &mut money_seen,
        )
        .await;
        assert_eq!(after["review"]["total_all_months"], 4);
        h.teardown().await;
    }

    // 5. a12-success
    {
        let h = Harness::build("s_a12", true, None, None, None)
            .await
            .unwrap();
        check_get(
            &h,
            "base",
            p_path,
            &p_q,
            "a12-success/001",
            existing_manifest.as_ref(),
            &root,
            &mut recorded_entries,
            &mut recorded_bodies,
            &mut money_seen,
        )
        .await;
        let (st, _, raw) = h
            .send(h.owner_json(
                Method::POST,
                "/api/v1/insights/ledger/transactions/116/duplicate",
                &json!({
                    "resolution": "same",
                    "expected_version": 1,
                    "original_expected_version": 1
                }),
            ))
            .await;
        assert_eq!(st, StatusCode::OK);
        let v: Value = serde_json::from_slice(&raw).unwrap();
        assert_eq!(v["review_total"], 5);
        let after = check_get(
            &h,
            "base",
            p_path,
            &p_q,
            "a12-success/003",
            existing_manifest.as_ref(),
            &root,
            &mut recorded_entries,
            &mut recorded_bodies,
            &mut money_seen,
        )
        .await;
        assert_eq!(after["summary"]["spent"], "2066.25");
        assert_eq!(after["review"]["total_all_months"], 5);
        h.teardown().await;
    }

    // 6. a13-success
    {
        let h = Harness::build("s_a13", true, None, None, None)
            .await
            .unwrap();
        check_get(
            &h,
            "base",
            p_path,
            &p_q,
            "a13-success/001",
            existing_manifest.as_ref(),
            &root,
            &mut recorded_entries,
            &mut recorded_bodies,
            &mut money_seen,
        )
        .await;
        let (st, _, raw) = h
            .send(h.owner_json(
                Method::PUT,
                "/api/v1/insights/ledger/subscriptions/SIMPLY%20FITNESS?month=2026-12",
                &json!({"decision": "confirmed"}),
            ))
            .await;
        assert_eq!(st, StatusCode::OK);
        let v: Value = serde_json::from_slice(&raw).unwrap();
        assert_eq!(v["subscriptions"]["monthly_total"], "122.78");
        assert_eq!(v["subscriptions"]["candidate"]["merchant_key"], "SINGTEL");
        check_get(
            &h,
            "base",
            p_path,
            &p_q,
            "a13-success/003",
            existing_manifest.as_ref(),
            &root,
            &mut recorded_entries,
            &mut recorded_bodies,
            &mut money_seen,
        )
        .await;
        h.teardown().await;
    }

    // 7. a15-success
    {
        let h = Harness::build("s_a15", true, None, None, None)
            .await
            .unwrap();
        check_get(
            &h,
            "base",
            p_path,
            &p_q,
            "a15-success/001",
            existing_manifest.as_ref(),
            &root,
            &mut recorded_entries,
            &mut recorded_bodies,
            &mut money_seen,
        )
        .await;
        let csv_bytes = read_store_fixture_bytes("dbs-savings-dec-clean.csv");
        assert_eq!(csv_bytes.len(), 411);
        let pv_uri = "/api/v1/insights/ledger/imports/preview?account=dbs-savings&name=dbs-savings-dec-clean.csv&period_from=2026-12-24&period_to=2026-12-28";
        let (st_pv, _, raw_pv) = h.send(h.owner_csv(pv_uri, csv_bytes.clone())).await;
        assert_eq!(st_pv, StatusCode::OK);
        let pv: Value = serde_json::from_slice(&raw_pv).unwrap();
        assert_eq!(
            pv["sha256"],
            "6a24d7ea15ccb32ecda34552dc320edb3e31259e84a280530f982b8f90363d02"
        );
        assert_eq!(
            pv["preview"],
            "7d8017c6c92a667aba1109f984efddffd547416c842851ee57d09d8a31f2ec7a"
        );
        let sha = pv["sha256"].as_str().unwrap();
        let prev = pv["preview"].as_str().unwrap();

        let cm_uri = format!(
            "/api/v1/insights/ledger/imports?account=dbs-savings&name=dbs-savings-dec-clean.csv&period_from=2026-12-24&period_to=2026-12-28&preview={prev}&sha256={sha}"
        );
        let (st_cm, _, raw_cm) = h.send(h.owner_csv(&cm_uri, csv_bytes)).await;
        assert_eq!(st_cm, StatusCode::CREATED);
        let cm: Value = serde_json::from_slice(&raw_cm).unwrap();
        assert_eq!(cm["rows_new"], 3);
        assert_eq!(cm["rows_duplicate"], 5);
        assert_eq!(cm["rows_rejected"], 0);
        assert_eq!(cm["period_certified"], true);

        let after = check_get(
            &h,
            "base",
            p_path,
            &p_q,
            "a15-success/004",
            existing_manifest.as_ref(),
            &root,
            &mut recorded_entries,
            &mut recorded_bodies,
            &mut money_seen,
        )
        .await;
        assert_eq!(after["summary"]["spent"], "2122.15");
        assert_eq!(after["summary"]["income"], "7200.00");
        assert_eq!(after["summary"]["after_spending"], "5077.85");
        assert_eq!(after["review"]["total_all_months"], 7);
        // Verify ids 1001..1003 in file order: SHOPEE SG, Grab ride, Ya Kun Kaya Toast
        let txs = after["transactions"].as_array().unwrap();
        let by_id = |id: &str| {
            txs.iter()
                .find(|t| t["id"] == id)
                .unwrap_or_else(|| panic!("missing tx id {id}"))
        };
        assert_eq!(by_id("1001")["merchant"], "SHOPEE SG");
        assert_eq!(by_id("1002")["merchant"], "Grab ride");
        assert_eq!(by_id("1003")["merchant"], "Ya Kun Kaya Toast");
        h.teardown().await;
    }

    // 8. a17-success
    {
        let h = Harness::build("s_a17", true, None, None, None)
            .await
            .unwrap();
        check_get(
            &h,
            "base",
            w_path,
            &w_q,
            "a17-success/001",
            existing_manifest.as_ref(),
            &root,
            &mut recorded_entries,
            &mut recorded_bodies,
            &mut money_seen,
        )
        .await;
        let (st, _, _) = h
            .send(h.owner_json(
                Method::POST,
                "/api/v1/insights/wealth/balances",
                &json!({"holding_id": "cpf", "amount": "52000.00", "day": "2026-12-28"}),
            ))
            .await;
        assert_eq!(st, StatusCode::OK);
        let after = check_get(
            &h,
            "base",
            w_path,
            &w_q,
            "a17-success/003",
            existing_manifest.as_ref(),
            &root,
            &mut recorded_entries,
            &mut recorded_bodies,
            &mut money_seen,
        )
        .await;
        assert_eq!(after["total"], "299179.55");
        h.teardown().await;
    }

    // 9. a18-success (overlay partial-qqq)
    {
        let h = Harness::build("s_a18", true, Some("partial-qqq"), None, None)
            .await
            .unwrap();
        check_get(
            &h,
            "partial-qqq",
            w_path,
            &w_q,
            "a18-success/001",
            existing_manifest.as_ref(),
            &root,
            &mut recorded_entries,
            &mut recorded_bodies,
            &mut money_seen,
        )
        .await;
        let (st, _, _) = h
            .send(h.owner_json(
                Method::POST,
                "/api/v1/insights/wealth/prices",
                &json!({"holding_id": "qqq", "price": "677.26", "day": "2026-12-28"}),
            ))
            .await;
        assert_eq!(st, StatusCode::OK);
        let after = check_get(
            &h,
            "partial-qqq",
            w_path,
            &w_q,
            "a18-success/003",
            existing_manifest.as_ref(),
            &root,
            &mut recorded_entries,
            &mut recorded_bodies,
            &mut money_seen,
        )
        .await;
        assert_eq!(after["total"], "298179.55");
        assert_eq!(after["partial"], false);
        h.teardown().await;
    }

    // Every listed money field was reached, so no path is misspelt. No recording has
    // a bill still due; the storage tests cover its amount.
    let unseen: Vec<_> = money_seen
        .iter()
        .filter(|(field, n)| {
            **n == 0 && field.as_str() != "spending/work providers[].parts[].due.amount"
        })
        .collect();
    assert!(unseen.is_empty(), "money fields never seen: {unseen:?}");

    let mut manifest_out = Manifest {
        version: 1,
        entries: recorded_entries,
    };
    manifest_out.sort_and_validate();

    if update {
        let bodies_dir = root.join("bodies");
        std::fs::create_dir_all(&bodies_dir).unwrap();
        // Remove stale body files
        for ent in std::fs::read_dir(&bodies_dir).unwrap() {
            let p = ent.unwrap().path();
            if p.extension().and_then(|s| s.to_str()) == Some("json") {
                let _ = std::fs::remove_file(p);
            }
        }
        for (fname, val) in &recorded_bodies {
            let mut s = serde_json::to_string_pretty(val).unwrap();
            s.push('\n');
            std::fs::write(bodies_dir.join(fname), s).unwrap();
        }
        let mut ms = serde_json::to_string_pretty(&manifest_out).unwrap();
        ms.push('\n');
        std::fs::write(root.join("manifest.json"), ms).unwrap();
    } else {
        let existing = existing_manifest.unwrap();
        assert_eq!(
            existing.entries, manifest_out.entries,
            "manifest metadata drift (run UPDATE_INSIGHTS_GOLDENS=1 if intentional)"
        );
    }

    lock.release().await;
}

// ============================================================================
// 2. Full §2.1 gate matrix, read recheck, write rollback, clocked lock expiry,
//    and concurrent revocation while write holds FOR SHARE lock
// ============================================================================

/// Wrapper store that executes a hook during `get_sources` or around `commit_gate`.
struct HookedStore {
    inner: InsightsDb,
    on_sources: Option<Arc<dyn Fn() -> BoxFuture<'static, ()> + Send + Sync>>,
    on_commit_hold: Option<(Arc<Notify>, Arc<Notify>)>,
}

impl InsightsStore for HookedStore {
    fn get_sources(&self, now_ms: i64) -> BoxFuture<'_, Result<SourcesResponse, InsightsError>> {
        Box::pin(async move {
            let res = self.inner.get_sources(now_ms).await;
            if let Some(ref hook) = self.on_sources {
                hook().await;
            }
            res
        })
    }
    fn get_today(&self, now_ms: i64) -> BoxFuture<'_, Result<TodayResponse, InsightsError>> {
        self.inner.get_today(now_ms)
    }
    fn get_activity(
        &self,
        now_ms: i64,
        range: &str,
        repo: Option<&str>,
    ) -> BoxFuture<'_, Result<ActivityResponse, InsightsError>> {
        self.inner.get_activity(now_ms, range, repo)
    }
    fn get_activity_day(
        &self,
        now_ms: i64,
        day: Day,
        repo: Option<&str>,
    ) -> BoxFuture<'_, Result<ActivityDayResponse, InsightsError>> {
        self.inner.get_activity_day(now_ms, day, repo)
    }
    fn get_activity_repo(
        &self,
        now_ms: i64,
        repo: &str,
        range: &str,
    ) -> BoxFuture<'_, Result<ActivityRepoResponse, InsightsError>> {
        self.inner.get_activity_repo(now_ms, repo, range)
    }
    fn get_spending_work(
        &self,
        now_ms: i64,
        range: &str,
        include_fixed: bool,
    ) -> BoxFuture<'_, Result<WorkResponse, InsightsError>> {
        self.inner.get_spending_work(now_ms, range, include_fixed)
    }
    fn get_spending_personal(
        &self,
        now_ms: i64,
        month: Option<Month>,
    ) -> BoxFuture<'_, Result<PersonalResponse, InsightsError>> {
        self.inner.get_spending_personal(now_ms, month)
    }
    fn preview_rule(
        &self,
        now_ms: i64,
        transaction_id: i64,
        category: &str,
    ) -> BoxFuture<'_, Result<RulePreviewResponse, InsightsError>> {
        self.inner.preview_rule(now_ms, transaction_id, category)
    }
    fn create_transaction(
        &self,
        now_ms: i64,
        req: CreateTransactionRequest,
        commit_gate: CommitGate,
    ) -> BoxFuture<'_, Result<(bool, TransactionMutationResponse), InsightsError>> {
        let wrapped_gate: CommitGate = if let Some((entered, release)) = self.on_commit_hold.clone()
        {
            Box::new(move || {
                Box::pin(async move {
                    let guard = commit_gate().await?;
                    entered.notify_one();
                    release.notified().await;
                    Ok(guard)
                })
            })
        } else {
            commit_gate
        };
        self.inner.create_transaction(now_ms, req, wrapped_gate)
    }
    fn patch_transaction(
        &self,
        now_ms: i64,
        id: i64,
        req: PatchTransactionRequest,
        commit_gate: CommitGate,
    ) -> BoxFuture<'_, Result<TransactionMutationResponse, InsightsError>> {
        self.inner.patch_transaction(now_ms, id, req, commit_gate)
    }
    fn set_transaction_category(
        &self,
        now_ms: i64,
        id: i64,
        req: SetCategoryRequest,
        commit_gate: CommitGate,
    ) -> BoxFuture<'_, Result<SetCategoryResponse, InsightsError>> {
        self.inner
            .set_transaction_category(now_ms, id, req, commit_gate)
    }
    fn resolve_duplicate(
        &self,
        now_ms: i64,
        id: i64,
        req: ResolveDuplicateRequest,
        commit_gate: CommitGate,
    ) -> BoxFuture<'_, Result<ResolveDuplicateResponse, InsightsError>> {
        self.inner.resolve_duplicate(now_ms, id, req, commit_gate)
    }
    fn put_subscription(
        &self,
        now_ms: i64,
        merchant_key: &str,
        month: Month,
        req: PutSubscriptionRequest,
        commit_gate: CommitGate,
    ) -> BoxFuture<'_, Result<PutSubscriptionResponse, InsightsError>> {
        self.inner
            .put_subscription(now_ms, merchant_key, month, req, commit_gate)
    }
    fn preview_import(
        &self,
        now_ms: i64,
        params: ImportPreviewParams,
        csv_bytes: Vec<u8>,
    ) -> BoxFuture<'_, Result<ImportPreview, InsightsError>> {
        self.inner.preview_import(now_ms, params, csv_bytes)
    }
    fn commit_import(
        &self,
        now_ms: i64,
        params: ImportCommitParams,
        csv_bytes: Vec<u8>,
        commit_gate: CommitGate,
    ) -> BoxFuture<'_, Result<ImportCommitResponse, InsightsError>> {
        self.inner
            .commit_import(now_ms, params, csv_bytes, commit_gate)
    }
    fn get_wealth(
        &self,
        now_ms: i64,
        range: &str,
        ccy: WealthCcy,
        scope: WealthScope,
    ) -> BoxFuture<'_, Result<WealthResponse, InsightsError>> {
        self.inner.get_wealth(now_ms, range, ccy, scope)
    }
    fn set_manual_balance(
        &self,
        now_ms: i64,
        req: PostManualBalanceRequest,
        commit_gate: CommitGate,
    ) -> BoxFuture<'_, Result<WealthMutationResponse, InsightsError>> {
        self.inner.set_manual_balance(now_ms, req, commit_gate)
    }
    fn set_manual_price(
        &self,
        now_ms: i64,
        req: PostManualPriceRequest,
        commit_gate: CommitGate,
    ) -> BoxFuture<'_, Result<WealthMutationResponse, InsightsError>> {
        self.inner.set_manual_price(now_ms, req, commit_gate)
    }
}

#[tokio::test]
async fn gate_matrix_recheck_lock_expiry_and_revocation() {
    let Some(base_url) = std::env::var("PENATIA_TEST_DATABASE_URL")
        .ok()
        .filter(|v| !v.is_empty())
    else {
        eprintln!("skipped: PENATIA_TEST_DATABASE_URL is not set");
        return;
    };
    let lock = RoleLock::acquire(&base_url).await;

    // A. Gate matrix on all 20 routes
    {
        let pdir = TempDir::new("gate_priv");
        std::fs::write(pdir.path().join("module.js"), "export default {};").unwrap();
        std::fs::write(pdir.path().join("module.css"), ".a {}").unwrap();
        let h = Harness::build("gate", false, None, Some(pdir.path().to_path_buf()), None)
            .await
            .unwrap();

        let fallback = h
            .send(
                Request::builder()
                    .method(Method::GET)
                    .uri("/api/v1/nope")
                    .header(header::HOST, HOST)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await;
        assert_eq!(fallback.0, StatusCode::NOT_FOUND);

        // Mint a valid ticket so M2 can also be tested
        let (mst, _, mraw) = h.send(h.owner_req(Method::GET, "/api/v1/modules")).await;
        assert_eq!(mst, StatusCode::OK);
        let mv: Value = serde_json::from_slice(&mraw).unwrap();
        let script_path = mv["modules"][0]["script"].as_str().unwrap().to_owned();

        let all_routes: Vec<(Method, String)> = vec![
            (Method::GET, "/api/v1/modules".to_owned()),
            (Method::GET, script_path.clone()),
            (Method::GET, "/api/v1/insights/sources".to_owned()),
            (Method::GET, "/api/v1/insights/today".to_owned()),
            (Method::GET, "/api/v1/insights/activity".to_owned()),
            (
                Method::GET,
                "/api/v1/insights/activity/day?day=2026-12-28".to_owned(),
            ),
            (
                Method::GET,
                "/api/v1/insights/activity/repo?repo=fixture/penatia".to_owned(),
            ),
            (Method::GET, "/api/v1/insights/spending/work".to_owned()),
            (Method::GET, "/api/v1/insights/spending/personal".to_owned()),
            (
                Method::GET,
                "/api/v1/insights/ledger/rules/preview?transaction_id=1&category=Dining".to_owned(),
            ),
            (
                Method::POST,
                "/api/v1/insights/ledger/transactions".to_owned(),
            ),
            (
                Method::PATCH,
                "/api/v1/insights/ledger/transactions/1".to_owned(),
            ),
            (
                Method::POST,
                "/api/v1/insights/ledger/transactions/1/category".to_owned(),
            ),
            (
                Method::POST,
                "/api/v1/insights/ledger/transactions/1/duplicate".to_owned(),
            ),
            (
                Method::PUT,
                "/api/v1/insights/ledger/subscriptions/X".to_owned(),
            ),
            (
                Method::POST,
                "/api/v1/insights/ledger/imports/preview".to_owned(),
            ),
            (Method::POST, "/api/v1/insights/ledger/imports".to_owned()),
            (Method::GET, "/api/v1/insights/wealth".to_owned()),
            (Method::POST, "/api/v1/insights/wealth/balances".to_owned()),
            (Method::POST, "/api/v1/insights/wealth/prices".to_owned()),
        ];
        assert_eq!(all_routes.len(), 20);

        // Unauthorized callers & bad Host/Origin across EVERY route
        let bad_cases: Vec<(&str, Option<&str>, &str, Option<&str>)> = vec![
            ("admin2", Some(ADMIN2_TOKEN), HOST, Some(ORIGIN)),
            ("reader", Some(READER_TOKEN), HOST, Some(ORIGIN)),
            ("agent", Some(AGENT_TOKEN), HOST, Some(ORIGIN)),
            ("unknown_tok", Some("tok-nope"), HOST, Some(ORIGIN)),
            ("no_tok", None, HOST, Some(ORIGIN)),
            (
                "lan_host",
                Some(OWNER_TOKEN),
                "mybox.local:18080",
                Some(ORIGIN),
            ),
            (
                "other_loopback_name",
                Some(OWNER_TOKEN),
                "localhost:18080",
                Some(ORIGIN),
            ),
            (
                "other_loopback_port",
                Some(OWNER_TOKEN),
                "127.0.0.1:19999",
                Some(ORIGIN),
            ),
            (
                "foreign_origin",
                Some(OWNER_TOKEN),
                HOST,
                Some("https://evil.example"),
            ),
        ];

        for (method, path) in &all_routes {
            for (cname, tok, host, orig) in &bad_cases {
                // M2 uses the ticket, not Bearer; skip token-only cases for M2 except bad Host/Origin
                if path.starts_with("/api/v1/modules/a/")
                    && matches!(
                        *cname,
                        "admin2" | "reader" | "agent" | "unknown_tok" | "no_tok"
                    )
                {
                    continue;
                }
                let mut b = Request::builder()
                    .method(method.clone())
                    .uri(path.as_str())
                    .header(header::HOST, *host);
                if let Some(t) = tok {
                    b = b.header(header::AUTHORIZATION, format!("Bearer {t}"));
                }
                if let Some(o) = orig {
                    b = b.header(header::ORIGIN, *o);
                }
                let resp = h.send(b.body(Body::empty()).unwrap()).await;
                assert_eq_fallback(&resp, &fallback, &format!("{cname} {method} {path}"));
            }
        }

        // Unsupported method EVEN FOR THE OWNER -> fallback 404 (never 405)
        for (bad_m, path) in [
            (Method::DELETE, "/api/v1/insights/sources"),
            (Method::POST, "/api/v1/insights/today"),
            (Method::POST, "/api/v1/modules"),
            (Method::DELETE, "/api/v1/insights/wealth/prices"),
        ] {
            let resp = h.send(h.owner_req(bad_m.clone(), path)).await;
            assert_eq_fallback(&resp, &fallback, &format!("unsupported {bad_m} {path}"));
        }

        // Malformed body & 2 MiB oversize body from unauthorized caller -> fallback 404
        for body_bytes in [b"{not json".to_vec(), vec![b'a'; 2 * 1024 * 1024]] {
            let req = Request::builder()
                .method(Method::POST)
                .uri("/api/v1/insights/ledger/transactions")
                .header(header::HOST, HOST)
                .header(header::ORIGIN, ORIGIN)
                .header(header::AUTHORIZATION, format!("Bearer {ADMIN2_TOKEN}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body_bytes))
                .unwrap();
            let resp = h.send(req).await;
            assert_eq_fallback(&resp, &fallback, "unauth malformed/oversize");
        }

        // Expired grant in DB -> fallback 404
        let owner_cli = h.db.connect_owner().await;
        owner_cli
            .execute(
                "UPDATE app.grants SET expires_at = TIMESTAMPTZ '2026-12-28T01:12:00Z' WHERE principal_id = $1",
                &[&h.owner_id],
            )
            .await
            .unwrap();
        let resp_exp = h
            .send(h.owner_req(Method::GET, "/api/v1/insights/sources"))
            .await;
        assert_eq_fallback(&resp_exp, &fallback, "expired grant in DB");
        owner_cli
            .execute(
                "UPDATE app.grants SET expires_at = NULL WHERE principal_id = $1",
                &[&h.owner_id],
            )
            .await
            .unwrap();

        // Rotated digest in DB -> fallback 404
        let other_digest = Tokens::digest("rotated-tok");
        let od_slice: &[u8] = other_digest.as_slice();
        owner_cli
            .execute(
                "UPDATE app.principals SET token_sha256 = $1 WHERE id = $2",
                &[&od_slice, &h.owner_id],
            )
            .await
            .unwrap();
        let resp_rot = h
            .send(h.owner_req(Method::GET, "/api/v1/insights/sources"))
            .await;
        assert_eq_fallback(&resp_rot, &fallback, "rotated digest in DB");
        let orig_digest = Tokens::digest(OWNER_TOKEN);
        let orig_slice: &[u8] = orig_digest.as_slice();
        owner_cli
            .execute(
                "UPDATE app.principals SET token_sha256 = $1 WHERE id = $2",
                &[&orig_slice, &h.owner_id],
            )
            .await
            .unwrap();

        // Revoked in DB -> fallback 404
        owner_cli
            .execute(
                "UPDATE app.principals SET revoked_at = TIMESTAMPTZ '2026-12-28T01:12:00Z' WHERE id = $1",
                &[&h.owner_id],
            )
            .await
            .unwrap();
        let resp_rev = h
            .send(h.owner_req(Method::GET, "/api/v1/insights/sources"))
            .await;
        assert_eq_fallback(&resp_rev, &fallback, "revoked in DB");

        drop(owner_cli);
        h.teardown().await;
    }

    // B. Recheck between read and response: revoke owner DURING get_sources -> fallback 404
    {
        let db = TestDb::create("recheck").await.unwrap();
        let store = db.connect_store().await;
        let idb = db.connect_insights().await;
        let owner_digest = Tokens::digest(OWNER_TOKEN);
        let owner_id = store
            .ensure_principal("user", "owner", &owner_digest)
            .await
            .unwrap();
        store
            .ensure_grant_on_all(owner_id, Privilege::Admin)
            .await
            .unwrap();

        let owner_url = db.owner_url.clone();
        let hooked = Arc::new(HookedStore {
            inner: idb.clone(),
            on_sources: Some(Arc::new(move || {
                let url = owner_url.clone();
                Box::pin(async move {
                    let (c, conn) = tokio_postgres::connect(&url, NoTls).await.unwrap();
                    tokio::spawn(conn);
                    c.execute(
                        "UPDATE app.principals SET revoked_at = TIMESTAMPTZ '2026-12-28T01:12:00Z' WHERE id = $1",
                        &[&owner_id],
                    )
                    .await
                    .unwrap();
                })
            })),
            on_commit_hold: None,
        });

        let mut core = Core::in_memory();
        core.grants_mut().grant(
            Principal::User(owner_id),
            Scope::All,
            Privilege::Admin,
            None,
        );
        let mut tokens = Tokens::new();
        tokens.insert(OWNER_TOKEN, Principal::User(owner_id));
        let app = App {
            core: Arc::new(Mutex::new(core)),
            tokens: Arc::new(tokens),
            provision: None,
            catalog: Arc::new(HashMap::new()),
            dispatch: None,
            history: None,
            locations: None,
            updates: None,
            web: None,
        };
        let state = InsightsState::with_clock(
            app.clone(),
            Arc::new(store.clone()),
            hooked,
            owner_id,
            ORIGIN.to_owned(),
            None,
            Arc::new(|| T_MS),
        );
        let router =
            penatia_app_http::router(app.clone()).merge(penatia_app_http::insights::router(state));

        let resp = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/api/v1/insights/sources")
                    .header(header::HOST, HOST)
                    .header(header::AUTHORIZATION, format!("Bearer {OWNER_TOKEN}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);

        drop(router);
        drop(idb);
        drop(store);
        db.drop_db().await;
    }

    // C. Clocked lock-wait expiry test (§6.1): grant expires while write waits on FOR SHARE -> rollback!
    {
        let h = Harness::build("lockexp", false, None, None, None)
            .await
            .unwrap();
        let mut blocker = h.db.connect_owner().await;
        // Set grant expires_at = T + 1000ms (2026-12-28T01:12:01Z)
        blocker
            .execute(
                "UPDATE app.grants SET expires_at = TIMESTAMPTZ '2026-12-28T01:12:01Z' WHERE principal_id = $1",
                &[&h.owner_id],
            )
            .await
            .unwrap();
        // Hold FOR UPDATE on owner's app.grants row so owner_hold's FOR SHARE blocks
        let btx = blocker.transaction().await.unwrap();
        btx.query(
            "SELECT id FROM app.grants WHERE principal_id = $1 FOR UPDATE",
            &[&h.owner_id],
        )
        .await
        .unwrap();

        let body = json!({
            "client_id": "00000000-0000-4000-8000-000000000051",
            "merchant": "Lock Test",
            "amount": "9.90",
            "day": "2026-12-28",
            "flow": "spend",
            "category": null,
            "note": "",
            "account": "dbs-savings"
        });
        let req = h.owner_json(Method::POST, "/api/v1/insights/ledger/transactions", &body);
        let router = h.router.clone();
        let write_task = tokio::spawn(async move {
            let resp = router.oneshot(req).await.unwrap();
            resp.status()
        });

        // Observe the actual FOR SHARE lock wait in pg_stat_activity before advancing clock (Finding 17)
        let obs_cli = h.db.connect_owner().await;
        let mut saw_lock_wait = false;
        for _ in 0..80 {
            let cnt: i64 = obs_cli
                .query_one(
                    "SELECT count(*) FROM pg_stat_activity
                     WHERE datname = current_database()
                       AND wait_event_type = 'Lock'
                       AND query LIKE '%FROM app.grants%'",
                    &[],
                )
                .await
                .unwrap()
                .get(0);
            if cnt > 0 {
                saw_lock_wait = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(
            saw_lock_wait,
            "expected to observe FOR SHARE lock wait on app.grants in pg_stat_activity"
        );
        // Advance clock past expires_at (T + 2000ms) BEFORE releasing the blocker lock!
        h.clock.store(T_MS + 2_000, Ordering::SeqCst);
        btx.rollback().await.unwrap();
        drop(obs_cli);

        let status = write_task.await.unwrap();
        assert_eq!(
            status,
            StatusCode::NOT_FOUND,
            "expired during lock wait must return 404"
        );

        // Verify transaction was rolled back (0 rows in ledger.transaction)
        let cnt: i64 = blocker
            .query_one("SELECT count(*) FROM ledger.transaction", &[])
            .await
            .unwrap()
            .get(0);
        assert_eq!(cnt, 0, "rolled-back write must leave 0 rows");

        drop(blocker);
        h.teardown().await;
    }

    // D. Concurrent revocation while write holds FOR SHARE lock:
    //    revocation waits until write commits, then next request returns 404.
    {
        let db = TestDb::create("concrev").await.unwrap();
        let store = db.connect_store().await;
        let idb = db.connect_insights().await;
        let owner_digest = Tokens::digest(OWNER_TOKEN);
        let owner_id = store
            .ensure_principal("user", "owner", &owner_digest)
            .await
            .unwrap();
        store
            .ensure_grant_on_all(owner_id, Privilege::Admin)
            .await
            .unwrap();

        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let hooked = Arc::new(HookedStore {
            inner: idb.clone(),
            on_sources: None,
            on_commit_hold: Some((entered.clone(), release.clone())),
        });

        let mut core = Core::in_memory();
        core.grants_mut().grant(
            Principal::User(owner_id),
            Scope::All,
            Privilege::Admin,
            None,
        );
        let mut tokens = Tokens::new();
        tokens.insert(OWNER_TOKEN, Principal::User(owner_id));
        let app = App {
            core: Arc::new(Mutex::new(core)),
            tokens: Arc::new(tokens),
            provision: None,
            catalog: Arc::new(HashMap::new()),
            dispatch: None,
            history: None,
            locations: None,
            updates: None,
            web: None,
        };
        let state = InsightsState::with_clock(
            app.clone(),
            Arc::new(store.clone()),
            hooked,
            owner_id,
            ORIGIN.to_owned(),
            None,
            Arc::new(|| T_MS),
        );
        let router =
            penatia_app_http::router(app.clone()).merge(penatia_app_http::insights::router(state));

        let body = json!({
            "client_id": "00000000-0000-4000-8000-000000000052",
            "merchant": "Share Lock Test",
            "amount": "5.00",
            "day": "2026-12-28",
            "flow": "spend",
            "category": null,
            "note": "",
            "account": "dbs-savings"
        });
        let req = Request::builder()
            .method(Method::POST)
            .uri("/api/v1/insights/ledger/transactions")
            .header(header::HOST, HOST)
            .header(header::ORIGIN, ORIGIN)
            .header(header::AUTHORIZATION, format!("Bearer {OWNER_TOKEN}"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap();

        let r_write = router.clone();
        let write_task = tokio::spawn(async move { r_write.oneshot(req).await.unwrap().status() });

        // Wait until write holds FOR SHARE on app.principals
        entered.notified().await;

        // Start concurrent revocation; it MUST block behind FOR SHARE
        let rev_url = db.owner_url.clone();
        let rev_done = Arc::new(AtomicU64::new(0));
        let rev_done_c = rev_done.clone();
        let rev_task = tokio::spawn(async move {
            let (c, conn) = tokio_postgres::connect(&rev_url, NoTls).await.unwrap();
            tokio::spawn(conn);
            c.execute(
                "UPDATE app.principals SET revoked_at = TIMESTAMPTZ '2026-12-28T01:12:00Z' WHERE id = $1",
                &[&owner_id],
            )
            .await
            .unwrap();
            rev_done_c.store(1, Ordering::SeqCst);
        });

        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        assert_eq!(
            rev_done.load(Ordering::SeqCst),
            0,
            "revocation must block while write holds FOR SHARE"
        );

        // Release the write to commit and drop its share lock
        release.notify_one();
        assert_eq!(write_task.await.unwrap(), StatusCode::CREATED);
        rev_task.await.unwrap();
        assert_eq!(rev_done.load(Ordering::SeqCst), 1);

        // Next request immediately sees revocation -> 404
        let next_resp = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/api/v1/insights/sources")
                    .header(header::HOST, HOST)
                    .header(header::AUTHORIZATION, format!("Bearer {OWNER_TOKEN}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(next_resp.status(), StatusCode::NOT_FOUND);

        drop(router);
        drop(idb);
        drop(store);
        db.drop_db().await;
    }

    lock.release().await;
}

// ============================================================================
// 3. Module routes (M1/M2), tickets, redaction, block-error isolation,
//    duplicate JSON keys, POST /wealth/prices validation, canonical links
// ============================================================================

struct LogCollector {
    lines: Arc<Mutex<Vec<String>>>,
}

struct StringVisitor(String);
impl tracing::field::Visit for StringVisitor {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        self.0.push_str(&format!(" {}={value:?}", field.name()));
    }
    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        self.0.push_str(&format!(" {}={value}", field.name()));
    }
}

impl tracing::Subscriber for LogCollector {
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        true
    }
    fn new_span(&self, attrs: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        let mut v = StringVisitor(String::new());
        attrs.record(&mut v);
        self.lines.lock().unwrap().push(v.0);
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, values: &tracing::span::Record<'_>) {
        let mut v = StringVisitor(String::new());
        values.record(&mut v);
        self.lines.lock().unwrap().push(v.0);
    }
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        let mut v = StringVisitor(String::new());
        event.record(&mut v);
        self.lines.lock().unwrap().push(v.0);
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

#[tokio::test]
async fn module_routes_tickets_redaction_block_errors_and_validation() {
    let Some(base_url) = std::env::var("PENATIA_TEST_DATABASE_URL")
        .ok()
        .filter(|v| !v.is_empty())
    else {
        eprintln!("skipped: PENATIA_TEST_DATABASE_URL is not set");
        return;
    };
    let lock = RoleLock::acquire(&base_url).await;

    // A. Empty private dir -> unavailable, for the owner
    {
        let empty_dir = TempDir::new("empty_mod");
        let h = Harness::build(
            "mod_empty",
            false,
            None,
            Some(empty_dir.path().to_path_buf()),
            None,
        )
        .await
        .unwrap();
        let resp = h.send(h.owner_req(Method::GET, "/api/v1/modules")).await;
        assert_unavailable(&resp, "empty private directory");
        h.teardown().await;
    }

    // B. Module assets, headers, expiry (121s), 17th ticket eviction,
    //    failed-validation permanent discard even after digest restored, and redaction
    {
        let pdir = TempDir::new("mod_full");
        std::fs::write(pdir.path().join("module.js"), "export default { ok: 1 };").unwrap();
        std::fs::write(pdir.path().join("module.css"), ".ins { color: red; }").unwrap();
        std::fs::write(pdir.path().join("secret.txt"), "nope").unwrap();

        let logs = Arc::new(Mutex::new(Vec::<String>::new()));
        let sub = LogCollector {
            lines: logs.clone(),
        };
        let _sub_guard = tracing::subscriber::set_default(sub);

        let h = Harness::build(
            "mod_full",
            true,
            None,
            Some(pdir.path().to_path_buf()),
            None,
        )
        .await
        .unwrap();
        let fallback = h
            .send(
                Request::builder()
                    .method(Method::GET)
                    .uri("/api/v1/nope")
                    .header(header::HOST, HOST)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await;

        let (st, _, raw) = h.send(h.owner_req(Method::GET, "/api/v1/modules")).await;
        assert_eq!(st, StatusCode::OK);
        let desc: Value = serde_json::from_slice(&raw).unwrap();
        let js_url = desc["modules"][0]["script"].as_str().unwrap().to_owned();
        let css_url = desc["modules"][0]["style"].as_str().unwrap().to_owned();
        let ticket_str = js_url
            .strip_prefix("/api/v1/modules/a/")
            .unwrap()
            .strip_suffix("/module.js")
            .unwrap()
            .to_owned();

        // Serve module.js and module.css with exact security headers
        let (st_js, hdr_js, body_js) = h
            .send(
                Request::builder()
                    .method(Method::GET)
                    .uri(&js_url)
                    .header(header::HOST, HOST)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await;
        assert_eq!(st_js, StatusCode::OK);
        assert_eq!(body_js, b"export default { ok: 1 };");
        assert_eq!(
            hdr_js
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("text/javascript; charset=utf-8")
        );
        assert_eq!(
            hdr_js
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("no-store")
        );
        assert_eq!(
            hdr_js
                .get("x-content-type-options")
                .and_then(|v| v.to_str().ok()),
            Some("nosniff")
        );

        let (st_css, hdr_css, body_css) = h
            .send(
                Request::builder()
                    .method(Method::GET)
                    .uri(&css_url)
                    .header(header::HOST, HOST)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await;
        assert_eq!(st_css, StatusCode::OK);
        assert_eq!(body_css, b".ins { color: red; }");
        assert_eq!(
            hdr_css
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("text/css; charset=utf-8")
        );

        // Any other file name -> fallback 404
        let bad_file = h
            .send(
                Request::builder()
                    .method(Method::GET)
                    .uri(format!("/api/v1/modules/a/{ticket_str}/secret.txt"))
                    .header(header::HOST, HOST)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await;
        assert_eq_fallback(&bad_file, &fallback, "non-allowed module file");

        // 17th ticket evicts 1st ticket
        let mut urls = vec![js_url.clone()];
        for _ in 0..16 {
            let (s, _, r) = h.send(h.owner_req(Method::GET, "/api/v1/modules")).await;
            assert_eq!(s, StatusCode::OK);
            let d: Value = serde_json::from_slice(&r).unwrap();
            urls.push(d["modules"][0]["script"].as_str().unwrap().to_owned());
        }
        let evicted = h
            .send(
                Request::builder()
                    .method(Method::GET)
                    .uri(&urls[0])
                    .header(header::HOST, HOST)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await;
        assert_eq_fallback(&evicted, &fallback, "1st ticket evicted by 17th");
        let (st_2, _, _) = h
            .send(
                Request::builder()
                    .method(Method::GET)
                    .uri(&urls[1])
                    .header(header::HOST, HOST)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await;
        assert_eq!(st_2, StatusCode::OK);

        // Ticket discarded on failed digest validation stays dead even after digest is restored!
        let owner_cli = h.db.connect_owner().await;
        let fake_digest = Tokens::digest("other-digest");
        let fd_slice: &[u8] = fake_digest.as_slice();
        owner_cli
            .execute(
                "UPDATE app.principals SET token_sha256 = $1 WHERE id = $2",
                &[&fd_slice, &h.owner_id],
            )
            .await
            .unwrap();
        let failed_ticket = h
            .send(
                Request::builder()
                    .method(Method::GET)
                    .uri(&urls[1])
                    .header(header::HOST, HOST)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await;
        assert_eq_fallback(&failed_ticket, &fallback, "ticket fails on rotated digest");
        // Restore original digest -> discarded ticket MUST remain dead!
        let orig_digest = Tokens::digest(OWNER_TOKEN);
        let od_slice: &[u8] = orig_digest.as_slice();
        owner_cli
            .execute(
                "UPDATE app.principals SET token_sha256 = $1 WHERE id = $2",
                &[&od_slice, &h.owner_id],
            )
            .await
            .unwrap();
        let still_dead = h
            .send(
                Request::builder()
                    .method(Method::GET)
                    .uri(&urls[1])
                    .header(header::HOST, HOST)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await;
        assert_eq_fallback(
            &still_dead,
            &fallback,
            "discarded ticket stays dead after restore",
        );

        // Fresh ticket expires after +121s
        let (_, _, r_fresh) = h.send(h.owner_req(Method::GET, "/api/v1/modules")).await;
        let d_fresh: Value = serde_json::from_slice(&r_fresh).unwrap();
        let fresh_url = d_fresh["modules"][0]["script"].as_str().unwrap().to_owned();
        h.clock.store(T_MS + 121_000, Ordering::SeqCst);
        let expired = h
            .send(
                Request::builder()
                    .method(Method::GET)
                    .uri(&fresh_url)
                    .header(header::HOST, HOST)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await;
        assert_eq_fallback(&expired, &fallback, "ticket expired after 121s");
        h.clock.store(T_MS, Ordering::SeqCst);

        // --- Validation matrix: duplicate JSON key, unknown key, unknown query, POST /wealth/prices ---
        let dup_json_req = Request::builder()
            .method(Method::POST)
            .uri("/api/v1/insights/wealth/prices")
            .header(header::HOST, HOST)
            .header(header::ORIGIN, ORIGIN)
            .header(header::AUTHORIZATION, format!("Bearer {OWNER_TOKEN}"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                r#"{"holding_id":"qqq","holding_id":"qqq","price":"677.26","day":"2026-12-28"}"#,
            ))
            .unwrap();
        let (st_dup, _, raw_dup) = h.send(dup_json_req).await;
        assert_eq!(st_dup, StatusCode::BAD_REQUEST);
        assert_eq!(
            serde_json::from_slice::<Value>(&raw_dup).unwrap()["code"],
            "bad_request"
        );

        let (st_uq, _, _) = h
            .send(h.owner_req(Method::GET, "/api/v1/insights/sources?extra=1"))
            .await;
        assert_eq!(st_uq, StatusCode::BAD_REQUEST);

        for (body, expect_status, expect_code) in [
            (
                json!({"holding_id": "qqq", "price": "0", "day": "2026-12-28"}),
                StatusCode::UNPROCESSABLE_ENTITY,
                "invalid",
            ),
            (
                json!({"holding_id": "qqq", "price": "-5.00", "day": "2026-12-28"}),
                StatusCode::UNPROCESSABLE_ENTITY,
                "invalid",
            ),
            (
                json!({"holding_id": "qqq", "price": "100.00", "day": "2026-12-29"}),
                StatusCode::UNPROCESSABLE_ENTITY,
                "invalid",
            ),
            (
                json!({"holding_id": "cpf", "price": "100.00", "day": "2026-12-28"}),
                StatusCode::NOT_FOUND,
                "not_found",
            ),
            (
                json!({"holding_id": "unknown-h", "price": "100.00", "day": "2026-12-28"}),
                StatusCode::NOT_FOUND,
                "not_found",
            ),
        ] {
            let (st, _, raw) = h
                .send(h.owner_json(Method::POST, "/api/v1/insights/wealth/prices", &body))
                .await;
            assert_eq!(st, expect_status, "wealth/prices {body}");
            assert_eq!(
                serde_json::from_slice::<Value>(&raw).unwrap()["code"],
                expect_code
            );
        }
        for (body, expect_status, expect_code) in [
            (
                json!({"holding_id": "sgd", "amount": "-1.00", "day": "2026-12-28"}),
                StatusCode::UNPROCESSABLE_ENTITY,
                "invalid",
            ),
            (
                json!({"holding_id": "qqq", "amount": "1.00", "day": "2026-12-28"}),
                StatusCode::NOT_FOUND,
                "not_found",
            ),
            (
                json!({"holding_id": "unknown-h", "amount": "1.00", "day": "2026-12-28"}),
                StatusCode::NOT_FOUND,
                "not_found",
            ),
        ] {
            let (st, _, raw) = h
                .send(h.owner_json(Method::POST, "/api/v1/insights/wealth/balances", &body))
                .await;
            assert_eq!(st, expect_status, "wealth/balances {body}");
            assert_eq!(
                serde_json::from_slice::<Value>(&raw).unwrap()["code"],
                expect_code
            );
        }

        // Canonical event links in /activity/day (non-vacuous positive assertions, Finding 17)
        let (st_day, _, raw_day) = h
            .send(h.owner_req(Method::GET, "/api/v1/insights/activity/day?day=2026-12-27"))
            .await;
        assert_eq!(st_day, StatusCode::OK);
        let day_v: Value = serde_json::from_slice(&raw_day).unwrap();
        let day_prs = day_v["pull_requests"].as_array().unwrap();
        assert!(!day_prs.is_empty(), "expected PRs on 2026-12-27");
        for pr in day_prs {
            let u = pr["url"]
                .as_str()
                .expect("every valid PR must have a non-null canonical URL");
            assert!(
                u.starts_with("https://github.com/fixture/") && u.contains("/pull/"),
                "canonical PR url: {u}"
            );
        }
        let day_runs = day_v["runs"].as_array().unwrap();
        assert!(!day_runs.is_empty(), "expected CI runs on 2026-12-27");
        for run in day_runs {
            let u = run["url"]
                .as_str()
                .expect("every valid CI run must have a non-null canonical URL");
            assert!(
                u.starts_with("https://github.com/fixture/") && u.contains("/actions/runs/"),
                "canonical run url: {u}"
            );
        }

        // Block-error isolation on /today: revoke SELECT on activity.event from insights_web in this DB
        owner_cli
            .execute("REVOKE SELECT ON activity.event FROM insights_web", &[])
            .await
            .unwrap();
        let (st_today, _, raw_today) = h
            .send(h.owner_req(Method::GET, "/api/v1/insights/today"))
            .await;
        assert_eq!(
            st_today,
            StatusCode::OK,
            "block failure must yield 200 with errors, not 503"
        );
        let tv: Value = serde_json::from_slice(&raw_today).unwrap();
        assert_eq!(tv["errors"]["shipped"], "unavailable");
        assert!(tv["shipped"].is_null());
        assert_eq!(tv["assets"]["total"], "298179.55");
        assert_eq!(tv["personal"]["spent"], "2066.25");

        // Redaction check: neither OWNER_TOKEN nor ticket_str may appear in any captured log line
        let captured = logs.lock().unwrap().join("\n");
        assert!(
            !captured.contains(OWNER_TOKEN),
            "bearer token leaked into logs!"
        );
        assert!(
            !captured.contains(&ticket_str),
            "module ticket leaked into logs!"
        );

        drop(owner_cli);
        h.teardown().await;
    }

    lock.release().await;
}

// ============================================================================
// 4. Review round 1: live re-check on error responses, locked-grant isolation,
//    cumulative 4s deadline, strict origin/Host parsing, all wire error bodies,
//    non-reading unauthorized oversize streaming body, and all 19 bearer routes
// ============================================================================

struct Round1HookStore {
    inner: InsightsDb,
    sources_delay: Option<Duration>,
    on_activity_repo: Option<Arc<dyn Fn() -> BoxFuture<'static, ()> + Send + Sync>>,
    on_set_category: Option<Arc<dyn Fn() -> BoxFuture<'static, ()> + Send + Sync>>,
}

impl InsightsStore for Round1HookStore {
    fn get_sources(&self, now_ms: i64) -> BoxFuture<'_, Result<SourcesResponse, InsightsError>> {
        Box::pin(async move {
            if let Some(d) = self.sources_delay {
                tokio::time::sleep(d).await;
            }
            self.inner.get_sources(now_ms).await
        })
    }
    fn get_today(&self, now_ms: i64) -> BoxFuture<'_, Result<TodayResponse, InsightsError>> {
        self.inner.get_today(now_ms)
    }
    fn get_activity(
        &self,
        now_ms: i64,
        range: &str,
        repo: Option<&str>,
    ) -> BoxFuture<'_, Result<ActivityResponse, InsightsError>> {
        self.inner.get_activity(now_ms, range, repo)
    }
    fn get_activity_day(
        &self,
        now_ms: i64,
        day: Day,
        repo: Option<&str>,
    ) -> BoxFuture<'_, Result<ActivityDayResponse, InsightsError>> {
        self.inner.get_activity_day(now_ms, day, repo)
    }
    fn get_activity_repo(
        &self,
        now_ms: i64,
        repo: &str,
        range: &str,
    ) -> BoxFuture<'_, Result<ActivityRepoResponse, InsightsError>> {
        let repo = repo.to_owned();
        let range = range.to_owned();
        Box::pin(async move {
            let res = self.inner.get_activity_repo(now_ms, &repo, &range).await;
            if let Some(ref hook) = self.on_activity_repo {
                hook().await;
            }
            res
        })
    }
    fn get_spending_work(
        &self,
        now_ms: i64,
        range: &str,
        include_fixed: bool,
    ) -> BoxFuture<'_, Result<WorkResponse, InsightsError>> {
        self.inner.get_spending_work(now_ms, range, include_fixed)
    }
    fn get_spending_personal(
        &self,
        now_ms: i64,
        month: Option<Month>,
    ) -> BoxFuture<'_, Result<PersonalResponse, InsightsError>> {
        self.inner.get_spending_personal(now_ms, month)
    }
    fn preview_rule(
        &self,
        now_ms: i64,
        transaction_id: i64,
        category: &str,
    ) -> BoxFuture<'_, Result<RulePreviewResponse, InsightsError>> {
        self.inner.preview_rule(now_ms, transaction_id, category)
    }
    fn create_transaction(
        &self,
        now_ms: i64,
        req: CreateTransactionRequest,
        commit_gate: CommitGate,
    ) -> BoxFuture<'_, Result<(bool, TransactionMutationResponse), InsightsError>> {
        self.inner.create_transaction(now_ms, req, commit_gate)
    }
    fn patch_transaction(
        &self,
        now_ms: i64,
        id: i64,
        req: PatchTransactionRequest,
        commit_gate: CommitGate,
    ) -> BoxFuture<'_, Result<TransactionMutationResponse, InsightsError>> {
        self.inner.patch_transaction(now_ms, id, req, commit_gate)
    }
    fn set_transaction_category(
        &self,
        now_ms: i64,
        id: i64,
        req: SetCategoryRequest,
        commit_gate: CommitGate,
    ) -> BoxFuture<'_, Result<SetCategoryResponse, InsightsError>> {
        Box::pin(async move {
            let res = self
                .inner
                .set_transaction_category(now_ms, id, req, commit_gate)
                .await;
            if let Some(ref hook) = self.on_set_category {
                hook().await;
            }
            res
        })
    }
    fn resolve_duplicate(
        &self,
        now_ms: i64,
        id: i64,
        req: ResolveDuplicateRequest,
        commit_gate: CommitGate,
    ) -> BoxFuture<'_, Result<ResolveDuplicateResponse, InsightsError>> {
        self.inner.resolve_duplicate(now_ms, id, req, commit_gate)
    }
    fn put_subscription(
        &self,
        now_ms: i64,
        merchant_key: &str,
        month: Month,
        req: PutSubscriptionRequest,
        commit_gate: CommitGate,
    ) -> BoxFuture<'_, Result<PutSubscriptionResponse, InsightsError>> {
        self.inner
            .put_subscription(now_ms, merchant_key, month, req, commit_gate)
    }
    fn preview_import(
        &self,
        now_ms: i64,
        params: ImportPreviewParams,
        csv_bytes: Vec<u8>,
    ) -> BoxFuture<'_, Result<ImportPreview, InsightsError>> {
        self.inner.preview_import(now_ms, params, csv_bytes)
    }
    fn commit_import(
        &self,
        now_ms: i64,
        params: ImportCommitParams,
        csv_bytes: Vec<u8>,
        commit_gate: CommitGate,
    ) -> BoxFuture<'_, Result<ImportCommitResponse, InsightsError>> {
        self.inner
            .commit_import(now_ms, params, csv_bytes, commit_gate)
    }
    fn get_wealth(
        &self,
        now_ms: i64,
        range: &str,
        ccy: WealthCcy,
        scope: WealthScope,
    ) -> BoxFuture<'_, Result<WealthResponse, InsightsError>> {
        self.inner.get_wealth(now_ms, range, ccy, scope)
    }
    fn set_manual_balance(
        &self,
        now_ms: i64,
        req: PostManualBalanceRequest,
        commit_gate: CommitGate,
    ) -> BoxFuture<'_, Result<WealthMutationResponse, InsightsError>> {
        self.inner.set_manual_balance(now_ms, req, commit_gate)
    }
    fn set_manual_price(
        &self,
        now_ms: i64,
        req: PostManualPriceRequest,
        commit_gate: CommitGate,
    ) -> BoxFuture<'_, Result<WealthMutationResponse, InsightsError>> {
        self.inner.set_manual_price(now_ms, req, commit_gate)
    }
}

struct DelayingOwnerPort {
    inner: Arc<Store>,
    delay: Duration,
    only_first: bool,
    calls: AtomicU64,
}

impl OwnerLivePort for DelayingOwnerPort {
    fn owner_live(
        &self,
        owner_id: i64,
        token_digest: Option<[u8; 32]>,
        now_ms: i64,
    ) -> BoxFuture<'_, Result<bool, InsightsError>> {
        let inner = self.inner.clone();
        let call_idx = self.calls.fetch_add(1, Ordering::SeqCst);
        let delay = if !self.only_first || call_idx == 0 {
            self.delay
        } else {
            Duration::ZERO
        };
        Box::pin(async move {
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            inner.owner_live(owner_id, token_digest, now_ms).await
        })
    }

    fn owner_hold(
        &self,
        owner_id: i64,
        token_digest: [u8; 32],
        clock: Box<dyn Fn() -> i64 + Send + Sync>,
    ) -> BoxFuture<'_, Result<OwnerHoldResult, InsightsError>> {
        self.inner.owner_hold(owner_id, token_digest, clock)
    }
}

#[tokio::test]
async fn review_round1_http_security_deadlines_origins_and_wire_errors() {
    // 1. Canonical origin parser strictness (Astra Finding 5, Fable Minor 22)
    for bad in [
        "https://[abc]",
        "https://[::0:1]",
        "https://[2001:0db8::1]",
        "https://127.1",
        "https://0x7f000001",
        "https://127.0.0.1:0443",
        "https://127.0.0.1:65536",
        "https://127.0.0.1:0",
        "https://example.com:443",
        "http://127.0.0.1:80",
        "https://bad_host.example",
        "https://-leading.example",
        "https://trailing-.example",
        "http://127.0.0.1:+18080",
        "ftp://127.0.0.1:18080",
        "https://example.com/",
        "https://[::ffff:192.0.2.128]",
    ] {
        assert!(
            parse_canonical_origin(bad).is_err(),
            "parse_canonical_origin must reject malformed/non-canonical origin: {bad}"
        );
    }
    for good in [
        "http://127.0.0.1:18080",
        "https://[::1]:8443",
        "https://[2001:db8::1]",
        "https://[::ffff:c000:280]",
        "https://example.com",
        "http://localhost:3000",
    ] {
        assert!(
            parse_canonical_origin(good).is_ok(),
            "parse_canonical_origin must accept canonical origin: {good}"
        );
    }

    let Some(base_url) = std::env::var("PENATIA_TEST_DATABASE_URL")
        .ok()
        .filter(|v| !v.is_empty())
    else {
        eprintln!("skipped: PENATIA_TEST_DATABASE_URL is not set");
        return;
    };
    let lock = RoleLock::acquire(&base_url).await;

    // 2. Live re-check on error responses (read 404 + write 409 rule_exists) AND
    //    locked-grant isolation during concurrent new-grant insertion (Astra Blocking 1, Fable 10)
    {
        let db = TestDb::create("r1_recheck").await.unwrap();
        let store = db.connect_store().await;
        db.exec_owner(&read_store_fixture("base.sql")).await;
        let idb = db.connect_insights().await;

        let owner_digest = Tokens::digest(OWNER_TOKEN);
        let owner_id = store
            .ensure_principal("user", "owner", &owner_digest)
            .await
            .unwrap();
        store
            .ensure_grant_on_all(owner_id, Privilege::Admin)
            .await
            .unwrap();
        let owner_p = Principal::User(owner_id);
        let mut core = Core::in_memory();
        core.grants_mut()
            .grant(owner_p.clone(), Scope::All, Privilege::Admin, None);
        let mut tokens = Tokens::new();
        tokens.insert(OWNER_TOKEN, owner_p);
        let app = App {
            core: Arc::new(Mutex::new(core)),
            tokens: Arc::new(tokens),
            provision: None,
            catalog: Arc::new(HashMap::new()),
            dispatch: None,
            history: None,
            locations: None,
            updates: None,
            web: None,
        };

        let owner_url = db.owner_url.clone();
        let revoke_hook = Arc::new(move || -> BoxFuture<'static, ()> {
            let url = owner_url.clone();
            Box::pin(async move {
                let (c, conn) = tokio_postgres::connect(&url, NoTls).await.unwrap();
                tokio::spawn(conn);
                c.execute(
                    "DELETE FROM app.grants WHERE principal_id = $1",
                    &[&owner_id],
                )
                .await
                .unwrap();
            })
        });

        let hooked = Arc::new(Round1HookStore {
            inner: idb.clone(),
            sources_delay: None,
            on_activity_repo: Some(revoke_hook.clone()),
            on_set_category: Some(revoke_hook),
        });
        let clock = Arc::new(AtomicI64::new(T_MS));
        let clk_c = clock.clone();
        let state = InsightsState::with_clock(
            app.clone(),
            Arc::new(store.clone()),
            hooked,
            owner_id,
            ORIGIN.to_owned(),
            None,
            Arc::new(move || clk_c.load(Ordering::SeqCst)),
        );
        let router =
            penatia_app_http::router(app.clone()).merge(penatia_app_http::insights::router(state));

        let send_r = |r: Router, req: Request<Body>| async move {
            let resp = r.oneshot(req).await.unwrap();
            let st = resp.status();
            let h = resp.headers().clone();
            let b = resp
                .into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes()
                .to_vec();
            (st, h, b)
        };

        let fallback = send_r(
            router.clone(),
            Request::builder()
                .method(Method::GET)
                .uri("/api/v1/nope")
                .header(header::HOST, HOST)
                .body(Body::empty())
                .unwrap(),
        )
        .await;

        // 2a. Read error (404 not_found on unknown repo) with owner revoked mid-handler -> fallback 404 (not JSON!)
        let resp_read_err = send_r(
            router.clone(),
            Request::builder()
                .method(Method::GET)
                .uri("/api/v1/insights/activity/repo?repo=fixture/nonexistent")
                .header(header::HOST, HOST)
                .header(header::AUTHORIZATION, format!("Bearer {OWNER_TOKEN}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq_fallback(
            &resp_read_err,
            &fallback,
            "read error response must re-check owner and return fallback 404",
        );

        // Restore grant
        store
            .ensure_grant_on_all(owner_id, Privilege::Admin)
            .await
            .unwrap();

        // 2b. Write error (409 rule_exists) with owner revoked mid-handler -> fallback 404 (not 409!)
        let cli = db.connect_owner().await;
        let row_rule = cli
            .query_one(
                "SELECT t.id, t.version, r.category FROM ledger.transaction t
                 JOIN ledger.rule r ON r.match_type = 'contains' AND r.pattern_key = upper(t.merchant)
                 WHERE t.flow = 'spend' AND t.superseded_by IS NULL AND r.category IS NOT NULL
                 LIMIT 1",
                &[],
            )
            .await
            .unwrap();
        let tx_with_rule: i64 = row_rule.get(0);
        let tx_with_rule_ver: i32 = row_rule.get(1);
        let rule_cur_cat: String = row_rule.get(2);
        let diff_cat = if rule_cur_cat == "Dining" {
            "Groceries"
        } else {
            "Dining"
        };
        let (st_rp, _, raw_rp) = send_r(
            router.clone(),
            Request::builder()
                .method(Method::GET)
                .uri(format!(
                    "/api/v1/insights/ledger/rules/preview?transaction_id={tx_with_rule}&category={diff_cat}"
                ))
                .header(header::HOST, HOST)
                .header(header::AUTHORIZATION, format!("Bearer {OWNER_TOKEN}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st_rp, StatusCode::OK);
        let rp_digest = serde_json::from_slice::<Value>(&raw_rp).unwrap()["preview"]
            .as_str()
            .unwrap()
            .to_owned();
        let resp_write_err = send_r(
            router.clone(),
            Request::builder()
                .method(Method::POST)
                .uri(format!(
                    "/api/v1/insights/ledger/transactions/{tx_with_rule}/category"
                ))
                .header(header::HOST, HOST)
                .header(header::ORIGIN, ORIGIN)
                .header(header::AUTHORIZATION, format!("Bearer {OWNER_TOKEN}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "category": diff_cat,
                        "rule": true,
                        "preview": rp_digest,
                        "expected_version": tx_with_rule_ver
                    }))
                    .unwrap(),
                ))
                .unwrap(),
        )
        .await;
        assert_eq_fallback(
            &resp_write_err,
            &fallback,
            "write 409 error response must re-check owner and return fallback 404",
        );

        // 2c. Locked-grant isolation (Astra Blocking 1):
        //     Hold FOR UPDATE on expiring grant g1 so owner_hold's FOR SHARE blocks.
        //     While blocked, insert a DIFFERENT unlocked non-expiring admin grant g2,
        //     advance clock past g1.expires_at, and release FOR UPDATE.
        //     owner_hold MUST evaluate strictly against its locked row g1 -> reject & rollback!
        store
            .ensure_grant_on_all(owner_id, Privilege::Admin)
            .await
            .unwrap();
        cli.execute(
            "UPDATE app.grants SET expires_at = TIMESTAMPTZ '2026-12-28T01:12:05Z' WHERE principal_id = $1",
            &[&owner_id],
        )
        .await
        .unwrap();

        let mut blocker = db.connect_owner().await;
        let btx = blocker.transaction().await.unwrap();
        let locked_rows = btx
            .query(
                "SELECT id FROM app.grants WHERE principal_id = $1 FOR UPDATE",
                &[&owner_id],
            )
            .await
            .unwrap();
        assert_eq!(locked_rows.len(), 1, "expected 1 locked grant row");

        let r_clone = router.clone();
        let req_tx = Request::builder()
            .method(Method::POST)
            .uri("/api/v1/insights/ledger/transactions")
            .header(header::HOST, HOST)
            .header(header::ORIGIN, ORIGIN)
            .header(header::AUTHORIZATION, format!("Bearer {OWNER_TOKEN}"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                serde_json::to_vec(&json!({
                    "client_id": "00000000-0000-4000-8000-000000009917",
                    "day": "2026-12-28",
                    "merchant": "Locked Grant Test",
                    "amount": "9.99",
                    "flow": "spend",
                    "category": "Dining",
                    "note": "",
                    "account": "dbs-savings"
                }))
                .unwrap(),
            ))
            .unwrap();
        let tx_task = tokio::spawn(async move {
            let resp = r_clone.oneshot(req_tx).await.unwrap();
            let st = resp.status();
            let h = resp.headers().clone();
            let b = resp
                .into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes()
                .to_vec();
            (st, h, b)
        });

        // Wait until owner_hold is genuinely blocked on FOR SHARE on app.grants
        let mut saw_lock = false;
        for _ in 0..80 {
            let cnt: i64 = cli
                .query_one(
                    "SELECT count(*) FROM pg_stat_activity
                     WHERE datname = current_database()
                       AND wait_event_type = 'Lock'
                       AND query LIKE '%FROM app.grants%'",
                    &[],
                )
                .await
                .unwrap()
                .get(0);
            if cnt > 0 {
                saw_lock = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        if !saw_lock {
            btx.rollback().await.unwrap();
            let (st, _, b) = tx_task.await.unwrap();
            panic!(
                "expected owner_hold to block on FOR SHARE on app.grants; tx_task returned {st}: {}",
                String::from_utf8_lossy(&b)
            );
        }

        // Insert a second, unlocked non-expiring admin grant for the same owner
        cli.execute(
            "INSERT INTO app.grants (principal_id, scope, privilege, expires_at)
             VALUES ($1, 'all', 'admin', NULL)",
            &[&owner_id],
        )
        .await
        .unwrap();
        // Advance clock past the locked grant's expiry (01:12:05Z -> 01:12:10Z) BEFORE releasing lock!
        clock.store(T_MS + 10_000, Ordering::SeqCst);
        btx.rollback().await.unwrap();
        drop(blocker);

        let resp_iso = tx_task.await.unwrap();
        assert_eq_fallback(
            &resp_iso,
            &fallback,
            "write must fail closed when its locked grant expired even if another unlocked grant was inserted",
        );
        let committed_rows: i64 = cli
            .query_one(
                "SELECT COUNT(*) FROM ledger.transaction WHERE merchant = 'Locked Grant Test'",
                &[],
            )
            .await
            .unwrap()
            .get(0);
        assert_eq!(
            committed_rows, 0,
            "rolled-back write must leave 0 rows in ledger.transaction"
        );

        drop(cli);
        drop(router);
        drop(idb);
        drop(store);
        drop(app);
        db.drop_db().await;
    }

    // 3. Cumulative 4-second deadline across stages (Astra Finding 4)
    {
        let db = TestDb::create("r1_deadline").await.unwrap();
        let store = Arc::new(db.connect_store().await);
        db.exec_owner(&read_store_fixture("base.sql")).await;
        let idb = db.connect_insights().await;

        let owner_digest = Tokens::digest(OWNER_TOKEN);
        let owner_id = store
            .ensure_principal("user", "owner", &owner_digest)
            .await
            .unwrap();
        store
            .ensure_grant_on_all(owner_id, Privilege::Admin)
            .await
            .unwrap();
        let owner_p = Principal::User(owner_id);
        let mut core = Core::in_memory();
        core.grants_mut()
            .grant(owner_p.clone(), Scope::All, Privilege::Admin, None);
        let mut tokens = Tokens::new();
        tokens.insert(OWNER_TOKEN, owner_p);
        let app = App {
            core: Arc::new(Mutex::new(core)),
            tokens: Arc::new(tokens),
            provision: None,
            catalog: Arc::new(HashMap::new()),
            dispatch: None,
            history: None,
            locations: None,
            updates: None,
            web: None,
        };

        // Stage 1 (entry owner_live): 1.8s (< 4s). Stage 2 (get_sources): 2.3s (< 4s).
        // Combined = 4.1s > 3.75s work deadline -> MUST fail with 503 unavailable in <= 4.5s,
        // while the fast final re-check succeeds inside the reserved 250ms!
        let slow_owner = Arc::new(DelayingOwnerPort {
            inner: store.clone(),
            delay: Duration::from_millis(1_800),
            only_first: true,
            calls: AtomicU64::new(0),
        });
        let slow_store = Arc::new(Round1HookStore {
            inner: idb.clone(),
            sources_delay: Some(Duration::from_millis(2_300)),
            on_activity_repo: None,
            on_set_category: None,
        });
        let state = InsightsState::with_clock(
            app.clone(),
            slow_owner,
            slow_store,
            owner_id,
            ORIGIN.to_owned(),
            None,
            Arc::new(|| T_MS),
        );
        let router =
            penatia_app_http::router(app.clone()).merge(penatia_app_http::insights::router(state));

        let t0 = Instant::now();
        let resp = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/api/v1/insights/sources")
                    .header(header::HOST, HOST)
                    .header(header::AUTHORIZATION, format!("Bearer {OWNER_TOKEN}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let elapsed = t0.elapsed();
        let st = resp.status();
        let cc = resp
            .headers()
            .get(header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_owned();
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            st,
            StatusCode::SERVICE_UNAVAILABLE,
            "cumulative timeout -> 503: {v}"
        );
        assert_eq!(v["code"], "unavailable");
        assert_eq!(cc, "no-store");
        assert!(
            elapsed < Duration::from_millis(4_500),
            "cumulative 4s deadline should bound total duration, took {elapsed:?}"
        );

        drop(router);
        drop(idb);
        drop(store);
        drop(app);
        db.drop_db().await;
    }

    // 4. Wire error bodies, Host `+` port rejection, non-reading unauthorized streaming body,
    //    and revoked/expired/rotated-digest DB checks across ALL 19 bearer routes
    {
        let pdir = TempDir::new("r1_wire");
        std::fs::write(pdir.path().join("module.js"), "export default {};").unwrap();
        std::fs::write(pdir.path().join("module.css"), ".a {}").unwrap();
        let h = Harness::build("r1_wire", true, None, Some(pdir.path().to_path_buf()), None)
            .await
            .unwrap();
        let fallback = h
            .send(
                Request::builder()
                    .method(Method::GET)
                    .uri("/api/v1/nope")
                    .header(header::HOST, HOST)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await;

        // 4a. Host with `+` in port -> fallback 404 (Astra Finding 5)
        let resp_plus = h
            .send(
                Request::builder()
                    .method(Method::GET)
                    .uri("/api/v1/insights/sources")
                    .header(header::HOST, "127.0.0.1:+18080")
                    .header(header::AUTHORIZATION, format!("Bearer {OWNER_TOKEN}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await;
        assert_eq_fallback(&resp_plus, &fallback, "Host with +port must be rejected");

        // 4b. Unauthorized 2 MiB streaming body MUST NOT be polled before gate rejection (Astra Finding 17)
        let polled_unauth = Arc::new(AtomicBool::new(false));
        let p_u = polled_unauth.clone();
        let tracked_unauth =
            http_body_util::Full::new(axum::body::Bytes::from(vec![b'a'; 2 * 1024 * 1024]))
                .map_frame(move |f| {
                    p_u.store(true, Ordering::SeqCst);
                    f
                });
        let resp_unauth_stream = h
            .send(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/v1/insights/ledger/transactions")
                    .header(header::HOST, HOST)
                    .header(header::ORIGIN, ORIGIN)
                    .header(header::AUTHORIZATION, format!("Bearer {ADMIN2_TOKEN}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::new(tracked_unauth))
                    .unwrap(),
            )
            .await;
        assert_eq_fallback(
            &resp_unauth_stream,
            &fallback,
            "unauth streaming 2 MiB body",
        );
        assert!(
            !polled_unauth.load(Ordering::SeqCst),
            "unauthorized request body must NOT be read before gate rejects"
        );

        // Non-vacuous control: same 2 MiB stream as OWNER IS read and returns 413 too_large
        let polled_owner = Arc::new(AtomicBool::new(false));
        let p_o = polled_owner.clone();
        let tracked_owner =
            http_body_util::Full::new(axum::body::Bytes::from(vec![b'a'; 2 * 1024 * 1024]))
                .map_frame(move |f| {
                    p_o.store(true, Ordering::SeqCst);
                    f
                });
        let (st_413_json, hdr_413_json, raw_413_json) = h
            .send(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/v1/insights/ledger/transactions")
                    .header(header::HOST, HOST)
                    .header(header::ORIGIN, ORIGIN)
                    .header(header::AUTHORIZATION, format!("Bearer {OWNER_TOKEN}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::new(tracked_owner))
                    .unwrap(),
            )
            .await;
        assert!(
            polled_owner.load(Ordering::SeqCst),
            "owner body probe must fire"
        );
        assert_eq!(st_413_json, StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(hdr_413_json.get(header::CACHE_CONTROL).unwrap(), "no-store");
        assert_eq!(
            serde_json::from_slice::<Value>(&raw_413_json).unwrap()["code"],
            "too_large"
        );

        // 4c. CSV > 1 MiB -> 413 too_large
        let (st_413_csv, _, raw_413_csv) = h
            .send(h.owner_csv(
                "/api/v1/insights/ledger/imports/preview?account=dbs-savings&name=big.csv",
                vec![b'x'; 1_048_577],
            ))
            .await;
        assert_eq!(st_413_csv, StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(
            serde_json::from_slice::<Value>(&raw_413_csv).unwrap()["code"],
            "too_large"
        );

        // 4d. 415 unsupported_media_type on JSON and CSV endpoints
        let (st_415_j, _, raw_415_j) = h
            .send(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/v1/insights/ledger/transactions")
                    .header(header::HOST, HOST)
                    .header(header::ORIGIN, ORIGIN)
                    .header(header::AUTHORIZATION, format!("Bearer {OWNER_TOKEN}"))
                    .header(header::CONTENT_TYPE, "text/plain")
                    .body(Body::from("{}"))
                    .unwrap(),
            )
            .await;
        assert_eq!(st_415_j, StatusCode::UNSUPPORTED_MEDIA_TYPE);
        assert_eq!(
            serde_json::from_slice::<Value>(&raw_415_j).unwrap()["code"],
            "unsupported_media_type"
        );

        let (st_415_c, _, raw_415_c) = h
            .send(h.owner_json(
                Method::POST,
                "/api/v1/insights/ledger/imports/preview?account=dbs-savings&name=delta.csv",
                &json!({}),
            ))
            .await;
        assert_eq!(st_415_c, StatusCode::UNSUPPORTED_MEDIA_TYPE);
        assert_eq!(
            serde_json::from_slice::<Value>(&raw_415_c).unwrap()["code"],
            "unsupported_media_type"
        );

        // 4e. 400 bad_request with "field" on missing required category, explicit null on
        //     non-nullable fields, invalid enum values, unknown field, duplicate key, and
        //     invalid percent-encoded UTF-8 path (Astra Finding 13, Fable Minor 15, 19)
        let cli = h.db.connect_owner().await;
        let manual_tx: i64 = cli
            .query_one(
                "SELECT id FROM ledger.transaction WHERE origin = 'manual' AND superseded_by IS NULL LIMIT 1",
                &[],
            )
            .await
            .unwrap()
            .get(0);
        let bank_row = cli
            .query_one(
                "SELECT id, version FROM ledger.transaction WHERE origin = 'csv' AND amount < 0 AND superseded_by IS NULL AND duplicate_of IS NULL LIMIT 1",
                &[],
            )
            .await
            .unwrap();
        let bank_tx: i64 = bank_row.get(0);
        let bank_tx_ver: i32 = bank_row.get(1);
        let rule_row = cli
            .query_one(
                "SELECT t.id, t.version, r.category FROM ledger.transaction t
                 JOIN ledger.rule r ON r.match_type = 'contains' AND r.pattern_key = upper(t.merchant)
                 WHERE t.flow = 'spend' AND t.superseded_by IS NULL AND r.category IS NOT NULL
                 LIMIT 1",
                &[],
            )
            .await
            .unwrap();
        let rule_tx: i64 = rule_row.get(0);
        let rule_tx_ver: i32 = rule_row.get(1);
        let rule_tx_cat: String = rule_row.get(2);
        let diff_cat_wire = if rule_tx_cat == "Dining" {
            "Groceries"
        } else {
            "Dining"
        };

        for (label, method, uri, body_str, expect_field) in [
            (
                "missing category",
                Method::POST,
                "/api/v1/insights/ledger/transactions".to_owned(),
                r#"{"client_id":"00000000-0000-4000-8000-000000009918","day":"2026-12-28","merchant":"Test","amount":"5.00","flow":"spend","note":""}"#,
                "category",
            ),
            (
                "explicit null flow on patch",
                Method::PATCH,
                format!("/api/v1/insights/ledger/transactions/{manual_tx}"),
                r#"{"expected_version":1,"flow":null}"#,
                "flow",
            ),
            (
                "invalid enum flow",
                Method::POST,
                "/api/v1/insights/ledger/transactions".to_owned(),
                r#"{"client_id":"00000000-0000-4000-8000-000000009918","day":"2026-12-28","merchant":"Test","amount":"5.00","flow":"bogus","category":"Dining","note":""}"#,
                "flow",
            ),
            (
                "invalid enum resolution",
                Method::POST,
                format!("/api/v1/insights/ledger/transactions/{manual_tx}/duplicate"),
                r#"{"resolution":"bogus","expected_version":1,"original_expected_version":1}"#,
                "resolution",
            ),
            (
                "invalid enum decision",
                Method::PUT,
                "/api/v1/insights/ledger/subscriptions/SPOTIFY?month=2026-12".to_owned(),
                r#"{"decision":"bogus"}"#,
                "decision",
            ),
            (
                "unknown field",
                Method::POST,
                "/api/v1/insights/ledger/transactions".to_owned(),
                r#"{"client_id":"00000000-0000-4000-8000-000000009918","day":"2026-12-28","merchant":"Test","amount":"5.00","flow":"spend","category":null,"note":"","extra_key":1}"#,
                "extra_key",
            ),
            (
                "duplicate key",
                Method::POST,
                "/api/v1/insights/ledger/transactions".to_owned(),
                r#"{"client_id":"00000000-0000-4000-8000-000000009918","day":"2026-12-28","merchant":"Test","amount":"5.00","flow":"spend","category":null,"category":"Dining","note":""}"#,
                "category",
            ),
            (
                "numeric amount",
                Method::POST,
                "/api/v1/insights/ledger/transactions".to_owned(),
                r#"{"client_id":"00000000-0000-4000-8000-000000009918","day":"2026-12-28","merchant":"Test","amount":5.00,"flow":"spend","category":null,"note":""}"#,
                "amount",
            ),
            (
                "string expected_version",
                Method::PATCH,
                format!("/api/v1/insights/ledger/transactions/{manual_tx}"),
                r#"{"expected_version":"1","note":"x"}"#,
                "expected_version",
            ),
            (
                "missing expected_version",
                Method::PATCH,
                format!("/api/v1/insights/ledger/transactions/{manual_tx}"),
                r#"{"note":"x"}"#,
                "expected_version",
            ),
            (
                "text in place of a boolean",
                Method::POST,
                format!("/api/v1/insights/ledger/transactions/{manual_tx}/category"),
                r#"{"category":"Dining","rule":"no","expected_version":1}"#,
                "rule",
            ),
            (
                "fractional original version",
                Method::POST,
                format!("/api/v1/insights/ledger/transactions/{manual_tx}/duplicate"),
                r#"{"resolution":"same","expected_version":1,"original_expected_version":1.5}"#,
                "original_expected_version",
            ),
            (
                "null amount",
                Method::POST,
                "/api/v1/insights/wealth/balances".to_owned(),
                r#"{"holding_id":"sgd","amount":null,"day":"2026-12-28"}"#,
                "amount",
            ),
            (
                "object with a repeated key in place of a price",
                Method::POST,
                "/api/v1/insights/wealth/prices".to_owned(),
                r#"{"holding_id":"qqq","price":{"a":1,"a":2},"day":"2026-12-28"}"#,
                "price",
            ),
            (
                "a value that quotes another field's error text",
                Method::POST,
                "/api/v1/insights/ledger/transactions".to_owned(),
                r#"{"client_id":"00000000-0000-4000-8000-000000009918","day":"2026-12-28","merchant":"Test","amount":"5.00","flow":"missing field `day`","category":null,"note":""}"#,
                "flow",
            ),
        ] {
            let (st, hdr, raw) = h
                .send(
                    Request::builder()
                        .method(method)
                        .uri(uri)
                        .header(header::HOST, HOST)
                        .header(header::ORIGIN, ORIGIN)
                        .header(header::AUTHORIZATION, format!("Bearer {OWNER_TOKEN}"))
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(body_str.to_owned()))
                        .unwrap(),
                )
                .await;
            assert_eq!(st, StatusCode::BAD_REQUEST, "{label}: expected 400");
            assert_eq!(hdr.get(header::CACHE_CONTROL).unwrap(), "no-store");
            let v: Value = serde_json::from_slice(&raw).unwrap();
            assert_eq!(v["code"], "bad_request", "{label}: {v}");
            assert_eq!(v["field"], expect_field, "{label}: {v}");
        }

        // Invalid UTF-8 percent-encoded path -> JSON 400 bad_request with no-store (never plain text!)
        let (st_utf8, hdr_utf8, raw_utf8) = h
            .send(h.owner_json(
                Method::PUT,
                "/api/v1/insights/ledger/subscriptions/%FF?month=2026-12",
                &json!({"decision": "confirmed"}),
            ))
            .await;
        assert_eq!(st_utf8, StatusCode::BAD_REQUEST);
        assert_eq!(hdr_utf8.get(header::CACHE_CONTROL).unwrap(), "no-store");
        let v_utf8: Value = serde_json::from_slice(&raw_utf8).unwrap();
        assert_eq!(v_utf8["code"], "bad_request");

        // 4f. 409 conflict (stale version), 409 rule_exists, 422 invalid_transition,
        //     422 unknown_layout (0 rows written), 409 preview_changed, 409 already_imported
        let (st_conf, _, raw_conf) = h
            .send(h.owner_json(
                Method::PATCH,
                &format!("/api/v1/insights/ledger/transactions/{manual_tx}"),
                &json!({"expected_version": 999, "note": "stale"}),
            ))
            .await;
        assert_eq!(st_conf, StatusCode::CONFLICT);
        assert_eq!(
            serde_json::from_slice::<Value>(&raw_conf).unwrap()["code"],
            "conflict"
        );

        let (st_prev_r, _, raw_prev_r) = h
            .send(h.owner_req(
                Method::GET,
                &format!(
                    "/api/v1/insights/ledger/rules/preview?transaction_id={rule_tx}&category={diff_cat_wire}"
                ),
            ))
            .await;
        assert_eq!(st_prev_r, StatusCode::OK);
        let rp_wire = serde_json::from_slice::<Value>(&raw_prev_r).unwrap()["preview"]
            .as_str()
            .unwrap()
            .to_owned();
        let (st_re, _, raw_re) = h
            .send(h.owner_json(
                Method::POST,
                &format!("/api/v1/insights/ledger/transactions/{rule_tx}/category"),
                &json!({
                    "category": diff_cat_wire,
                    "rule": true,
                    "preview": rp_wire,
                    "expected_version": rule_tx_ver
                }),
            ))
            .await;
        assert_eq!(st_re, StatusCode::CONFLICT);
        let v_re: Value = serde_json::from_slice(&raw_re).unwrap();
        assert_eq!(v_re["code"], "rule_exists");
        assert_eq!(v_re["category"], json!(rule_tx_cat), "{v_re}");
        assert_eq!(v_re["flow"], Value::Null, "{v_re}");

        // Debit bank row -> flow: income returns 422 invalid_transition
        let (st_tr, _, raw_tr) = h
            .send(h.owner_json(
                Method::PATCH,
                &format!("/api/v1/insights/ledger/transactions/{bank_tx}"),
                &json!({
                    "expected_version": bank_tx_ver,
                    "flow": "income"
                }),
            ))
            .await;
        assert_eq!(st_tr, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(
            serde_json::from_slice::<Value>(&raw_tr).unwrap()["code"],
            "invalid_transition"
        );

        let imports_before: i64 = cli
            .query_one("SELECT COUNT(*) FROM ledger.import_batch", &[])
            .await
            .unwrap()
            .get(0);
        let (st_ul, _, raw_ul) = h
            .send(h.owner_csv(
                "/api/v1/insights/ledger/imports/preview?account=dbs-savings&name=bad.csv",
                b"Wrong Col 1,Wrong Col 2\n1,2\n".to_vec(),
            ))
            .await;
        assert_eq!(st_ul, StatusCode::UNPROCESSABLE_ENTITY);
        let v_ul: Value = serde_json::from_slice(&raw_ul).unwrap();
        assert_eq!(v_ul["code"], "unknown_layout");
        assert_eq!(v_ul["columns_found"], json!(["Wrong Col 1", "Wrong Col 2"]));
        assert_eq!(
            v_ul["columns_required"],
            json!([
                "Transaction Date",
                "Reference",
                "Debit Amount",
                "Credit Amount"
            ])
        );
        let imports_after: i64 = cli
            .query_one("SELECT COUNT(*) FROM ledger.import_batch", &[])
            .await
            .unwrap()
            .get(0);
        assert_eq!(
            imports_after, imports_before,
            "unknown_layout must write 0 rows"
        );

        let csv_bytes = read_store_fixture_bytes("dbs-savings-dec-clean.csv");
        // Preview once to get real sha256 + preview digest
        let (st_prev, _, raw_prev) = h
            .send(h.owner_csv(
                "/api/v1/insights/ledger/imports/preview?account=dbs-savings&name=dbs-savings-dec-clean.csv",
                csv_bytes.clone(),
            ))
            .await;
        assert_eq!(st_prev, StatusCode::OK);
        let prev_v: Value = serde_json::from_slice(&raw_prev).unwrap();
        let sha256 = prev_v["sha256"].as_str().unwrap().to_owned();
        let digest = prev_v["preview"].as_str().unwrap().to_owned();

        // Commit with wrong preview digest -> 409 preview_changed
        let (st_pc, _, raw_pc) = h
            .send(h.owner_csv(
                &format!(
                    "/api/v1/insights/ledger/imports?account=dbs-savings&name=dbs-savings-dec-clean.csv&sha256={sha256}&preview=0000000000000000000000000000000000000000000000000000000000000000"
                ),
                csv_bytes.clone(),
            ))
            .await;
        assert_eq!(st_pc, StatusCode::CONFLICT);
        assert_eq!(
            serde_json::from_slice::<Value>(&raw_pc).unwrap()["code"],
            "preview_changed"
        );

        // Commit with real digest -> 200 OK, then re-commit -> 409 already_imported with imported_at
        let (st_ok, _, _) = h
            .send(h.owner_csv(
                &format!(
                    "/api/v1/insights/ledger/imports?account=dbs-savings&name=dbs-savings-dec-clean.csv&sha256={sha256}&preview={digest}"
                ),
                csv_bytes.clone(),
            ))
            .await;
        assert_eq!(st_ok, StatusCode::CREATED);
        let (st_ai, _, raw_ai) = h
            .send(h.owner_csv(
                &format!(
                    "/api/v1/insights/ledger/imports?account=dbs-savings&name=dbs-savings-dec-clean.csv&sha256={sha256}&preview={digest}"
                ),
                csv_bytes,
            ))
            .await;
        assert_eq!(st_ai, StatusCode::CONFLICT);
        let v_ai: Value = serde_json::from_slice(&raw_ai).unwrap();
        assert_eq!(v_ai["code"], "already_imported");
        assert_eq!(v_ai["imported_at"].as_i64(), Some(T_MS));

        // 4g. Revoked / expired / rotated-digest DB checks across ALL 19 bearer routes (Fable Minor 23)
        let all_bearer_routes: Vec<(Method, &str)> = vec![
            (Method::GET, "/api/v1/modules"),
            (Method::GET, "/api/v1/insights/sources"),
            (Method::GET, "/api/v1/insights/today"),
            (Method::GET, "/api/v1/insights/activity"),
            (Method::GET, "/api/v1/insights/activity/day?day=2026-12-28"),
            (
                Method::GET,
                "/api/v1/insights/activity/repo?repo=fixture/penatia",
            ),
            (Method::GET, "/api/v1/insights/spending/work"),
            (Method::GET, "/api/v1/insights/spending/personal"),
            (
                Method::GET,
                "/api/v1/insights/ledger/rules/preview?transaction_id=1&category=Dining",
            ),
            (Method::POST, "/api/v1/insights/ledger/transactions"),
            (Method::PATCH, "/api/v1/insights/ledger/transactions/1"),
            (
                Method::POST,
                "/api/v1/insights/ledger/transactions/1/category",
            ),
            (
                Method::POST,
                "/api/v1/insights/ledger/transactions/1/duplicate",
            ),
            (Method::PUT, "/api/v1/insights/ledger/subscriptions/X"),
            (Method::POST, "/api/v1/insights/ledger/imports/preview"),
            (Method::POST, "/api/v1/insights/ledger/imports"),
            (Method::GET, "/api/v1/insights/wealth"),
            (Method::POST, "/api/v1/insights/wealth/balances"),
            (Method::POST, "/api/v1/insights/wealth/prices"),
        ];
        assert_eq!(all_bearer_routes.len(), 19);

        // (i) Expired grant across all 19 routes
        cli.execute(
            "UPDATE app.grants SET expires_at = TIMESTAMPTZ '2026-12-28T01:12:00Z' WHERE principal_id = $1",
            &[&h.owner_id],
        )
        .await
        .unwrap();
        for (m, p) in &all_bearer_routes {
            let r = h.send(h.owner_req(m.clone(), p)).await;
            assert_eq_fallback(&r, &fallback, &format!("expired grant {m} {p}"));
        }
        cli.execute(
            "UPDATE app.grants SET expires_at = NULL WHERE principal_id = $1",
            &[&h.owner_id],
        )
        .await
        .unwrap();

        // (ii) Revoked grant across all 19 routes
        cli.execute(
            "DELETE FROM app.grants WHERE principal_id = $1",
            &[&h.owner_id],
        )
        .await
        .unwrap();
        for (m, p) in &all_bearer_routes {
            let r = h.send(h.owner_req(m.clone(), p)).await;
            assert_eq_fallback(&r, &fallback, &format!("revoked grant {m} {p}"));
        }
        h.store
            .ensure_grant_on_all(h.owner_id, Privilege::Admin)
            .await
            .unwrap();

        // (iii) Rotated token digest in DB across all 19 routes
        let rotated = Tokens::digest("rotated-other-secret");
        cli.execute(
            "UPDATE app.principals SET token_sha256 = $1 WHERE id = $2",
            &[&rotated.as_slice(), &h.owner_id],
        )
        .await
        .unwrap();
        for (m, p) in &all_bearer_routes {
            let r = h.send(h.owner_req(m.clone(), p)).await;
            assert_eq_fallback(&r, &fallback, &format!("rotated digest {m} {p}"));
        }
        cli.execute(
            "UPDATE app.principals SET token_sha256 = $1 WHERE id = $2",
            &[&Tokens::digest(OWNER_TOKEN).as_slice(), &h.owner_id],
        )
        .await
        .unwrap();
        let (st_back, _, _) = h
            .send(h.owner_req(Method::GET, "/api/v1/insights/sources"))
            .await;
        assert_eq!(st_back, StatusCode::OK, "restored digest passes again");

        // (iv) Revoked principal across all 19 routes
        cli.execute(
            "UPDATE app.principals SET revoked_at = TIMESTAMPTZ '2026-12-28T01:12:00Z' WHERE id = $1",
            &[&h.owner_id],
        )
        .await
        .unwrap();
        for (m, p) in &all_bearer_routes {
            let r = h.send(h.owner_req(m.clone(), p)).await;
            assert_eq_fallback(&r, &fallback, &format!("revoked principal {m} {p}"));
        }

        drop(cli);
        h.teardown().await;
    }

    lock.release().await;
}

// ============================================================================
// 5. A grant without end admits writes; a lock wait that times out refuses the
//    write but does not count against the owner's tickets
// ============================================================================

#[tokio::test]
async fn review_round2_endless_grant_and_lock_timeout_keep_the_owner() {
    let Some(base_url) = std::env::var("PENATIA_TEST_DATABASE_URL")
        .ok()
        .filter(|v| !v.is_empty())
    else {
        eprintln!("skipped: PENATIA_TEST_DATABASE_URL is not set");
        return;
    };
    let lock = RoleLock::acquire(&base_url).await;
    let pdir = TempDir::new("mod_lock");
    std::fs::write(pdir.path().join("module.js"), "export default {};").unwrap();
    std::fs::write(pdir.path().join("module.css"), ".a {}").unwrap();
    let dir = Some(pdir.path().to_path_buf());
    let h = Harness::build("r2_lock", true, None, dir, None)
        .await
        .unwrap();
    let mut owner = h.db.connect_owner().await;
    let add = |n: u32| {
        let body = json!({
            "client_id": format!("00000000-0000-4000-8000-0000000077{n:02}"),
            "merchant": "Endless", "amount": "1.00", "day": "2026-12-28",
            "flow": "spend", "category": null, "note": "", "account": "dbs-savings"
        });
        h.send(h.owner_json(Method::POST, "/api/v1/insights/ledger/transactions", &body))
    };
    let update =
        "UPDATE app.grants SET expires_at = ($2::text)::timestamptz WHERE principal_id = $1";

    owner
        .execute(update, &[&h.owner_id, &"infinity"])
        .await
        .unwrap();
    assert_eq!(add(1).await.0, StatusCode::CREATED);
    owner
        .execute(update, &[&h.owner_id, &"-infinity"])
        .await
        .unwrap();
    assert_eq!(add(2).await.0, StatusCode::NOT_FOUND);
    owner
        .execute(update, &[&h.owner_id, &"infinity"])
        .await
        .unwrap();

    let (_, _, raw) = h.send(h.owner_req(Method::GET, "/api/v1/modules")).await;
    let modules: Value = serde_json::from_slice(&raw).unwrap();
    let script = modules["modules"][0]["script"].as_str().unwrap().to_owned();
    let asset = || {
        h.send(
            Request::builder()
                .uri(&script)
                .header(header::HOST, HOST)
                .body(Body::empty())
                .unwrap(),
        )
    };
    assert_eq!(asset().await.0, StatusCode::OK);

    let tx = owner.transaction().await.unwrap();
    tx.query(
        "SELECT id FROM app.grants WHERE principal_id = $1 FOR UPDATE",
        &[&h.owner_id],
    )
    .await
    .unwrap();
    let refused = add(3).await;
    tx.rollback().await.unwrap();
    assert_unavailable(&refused, "a write that waits too long");
    let stored: i64 = owner
        .query_one(
            "SELECT count(*) FROM ledger.transaction WHERE merchant = 'Endless'",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(stored, 1);
    assert_eq!(asset().await.0, StatusCode::OK, "the ticket still works");

    drop(owner);
    h.teardown().await;
    lock.release().await;
}

// ============================================================================
// 5b. A database that cannot answer the owner's check is not a refusal
// ============================================================================

fn assert_unavailable(resp: &(StatusCode, HeaderMap, Vec<u8>), label: &str) {
    let text = String::from_utf8_lossy(&resp.2);
    assert_eq!(resp.0, StatusCode::SERVICE_UNAVAILABLE, "{label}: {text}");
    let body: Value = serde_json::from_slice(&resp.2).unwrap();
    assert_eq!(
        body,
        json!({ "error": "insights data temporarily unavailable", "code": "unavailable" }),
        "{label}"
    );
    assert_eq!(resp.1[header::CACHE_CONTROL], "no-store", "{label}");
    assert!(
        !resp.1.contains_key(header::RETRY_AFTER),
        "{label}: the contract names no retry time"
    );
}

/// What the database says when the owner is checked.
#[derive(Clone, Copy, Debug, PartialEq)]
enum OwnerAnswer {
    Live,
    Refused,
    Broken,
    Silent,
}

/// Answers the first check, every later check and the lock separately.
struct ScriptedOwnerPort {
    inner: Arc<Store>,
    script: Mutex<(OwnerAnswer, OwnerAnswer, OwnerAnswer)>,
    calls: AtomicU64,
}

impl ScriptedOwnerPort {
    fn set(&self, first: OwnerAnswer, later: OwnerAnswer, hold: OwnerAnswer) {
        *self.script.lock().unwrap() = (first, later, hold);
        self.calls.store(0, Ordering::SeqCst);
    }
}

impl OwnerLivePort for ScriptedOwnerPort {
    fn owner_live(
        &self,
        owner_id: i64,
        token_digest: Option<[u8; 32]>,
        now_ms: i64,
    ) -> BoxFuture<'_, Result<bool, InsightsError>> {
        let script = *self.script.lock().unwrap();
        let answer = if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
            script.0
        } else {
            script.1
        };
        Box::pin(async move {
            match answer {
                OwnerAnswer::Live => self.inner.owner_live(owner_id, token_digest, now_ms).await,
                OwnerAnswer::Refused => Ok(false),
                OwnerAnswer::Broken => Err(InsightsError::Unavailable("driver text".to_owned())),
                OwnerAnswer::Silent => std::future::pending().await,
            }
        })
    }

    fn owner_hold(
        &self,
        owner_id: i64,
        token_digest: [u8; 32],
        clock: Box<dyn Fn() -> i64 + Send + Sync>,
    ) -> BoxFuture<'_, Result<OwnerHoldResult, InsightsError>> {
        let answer = self.script.lock().unwrap().2;
        Box::pin(async move {
            match answer {
                OwnerAnswer::Live => self.inner.owner_hold(owner_id, token_digest, clock).await,
                OwnerAnswer::Refused => Ok(None),
                OwnerAnswer::Broken => Err(InsightsError::Unavailable("driver text".to_owned())),
                OwnerAnswer::Silent => std::future::pending().await,
            }
        })
    }
}

#[tokio::test]
async fn review_round4_a_database_without_an_answer_is_unavailable_not_absent() {
    use OwnerAnswer::{Broken, Live, Refused, Silent};
    let Some(base_url) = std::env::var("PENATIA_TEST_DATABASE_URL")
        .ok()
        .filter(|v| !v.is_empty())
    else {
        eprintln!("skipped: PENATIA_TEST_DATABASE_URL is not set");
        return;
    };
    let lock = RoleLock::acquire(&base_url).await;
    let pdir = TempDir::new("mod_down");
    std::fs::write(pdir.path().join("module.js"), "export default {};").unwrap();
    std::fs::write(pdir.path().join("module.css"), ".a {}").unwrap();
    let mut h = Harness::build("r4_down", true, None, None, None)
        .await
        .unwrap();
    let port = Arc::new(ScriptedOwnerPort {
        inner: Arc::new(h.store.clone()),
        script: Mutex::new((Live, Live, Live)),
        calls: AtomicU64::new(0),
    });
    let state = InsightsState::with_clock(
        h.app.clone(),
        port.clone(),
        Arc::new(h.idb.clone()),
        h.owner_id,
        ORIGIN.to_owned(),
        Some(pdir.path().to_path_buf()),
        Arc::new(|| T_MS),
    );
    h.router =
        penatia_app_http::router(h.app.clone()).merge(penatia_app_http::insights::router(state));
    let owner = h.db.connect_owner().await;
    let stored = || async {
        owner
            .query_one(
                "SELECT count(*) FROM ledger.transaction WHERE merchant = 'Down'",
                &[],
            )
            .await
            .unwrap()
            .get::<_, i64>(0)
    };
    let add = |n: u32| {
        let body = json!({
            "client_id": format!("00000000-0000-4000-8000-0000000078{n:02}"),
            "merchant": "Down", "amount": "1.00", "day": "2026-12-28",
            "flow": "spend", "category": null, "note": "", "account": "dbs-savings"
        });
        h.send(h.owner_json(Method::POST, "/api/v1/insights/ledger/transactions", &body))
    };
    let fallback = h.send(h.owner_req(Method::GET, "/api/v1/nope")).await;
    assert_eq!(fallback.0, StatusCode::NOT_FOUND);

    let (_, _, raw) = h.send(h.owner_req(Method::GET, "/api/v1/modules")).await;
    let modules: Value = serde_json::from_slice(&raw).unwrap();
    let script = modules["modules"][0]["script"].as_str().unwrap().to_owned();
    let asset = || {
        h.send(
            Request::builder()
                .uri(&script)
                .header(header::HOST, HOST)
                .body(Body::empty())
                .unwrap(),
        )
    };

    let reads = [
        "/api/v1/insights/sources",
        "/api/v1/insights/today",
        "/api/v1/insights/sources?unknown=1",
        "/api/v1/modules",
    ];
    // The first check and the repeated one, each with an error.
    for script in [(Broken, Live, Live), (Live, Broken, Live)] {
        for path in reads {
            port.set(script.0, script.1, script.2);
            let resp = h.send(h.owner_req(Method::GET, path)).await;
            assert_unavailable(&resp, &format!("{path} {script:?}"));
        }
        port.set(script.0, script.1, script.2);
        assert_unavailable(&asset().await, &format!("module file {script:?}"));
    }
    // No answer within the time of the request.
    for script in [(Silent, Live, Live), (Live, Silent, Live)] {
        port.set(script.0, script.1, script.2);
        let resp = h
            .send(h.owner_req(Method::GET, "/api/v1/insights/sources"))
            .await;
        assert_unavailable(&resp, &format!("sources {script:?}"));
    }
    // The lock before a commit: nothing is stored.
    port.set(Live, Live, Broken);
    assert_unavailable(&add(1).await, "write, lock fails");
    port.set(Broken, Broken, Broken);
    assert_unavailable(&add(2).await, "write, first check fails");
    assert_eq!(stored().await, 0);

    // The earlier parts of the check still decide first.
    port.set(Broken, Broken, Broken);
    for (host, origin, token) in [
        (HOST, None, "wrong"),
        (HOST, None, ADMIN2_TOKEN),
        (HOST, None, READER_TOKEN),
        ("example.org", None, OWNER_TOKEN),
        (HOST, Some("http://example.org"), OWNER_TOKEN),
    ] {
        let mut req = Request::builder()
            .uri("/api/v1/insights/sources")
            .header(header::HOST, host)
            .header(header::AUTHORIZATION, format!("Bearer {token}"));
        if let Some(origin) = origin {
            req = req.header(header::ORIGIN, origin);
        }
        let resp = h.send(req.body(Body::empty()).unwrap()).await;
        assert_eq_fallback(&resp, &fallback, &format!("{host} {origin:?} {token}"));
    }

    // None of this counted against the owner's ticket; a real refusal does.
    port.set(Live, Live, Live);
    assert_eq!(asset().await.0, StatusCode::OK, "the ticket still works");
    port.set(Live, Live, Refused);
    assert_eq_fallback(&add(3).await, &fallback, "write, lock refuses");
    port.set(Live, Live, Live);
    assert_eq_fallback(&asset().await, &fallback, "ticket after a refusal");
    for script in [(Refused, Live, Live), (Live, Refused, Live)] {
        port.set(script.0, script.1, script.2);
        let resp = h
            .send(h.owner_req(Method::GET, "/api/v1/insights/sources"))
            .await;
        assert_eq_fallback(&resp, &fallback, &format!("sources {script:?}"));
    }
    assert_eq!(stored().await, 0);
    port.set(Live, Live, Live);
    assert_eq!(add(4).await.0, StatusCode::CREATED);

    drop(owner);
    drop(port);
    h.teardown().await;
    lock.release().await;
}

/// The owner is told when a file of the module cannot be served, whichever it is,
/// and gets the module as soon as both files are there. Nobody else learns of it.
#[tokio::test]
async fn review_round5_an_incomplete_module_is_unavailable_for_the_owner_alone() {
    let Some(base_url) = std::env::var("PENATIA_TEST_DATABASE_URL")
        .ok()
        .filter(|v| !v.is_empty())
    else {
        eprintln!("skipped: PENATIA_TEST_DATABASE_URL is not set");
        return;
    };
    let lock = RoleLock::acquire(&base_url).await;
    let web = TempDir::new("mod_parts");
    let dir = web.path().join("web-private");
    let (script, style) = (dir.join("module.js"), dir.join("module.css"));
    let h = Harness::build("r5_module", true, None, Some(dir.clone()), None)
        .await
        .unwrap();
    // The same gateway with Insights switched off.
    let off = penatia_app_http::router(h.app.clone());
    let fallback = h.send(h.owner_req(Method::GET, "/api/v1/nope")).await;
    assert_eq!(fallback.0, StatusCode::NOT_FOUND);

    let request = |host: &str, token: Option<&str>| {
        let mut req = Request::builder()
            .uri("/api/v1/modules")
            .header(header::HOST, host);
        if let Some(token) = token {
            req = req.header(header::AUTHORIZATION, format!("Bearer {token}"));
        }
        req.body(Body::empty()).unwrap()
    };
    let check = |label: &'static str, served: bool| {
        let (h, off, fallback, request) = (&h, &off, &fallback, &request);
        async move {
            let owner = h.send(request(HOST, Some(OWNER_TOKEN))).await;
            if served {
                assert_eq!(owner.0, StatusCode::OK, "{label}");
                let body: Value = serde_json::from_slice(&owner.2).unwrap();
                let module = &body["modules"][0];
                for (field, content) in [("script", "export default {};"), ("style", ".a {}")] {
                    let path = module[field].as_str().unwrap();
                    let (status, _, bytes) = h.send(h.owner_req(Method::GET, path)).await;
                    assert_eq!(status, StatusCode::OK, "{label} {field}");
                    assert_eq!(bytes, content.as_bytes(), "{label} {field}");
                }
            } else {
                assert_unavailable(&owner, label);
            }
            for (who, host, token) in [
                ("no token", HOST, None),
                ("wrong token", HOST, Some("wrong")),
                ("second admin", HOST, Some(ADMIN2_TOKEN)),
                ("reader", HOST, Some(READER_TOKEN)),
                ("foreign host", "example.org", Some(OWNER_TOKEN)),
            ] {
                let resp = h.send(request(host, token)).await;
                assert_eq_fallback(&resp, fallback, &format!("{label}, {who}"));
            }
            for token in [None, Some(OWNER_TOKEN), Some(ADMIN2_TOKEN)] {
                let resp = off.clone().oneshot(request(HOST, token)).await.unwrap();
                let (parts, body) = resp.into_parts();
                let bytes = body.collect().await.unwrap().to_bytes().to_vec();
                let resp = (parts.status, parts.headers, bytes);
                assert_eq_fallback(&resp, fallback, &format!("{label}, switched off"));
            }
        }
    };

    check("no directory", false).await;
    std::fs::create_dir(&dir).unwrap();
    check("no file", false).await;
    std::fs::write(&style, ".a {}").unwrap();
    check("no script", false).await;
    std::fs::write(&script, "export default {};").unwrap();
    check("both files", true).await;
    for file in [&script, &style] {
        let content = std::fs::read(file).unwrap();
        std::fs::remove_file(file).unwrap();
        check("a file was taken away", false).await;
        std::fs::create_dir(file).unwrap();
        check("a directory instead of a file", false).await;
        std::fs::remove_dir(file).unwrap();
        std::fs::write(file, &content).unwrap();
        check("the file is back", true).await;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |mode| std::fs::set_permissions(file, PermissionsExt::from_mode(mode));
            mode(0o000).unwrap();
            // The system administrator can read it all the same.
            let served = std::fs::read(file).is_ok();
            check("a file that may not be read", served).await;
            mode(0o644).unwrap();
            check("a file that may be read again", true).await;
        }
    }

    h.teardown().await;
    lock.release().await;
}

/// Without a database, only a request that a route supports is unavailable. A
/// method without a handler, and an owner without a grant in memory, get the
/// fallback before the database is asked.
#[tokio::test]
async fn review_round5_refusals_do_not_wait_for_the_database() {
    use OwnerAnswer::{Broken, Live, Silent};
    let Some(base_url) = std::env::var("PENATIA_TEST_DATABASE_URL")
        .ok()
        .filter(|v| !v.is_empty())
    else {
        eprintln!("skipped: PENATIA_TEST_DATABASE_URL is not set");
        return;
    };
    let lock = RoleLock::acquire(&base_url).await;
    let pdir = TempDir::new("mod_methods");
    std::fs::write(pdir.path().join("module.js"), "export default {};").unwrap();
    std::fs::write(pdir.path().join("module.css"), ".a {}").unwrap();
    let mut h = Harness::build("r5_methods", true, None, None, None)
        .await
        .unwrap();
    let port = Arc::new(ScriptedOwnerPort {
        inner: Arc::new(h.store.clone()),
        script: Mutex::new((Live, Live, Live)),
        calls: AtomicU64::new(0),
    });
    let state = InsightsState::with_clock(
        h.app.clone(),
        port.clone(),
        Arc::new(h.idb.clone()),
        h.owner_id,
        ORIGIN.to_owned(),
        Some(pdir.path().to_path_buf()),
        Arc::new(|| T_MS),
    );
    h.router =
        penatia_app_http::router(h.app.clone()).merge(penatia_app_http::insights::router(state));

    let fallback = h.send(h.owner_req(Method::GET, "/api/v1/nope")).await;
    let (status, _, body) = h.send(h.owner_req(Method::GET, "/api/v1/modules")).await;
    assert_eq!(status, StatusCode::OK);
    let modules: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let script = modules["modules"][0]["script"].as_str().unwrap().to_owned();

    let row = "/api/v1/insights/ledger/transactions/1";
    let routes: Vec<(Method, String)> = [
        (Method::GET, "/api/v1/modules"),
        (Method::GET, script.as_str()),
        (Method::GET, "/api/v1/insights/sources"),
        (Method::GET, "/api/v1/insights/today"),
        (Method::GET, "/api/v1/insights/activity"),
        (Method::GET, "/api/v1/insights/activity/day"),
        (Method::GET, "/api/v1/insights/activity/repo"),
        (Method::GET, "/api/v1/insights/spending/work"),
        (Method::GET, "/api/v1/insights/spending/personal"),
        (Method::GET, "/api/v1/insights/ledger/rules/preview"),
        (Method::POST, "/api/v1/insights/ledger/transactions"),
        (Method::PATCH, row),
        (Method::POST, &format!("{row}/category")),
        (Method::POST, &format!("{row}/duplicate")),
        (Method::PUT, "/api/v1/insights/ledger/subscriptions/SINGTEL"),
        (Method::POST, "/api/v1/insights/ledger/imports/preview"),
        (Method::POST, "/api/v1/insights/ledger/imports"),
        (Method::GET, "/api/v1/insights/wealth"),
        (Method::POST, "/api/v1/insights/wealth/balances"),
        (Method::POST, "/api/v1/insights/wealth/prices"),
    ]
    .map(|(method, path)| (method, path.to_owned()))
    .into();
    let methods = [
        Method::GET,
        Method::HEAD,
        Method::POST,
        Method::PUT,
        Method::PATCH,
        Method::DELETE,
        Method::OPTIONS,
        Method::from_bytes(b"PURGE").unwrap(),
    ];
    // No refusal reads the body.
    let polled = Arc::new(AtomicBool::new(false));
    let request = |method: &Method, path: &str| {
        let mut req = h.owner_req(method.clone(), path);
        let polled = polled.clone();
        let body = http_body_util::Full::new(axum::body::Bytes::from_static(b"{}"));
        *req.body_mut() = Body::new(body.map_frame(move |f| {
            polled.store(true, Ordering::SeqCst);
            f
        }));
        req
    };
    for answer in [Broken, Silent, Live] {
        for (supported, path) in &routes {
            for method in methods.iter().filter(|m| *m != supported) {
                port.set(answer, answer, answer);
                let label = format!("{answer:?} {method} {path}");
                let resp = h.send(request(method, path)).await;
                let nope = h.send(request(method, "/api/v1/nope")).await;
                assert_eq!(nope.0, StatusCode::NOT_FOUND);
                assert_eq_fallback(&resp, &nope, &label);
                assert_eq!(port.calls.load(Ordering::SeqCst), 0, "{label}");
            }
        }
    }
    for (method, path) in &routes {
        port.set(Broken, Broken, Broken);
        let resp = h.send(request(method, path)).await;
        assert_unavailable(&resp, &format!("{method} {path}"));
    }

    // The grant in memory ends while the database is down: this is a refusal.
    {
        let mut core = h.app.core.lock().unwrap();
        let owner = Principal::User(h.owner_id);
        let held: Vec<_> = core.grants_mut().of(&owner).map(|g| g.id).collect();
        assert!(!held.is_empty());
        for id in held {
            core.grants_mut().revoke(id);
        }
    }
    // The module file goes first, while its ticket still exists.
    let file = std::iter::once(&routes[1]);
    for (method, path) in file.chain(&routes) {
        port.set(Broken, Broken, Broken);
        let resp = h.send(request(method, path)).await;
        assert_eq_fallback(&resp, &fallback, &format!("no grant {method} {path}"));
        assert_eq!(port.calls.load(Ordering::SeqCst), 0, "{method} {path}");
    }
    assert!(!polled.load(Ordering::SeqCst), "a body was read");

    drop(port);
    h.teardown().await;
    lock.release().await;
}

// ============================================================================
// 6. Days outside the calendar are refused by name; its last month is answered
// ============================================================================

#[tokio::test]
async fn review_round3_dates_at_the_ends_of_the_calendar() {
    let Some(base_url) = std::env::var("PENATIA_TEST_DATABASE_URL")
        .ok()
        .filter(|v| !v.is_empty())
    else {
        eprintln!("skipped: PENATIA_TEST_DATABASE_URL is not set");
        return;
    };
    let lock = RoleLock::acquire(&base_url).await;
    let h = Harness::build("r3_dates", true, None, None, None)
        .await
        .unwrap();
    let api = "/api/v1/insights";
    let message = "year must be 1900 or later";
    let entry = |day: &str| {
        json!({
            "client_id": "00000000-0000-4000-8000-000000000099",
            "merchant": "Ancient", "amount": "1.00", "day": day,
            "flow": "spend", "category": null, "note": "", "account": "dbs-savings"
        })
    };
    let preview = |from: &str, to: &str| {
        h.owner_csv(
            &format!(
                "{api}/ledger/imports/preview?account=dbs-savings&name=a.csv&period_from={from}&period_to={to}"
            ),
            b"Transaction Date,Reference,Debit Amount,Credit Amount,Transaction Ref1,Transaction Ref2,Transaction Ref3\n".to_vec(),
        )
    };
    let mut requests = Vec::new();
    for year in ["0000", "0001", "1899"] {
        requests.push((
            400,
            h.owner_req(
                Method::GET,
                &format!("{api}/spending/personal?month={year}-12"),
            ),
        ));
        requests.push((400, preview(&format!("{year}-12-01"), "2026-12-28")));
        requests.push((
            422,
            h.owner_json(
                Method::POST,
                &format!("{api}/ledger/transactions"),
                &entry(&format!("{year}-12-31")),
            ),
        ));
    }
    for (status, request) in requests {
        let label = format!("{} {}", request.method(), request.uri());
        let (got, _, body) = h.send(request).await;
        let text = String::from_utf8_lossy(&body);
        assert_eq!(got.as_u16(), status, "{label}: {text}");
        let body: Value = serde_json::from_slice(&body).unwrap();
        let (code, field) = match (status, label.contains("imports")) {
            (422, _) => ("invalid", "day"),
            (_, true) => ("bad_request", "period_from"),
            (_, false) => ("bad_request", "month"),
        };
        assert_eq!(body["error"], message, "{label}");
        assert_eq!(body["code"], code, "{label}");
        assert_eq!(body["field"], field, "{label}");
    }

    let last = h.owner_req(
        Method::GET,
        &format!("{api}/spending/personal?month=9999-12"),
    );
    let (status, _, body) = tokio::time::timeout(Duration::from_secs(20), h.send(last))
        .await
        .expect("the last supported month must be answered");
    let body: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["month"], "9999-12");

    h.teardown().await;
    lock.release().await;
}
/// A module that cannot be served is one line in the log, which names neither a file
/// nor a directory (Contract A19). The guide quotes the line.
#[tokio::test]
async fn review_round6_an_unavailable_module_is_logged_without_file_names() {
    let Some(base_url) = std::env::var("PENATIA_TEST_DATABASE_URL")
        .ok()
        .filter(|v| !v.is_empty())
    else {
        eprintln!("skipped: PENATIA_TEST_DATABASE_URL is not set");
        return;
    };
    const LINE: &str = "the private web module cannot be served";
    let lock = RoleLock::acquire(&base_url).await;
    let web = TempDir::new("mod_log");
    let dir = web.path().join("web-private");
    std::fs::create_dir(&dir).unwrap();
    let with_dir = Harness::build("r6_log_dir", true, None, Some(dir.clone()), None)
        .await
        .unwrap();
    let without_root = Harness::build("r6_log_none", true, None, None, None)
        .await
        .unwrap();

    let logs = Arc::new(Mutex::new(Vec::<String>::new()));
    let _guard = tracing::subscriber::set_default(LogCollector {
        lines: logs.clone(),
    });
    for (label, h, file) in [
        ("no file", &with_dir, None),
        ("no script", &with_dir, Some("module.css")),
        ("no style sheet", &with_dir, Some("module.js")),
        ("no web root", &without_root, None),
    ] {
        if let Some(file) = file {
            std::fs::write(dir.join(file), "x").unwrap();
        }
        logs.lock().unwrap().clear();
        let answer = h.send(h.owner_req(Method::GET, "/api/v1/modules")).await;
        assert_unavailable(&answer, label);
        let seen = logs.lock().unwrap().join("\n");
        assert_eq!(seen.matches(LINE).count(), 1, "{label}: {seen}");
        for name in ["module.js", "module.css", "web-private", "mod_log"] {
            assert!(!seen.contains(name), "{label}: {name} in {seen}");
        }
        // Nobody else learns that a file is missing: the ordinary 404, no 503 and no list.
        for token in [
            Some(ADMIN2_TOKEN),
            Some(READER_TOKEN),
            Some("unknown"),
            None,
        ] {
            let mut req = Request::builder()
                .uri("/api/v1/modules")
                .header(header::HOST, HOST);
            if let Some(token) = token {
                req = req.header(header::AUTHORIZATION, format!("Bearer {token}"));
            }
            let (status, _, body) = h.send(req.body(Body::empty()).unwrap()).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{label}: {token:?}");
            assert_eq!(body, br#"{"error":"not found"}"#, "{label}: {token:?}");
        }
        if let Some(file) = file {
            std::fs::remove_file(dir.join(file)).unwrap();
        }
    }

    let guide = include_str!("../../../docs/insights.md");
    assert!(guide.contains(&format!("`{LINE}`")));

    with_dir.teardown().await;
    without_root.teardown().await;
    lock.release().await;
}

/// A bank row booked ahead leaves its entry alone until its day comes: nobody is asked
/// about the pair, it cannot be decided, and a rule reaches exactly the previewed rows
/// (Contract §2.3).
#[tokio::test]
async fn review_round7_a_rule_reaches_every_previewed_row() {
    let Some(base_url) = std::env::var("PENATIA_TEST_DATABASE_URL")
        .ok()
        .filter(|v| !v.is_empty())
    else {
        eprintln!("skipped: PENATIA_TEST_DATABASE_URL is not set");
        return;
    };
    let lock = RoleLock::acquire(&base_url).await;
    let h = Harness::build("r7_ahead", true, None, None, None)
        .await
        .unwrap();
    let ledger = "/api/v1/insights/ledger";
    let call = |req: Request<Body>| {
        let h = &h;
        async move {
            let (status, _, body) = h.send(req).await;
            let body: Value = serde_json::from_slice(&body).unwrap();
            (status, body)
        }
    };
    let post = |uri: String, body: Value| call(h.owner_json(Method::POST, &uri, &body));
    let preview = || async {
        let uri = format!("{ledger}/rules/preview?transaction_id=93&category=Dining");
        let (status, body) = call(h.owner_req(Method::GET, &uri)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let ids: Vec<String> = body["matches"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| {
                assert_eq!(t["counted"], true);
                t["id"].as_str().unwrap().to_owned()
            })
            .collect();
        (ids, body["preview"].as_str().unwrap().to_owned())
    };

    // The bank row is dated tomorrow, the entry today.
    let csv =
        b"Transaction Date,Reference,Debit Amount,Credit Amount\n2026-12-29,SQ *KIOSK 6666,4.45,\n";
    let query = "account=dbs-savings&name=ahead.csv";
    let uri = format!("{ledger}/imports/preview?{query}");
    let (status, seen) = call(h.owner_csv(&uri, csv.to_vec())).await;
    assert_eq!(status, StatusCode::OK, "{seen}");
    let digest = |name: &str| seen[name].as_str().unwrap().to_owned();
    let uri = format!(
        "{ledger}/imports?{query}&sha256={}&preview={}",
        digest("sha256"),
        digest("preview")
    );
    let (status, body) = call(h.owner_csv(&uri, csv.to_vec())).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let entry = json!({
        "client_id": "00000000-0000-4000-8000-000000000071", "merchant": "SQ *KIOSK 6666",
        "amount": "4.45", "day": "2026-12-28", "flow": "spend", "category": null, "note": "",
        "account": "dbs-savings",
    });
    let (status, made) = post(format!("{ledger}/transactions"), entry.clone()).await;
    assert_eq!(status, StatusCode::CREATED, "{made}");
    let id = made["tx"]["id"].as_str().unwrap().to_owned();
    let owner = h.db.connect_owner().await;
    let sql = "SELECT duplicate_of FROM ledger.transaction WHERE id = $1";
    let bank: Option<i64> = owner
        .query_one(sql, &[&id.parse::<i64>().unwrap()])
        .await
        .unwrap()
        .get(0);
    let bank = bank.expect("the pair is noted for the day of the bank row");

    // The answers say what the pages say, and there is nothing to decide yet.
    let (status, again) = post(format!("{ledger}/transactions"), entry).await;
    assert_eq!(status, StatusCode::OK, "{again}");
    let uri = format!("{ledger}/transactions/{id}");
    let note = json!({"expected_version": made["tx"]["version"], "note": "cash"});
    let (status, noted) = call(h.owner_json(Method::PATCH, &uri, &note)).await;
    assert_eq!(status, StatusCode::OK, "{noted}");
    let resolve = |resolution: &str| {
        let body = json!({
            "resolution": resolution, "original_expected_version": 1,
            "expected_version": noted["tx"]["version"],
        });
        post(format!("{ledger}/transactions/{id}/duplicate"), body)
    };
    for resolution in ["same", "both"] {
        let (status, body) = resolve(resolution).await;
        assert_eq!(status, StatusCode::CONFLICT, "{resolution}: {body}");
        assert_eq!(body["code"], "conflict");
    }
    for answer in [&made, &again, &noted] {
        assert_eq!(answer["possible_duplicate"], false, "{answer}");
        assert_eq!(answer["tx"]["duplicate_of"], Value::Null);
        assert_eq!(answer["tx"]["counted"], true);
    }

    let (matches, digest) = preview().await;
    assert_eq!(matches, [id.as_str(), "114"]);
    let uri = format!("{ledger}/transactions/93/category");
    let rule =
        json!({"category": "Dining", "rule": true, "expected_version": 1, "preview": digest});
    let (status, done) = post(uri, rule).await;
    assert_eq!(status, StatusCode::OK, "{done}");
    assert_eq!(done["rule_applied_to"], 2);
    assert_eq!(preview().await.0, Vec::<String>::new());

    // On the day of the bank row the pair is there, and the owner can decide it.
    h.clock.fetch_add(86_400_000, Ordering::SeqCst);
    assert_eq!(preview().await.0, [bank.to_string()]);
    let personal = "/api/v1/insights/spending/personal?month=2026-12";
    let (status, page) = call(h.owner_req(Method::GET, personal)).await;
    assert_eq!(status, StatusCode::OK);
    let rows = page["transactions"].as_array().unwrap();
    let row = rows.iter().find(|t| t["id"] == id.as_str()).unwrap();
    assert_eq!(row["duplicate_of"], bank.to_string());
    let decision = json!({
        "resolution": "same", "expected_version": row["version"], "original_expected_version": 1,
    });
    let uri = format!("{ledger}/transactions/{id}/duplicate");
    let (status, body) = post(uri, decision).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(preview().await.0, [bank.to_string()]);

    drop(owner);
    h.teardown().await;
    lock.release().await;
}
