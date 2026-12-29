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
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Method, Request, StatusCode, header};
use http_body_util::BodyExt;
use penatia_app_http::insights::InsightsState;
use penatia_app_http::{App, Tokens};
use penatia_core::Core;
use penatia_core::grants::Scope;
use penatia_core::model::{Principal, Privilege};
use penatia_insights::dates::{Day, Month};
use penatia_insights::ports::{
    BoxFuture, CommitGate, ImportCommitParams, ImportPreviewParams, InsightsError, InsightsStore,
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

struct RoleLock {
    client: tokio_postgres::Client,
}

impl RoleLock {
    async fn acquire(base_url: &str) -> Self {
        let pg_url = replace_db_name(base_url, "postgres");
        let (client, conn) = tokio_postgres::connect(&pg_url, NoTls).await.unwrap();
        tokio::spawn(conn);
        client
            .execute("SELECT pg_advisory_lock($1)", &[&ROLE_LOCK_KEY])
            .await
            .unwrap();
        Self { client }
    }

    async fn release(self) {
        let _ = self
            .client
            .batch_execute(
                "ALTER ROLE insights_web NOLOGIN PASSWORD NULL;
                 ALTER ROLE insights_config NOLOGIN PASSWORD NULL;
                 ALTER ROLE insights_collector NOLOGIN PASSWORD NULL;",
            )
            .await;
        let _ = self
            .client
            .execute("SELECT pg_advisory_unlock($1)", &[&ROLE_LOCK_KEY])
            .await;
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

/// Recursively assert that money keys inside JSON responses are NEVER JSON numbers.
fn assert_no_numeric_money(val: &Value, path: &str) {
    const STRICT_MONEY_KEYS: &[&str] = &[
        "amount",
        "spent",
        "budget",
        "left",
        "native_value",
        "cost",
        "matched",
        "later",
        "income",
        "after_spending",
        "income_recorded",
        "converted",
        "monthly_total",
        "excluded_illiquid",
    ];
    match val {
        Value::Object(map) => {
            for (k, v) in map {
                let next = format!("{path}.{k}");
                if STRICT_MONEY_KEYS.contains(&k.as_str()) {
                    assert!(
                        !v.is_number(),
                        "money field {next} must be string or null, got number {v}"
                    );
                }
                if k == "total"
                    && !path.contains("heatmap")
                    && !path.contains("review")
                    && !path.contains("attention")
                {
                    assert!(
                        !v.is_number(),
                        "money field {next} must be string or null, got number {v}"
                    );
                }
                assert_no_numeric_money(v, &next);
            }
        }
        Value::Array(arr) => {
            for (i, v) in arr.iter().enumerate() {
                assert_no_numeric_money(v, &format!("{path}[{i}]"));
            }
        }
        _ => {}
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
        assert_no_numeric_money(&body, &format!("{overlay}:{step}:{path}"));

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
            check_get(
                &h,
                "base",
                path,
                q,
                "",
                existing_manifest.as_ref(),
                &root,
                &mut recorded_entries,
                &mut recorded_bodies,
            )
            .await;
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
            ],
        ),
        (
            "partial-search",
            vec![
                ("/api/v1/insights/sources", vec![]),
                ("/api/v1/insights/today", vec![]),
                ("/api/v1/insights/activity", vec![("range", "7d")]),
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
            check_get(
                &h,
                ov_name,
                path,
                q,
                "",
                existing_manifest.as_ref(),
                &root,
                &mut recorded_entries,
                &mut recorded_bodies,
            )
            .await;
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
        )
        .await;
        assert_eq!(after["total"], "298179.55");
        assert_eq!(after["partial"], false);
        h.teardown().await;
    }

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
            existing.entries.len(),
            manifest_out.entries.len(),
            "manifest entry count drift (run UPDATE_INSIGHTS_GOLDENS=1 if intentional)"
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

        // Give the write task time to pass gate middleware and reach FOR SHARE wait on app.grants
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        // Advance clock past expires_at (T + 2000ms) BEFORE releasing the blocker lock!
        h.clock.store(T_MS + 2_000, Ordering::SeqCst);
        btx.rollback().await.unwrap();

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

    // A. Empty private dir -> modules: []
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
        let (st, _, raw) = h.send(h.owner_req(Method::GET, "/api/v1/modules")).await;
        assert_eq!(st, StatusCode::OK);
        let v: Value = serde_json::from_slice(&raw).unwrap();
        assert_eq!(v, json!({"modules": []}));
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

        // Canonical event links in /activity/day (positive canonical PR/run URLs)
        let (st_day, _, raw_day) = h
            .send(h.owner_req(Method::GET, "/api/v1/insights/activity/day?day=2026-12-27"))
            .await;
        assert_eq!(st_day, StatusCode::OK);
        let day_v: Value = serde_json::from_slice(&raw_day).unwrap();
        for pr in day_v["pull_requests"].as_array().unwrap() {
            if let Some(u) = pr["url"].as_str() {
                assert!(
                    u.starts_with("https://github.com/fixture/"),
                    "canonical PR url: {u}"
                );
            }
        }
        for run in day_v["runs"].as_array().unwrap() {
            if let Some(u) = run["url"].as_str() {
                assert!(
                    u.starts_with("https://github.com/fixture/"),
                    "canonical run url: {u}"
                );
            }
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
