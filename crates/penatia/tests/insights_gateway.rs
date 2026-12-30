//! Gateway binary integration tests for Penatia Insights (penatia#17).
//!
//! Spawns the real `penatia` binary (`CARGO_BIN_EXE_penatia`) on the wall clock
//! against isolated PostgreSQL databases, using a minimal HTTP/1.1 client over
//! `std::net::TcpStream` (no extra dependencies) and holding cluster advisory
//! lock `7310017` across every test and its subprocesses (Contract §3.2, §6.1).

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde_json::Value;
use tempfile::TempDir;
use tokio_postgres::NoTls;

const APP_PASSWORD: &str = "app' password";
const TELEMETRY_PASSWORD: &str = "telemetry-password";
const WEB_PASSWORD: &str = "test-insights-web";
const CONFIG_PASSWORD: &str = "test-insights-config";
const COLLECTOR_PASSWORD: &str = "test-insights-collector";

const OWNER_TOKEN: &str = "gw-owner-secret-tok-17";
const ADMIN2_TOKEN: &str = "gw-admin2-secret-tok-17";

const ROLE_LOCK_KEY: i64 = 7_310_017;
static DB_SEQ: AtomicU64 = AtomicU64::new(1);

fn penatia_bin() -> &'static str {
    env!("CARGO_BIN_EXE_penatia")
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

fn free_loopback_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap().port()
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
        let db_name = format!("penatia_gw_{tag}_{}_{seq}", std::process::id());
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

    async fn try_login(&self, user: &str, password: &str) -> bool {
        let mut cfg: tokio_postgres::Config = self.owner_url.parse().unwrap();
        cfg.user(user).password(password);
        match cfg.connect(NoTls).await {
            Ok((c, conn)) => {
                tokio::spawn(conn);
                drop(c);
                true
            }
            Err(_) => false,
        }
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

// ============================================================================
// Minimal HTTP/1.1 client over std::net::TcpStream
// ============================================================================

#[derive(Debug, Clone)]
struct HttpResp {
    status: u16,
    headers: BTreeMap<String, Vec<String>>,
    body: Vec<u8>,
}

fn http_request(
    port: u16,
    method: &str,
    path: &str,
    extra_headers: &[(&str, &str)],
    body: &[u8],
) -> HttpResp {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    stream
        .set_write_timeout(Some(Duration::from_secs(10)))
        .unwrap();

    let mut has_host = false;
    for (k, _) in extra_headers {
        if k.eq_ignore_ascii_case("host") {
            has_host = true;
        }
    }

    let mut head = format!("{method} {path} HTTP/1.1\r\n");
    if !has_host {
        head.push_str(&format!("Host: 127.0.0.1:{port}\r\n"));
    }
    for (k, v) in extra_headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    if !body.is_empty() {
        head.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    head.push_str("Connection: close\r\n\r\n");

    stream.write_all(head.as_bytes()).unwrap();
    if !body.is_empty() {
        // Ignore broken pipe if server closed early (e.g., unread 2 MiB rejected at gate)
        let _ = stream.write_all(body);
    }
    let _ = stream.flush();

    let mut raw = Vec::new();
    let _ = stream.read_to_end(&mut raw);

    let sep = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .unwrap_or_else(|| panic!("malformed HTTP response ({} bytes)", raw.len()));
    let head_str = std::str::from_utf8(&raw[..sep]).unwrap();
    let mut lines = head_str.split("\r\n");
    let status_line = lines.next().unwrap();
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();

    let mut headers: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut is_chunked = false;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim().to_owned();
            if key == "transfer-encoding" && val.to_ascii_lowercase().contains("chunked") {
                is_chunked = true;
            }
            if key != "date" && key != "connection" {
                headers.entry(key).or_default().push(val);
            }
        }
    }

    let raw_body = &raw[sep + 4..];
    let body = if is_chunked {
        decode_chunked(raw_body)
    } else {
        raw_body.to_vec()
    };

    HttpResp {
        status,
        headers,
        body,
    }
}

fn decode_chunked(mut data: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    while let Some(pos) = data.windows(2).position(|w| w == b"\r\n") {
        let size_str = std::str::from_utf8(&data[..pos]).unwrap().trim();
        let size_hex = size_str.split(';').next().unwrap();
        let size = usize::from_str_radix(size_hex, 16).unwrap_or(0);
        data = &data[pos + 2..];
        if size == 0 {
            break;
        }
        let end = size.min(data.len());
        out.extend_from_slice(&data[..end]);
        data = &data[(end + 2).min(data.len())..];
    }
    out
}

fn assert_eq_fallback(actual: &HttpResp, fallback: &HttpResp, label: &str) {
    assert_eq!(actual.status, fallback.status, "{label}: status");
    assert_eq!(actual.headers, fallback.headers, "{label}: headers");
    assert_eq!(actual.body, fallback.body, "{label}: body");
}

// ============================================================================
// Gateway process launcher
// ============================================================================

struct SpawnedGateway {
    child: Child,
    port: u16,
    log_path: PathBuf,
    _dir: TempDir,
}

type WebFilePairs<'a> = (&'a [(&'a str, &'a str)], &'a [(&'a str, &'a str)]);

impl SpawnedGateway {
    fn start(
        owner_url: &str,
        config_toml: &str,
        web_files: Option<WebFilePairs<'_>>,
        extra_env: &[(&str, &str)],
        unset_env: &[&str],
    ) -> Self {
        Self::start_with(owner_url, config_toml, web_files, &[], extra_env, unset_env)
    }

    fn start_with(
        owner_url: &str,
        config_toml: &str,
        web_files: Option<WebFilePairs<'_>>,
        extra_args: &[&std::ffi::OsStr],
        extra_env: &[(&str, &str)],
        unset_env: &[&str],
    ) -> Self {
        let dir = TempDir::new().unwrap();
        let port = free_loopback_port();
        let cfg_path = dir.path().join("penatia.toml");
        let rendered = config_toml.replace("{PORT}", &port.to_string());
        std::fs::write(&cfg_path, rendered).unwrap();

        let web_dir = if let Some((pub_files, priv_files)) = web_files {
            let wd = dir.path().join("web");
            let pd = dir.path().join("web-private");
            std::fs::create_dir_all(&wd).unwrap();
            std::fs::create_dir_all(&pd).unwrap();
            for (name, content) in pub_files {
                std::fs::write(wd.join(name), content).unwrap();
            }
            for (name, content) in priv_files {
                std::fs::write(pd.join(name), content).unwrap();
            }
            Some(wd)
        } else {
            None
        };

        let log_path = dir.path().join("gateway.log");
        let log_out = std::fs::File::create(&log_path).unwrap();
        let log_err = log_out.try_clone().unwrap();

        let mut cmd = Command::new(penatia_bin());
        cmd.arg("serve")
            .arg("--listen")
            .arg(format!("127.0.0.1:{port}"))
            .arg("--config")
            .arg(&cfg_path);
        if let Some(ref wd) = web_dir {
            cmd.arg("--web-dir").arg(wd);
        }
        cmd.args(extra_args);
        cmd.env("PENATIA_DATABASE_URL", owner_url)
            .env("PENATIA_APP_DB_PASSWORD", APP_PASSWORD)
            .env("PENATIA_TELEMETRY_DB_PASSWORD", TELEMETRY_PASSWORD)
            .env("OWNER_TOK", OWNER_TOKEN)
            .env("ADMIN2_TOK", ADMIN2_TOKEN)
            .env_remove("PENATIA_INSIGHTS_WEB_DB_PASSWORD")
            .env_remove("PENATIA_INSIGHTS_COLLECTOR_DB_PASSWORD")
            .env_remove("PENATIA_INSIGHTS_CONFIG_DB_PASSWORD")
            .stdout(Stdio::from(log_out))
            .stderr(Stdio::from(log_err));
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        for k in unset_env {
            cmd.env_remove(k);
        }

        let mut child = cmd.spawn().expect("spawn penatia");
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                let logs = std::fs::read_to_string(&log_path).unwrap_or_default();
                panic!("penatia exited early with {status}:\n{logs}");
            }
            if TcpStream::connect(("127.0.0.1", port)).is_ok() {
                let resp = http_request(port, "GET", "/health", &[], &[]);
                if resp.status == 200 {
                    break;
                }
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                let logs = std::fs::read_to_string(&log_path).unwrap_or_default();
                panic!("penatia did not become healthy on port {port}:\n{logs}");
            }
            std::thread::sleep(Duration::from_millis(50));
        }

        Self {
            child,
            port,
            log_path,
            _dir: dir,
        }
    }

    fn stop_and_read_logs(mut self) -> String {
        let _ = self.child.kill();
        let _ = self.child.wait();
        std::fs::read_to_string(&self.log_path).unwrap_or_default()
    }
}

impl Drop for SpawnedGateway {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn run_expect_startup_failure(
    owner_url: &str,
    config_toml: &str,
    extra_env: &[(&str, &str)],
) -> (i32, String) {
    let dir = TempDir::new().unwrap();
    let port = free_loopback_port();
    let cfg_path = dir.path().join("penatia.toml");
    std::fs::write(&cfg_path, config_toml.replace("{PORT}", &port.to_string())).unwrap();

    let mut cmd = Command::new(penatia_bin());
    cmd.arg("serve")
        .arg("--listen")
        .arg(format!("127.0.0.1:{port}"))
        .arg("--config")
        .arg(&cfg_path)
        .env("PENATIA_DATABASE_URL", owner_url)
        .env("PENATIA_APP_DB_PASSWORD", APP_PASSWORD)
        .env("PENATIA_TELEMETRY_DB_PASSWORD", TELEMETRY_PASSWORD)
        .env("OWNER_TOK", OWNER_TOKEN)
        .env("ADMIN2_TOK", ADMIN2_TOKEN)
        .env_remove("PENATIA_INSIGHTS_WEB_DB_PASSWORD")
        .env_remove("PENATIA_INSIGHTS_COLLECTOR_DB_PASSWORD")
        .env_remove("PENATIA_INSIGHTS_CONFIG_DB_PASSWORD");
    for (k, v) in extra_env {
        cmd.env(k, v);
    }

    let out = cmd.output().expect("run penatia");
    assert!(
        !out.status.success(),
        "expected startup failure, but exited 0"
    );
    let combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    (out.status.code().unwrap_or(-1), combined)
}

type RoleSnapshotRow = (
    String,
    bool,
    bool,
    bool,
    bool,
    bool,
    bool,
    bool,
    i32,
    Option<String>,
    String,
);

async fn snapshot_insights_roles(client: &tokio_postgres::Client) -> Vec<RoleSnapshotRow> {
    let rows = client
        .query(
            "SELECT rolname, rolsuper, rolinherit, rolcreaterole, rolcreatedb,
                    rolcanlogin, rolreplication, rolbypassrls, rolconnlimit,
                    rolvaliduntil::text, coalesce(rolconfig::text, '')
             FROM pg_roles
             WHERE rolname IN ('insights_web', 'insights_config', 'insights_collector', 'penatia_insights_owner')
             ORDER BY rolname",
            &[],
        )
        .await
        .unwrap();
    rows.into_iter()
        .map(|r| {
            (
                r.get(0),
                r.get(1),
                r.get(2),
                r.get(3),
                r.get(4),
                r.get(5),
                r.get(6),
                r.get(7),
                r.get(8),
                r.get(9),
                r.get(10),
            )
        })
        .collect()
}

async fn snapshot_principals_and_grants(
    client: &tokio_postgres::Client,
) -> (
    Vec<(i64, String, String, Vec<u8>, Option<String>)>,
    Vec<(i64, String, String, Option<String>)>,
) {
    let p_rows = client
        .query(
            "SELECT id, kind, name, token_sha256, revoked_at::text
             FROM app.principals ORDER BY id",
            &[],
        )
        .await
        .unwrap()
        .into_iter()
        .map(|r| (r.get(0), r.get(1), r.get(2), r.get(3), r.get(4)))
        .collect();
    let g_rows = client
        .query(
            "SELECT principal_id, scope, privilege, expires_at::text
             FROM app.grants ORDER BY id",
            &[],
        )
        .await
        .unwrap()
        .into_iter()
        .map(|r| (r.get(0), r.get(1), r.get(2), r.get(3)))
        .collect();
    (p_rows, g_rows)
}

// ============================================================================
// The built public web UI
// ============================================================================

struct BuiltWeb {
    root: PathBuf,
    /// Every file of the build by its path below `root`.
    files: BTreeMap<String, Vec<u8>>,
    _copy: Option<TempDir>,
}

/// `web/dist` as it was built, or a build of a copy of `web/` when there is none:
/// a fresh checkout has no build. There is no substitute, so a
/// build that fails or lacks an asset its page names fails the test.
fn built_web() -> BuiltWeb {
    fn copy(from: &Path, to: &Path) {
        std::fs::create_dir_all(to).unwrap();
        for entry in std::fs::read_dir(from).unwrap() {
            let entry = entry.unwrap();
            let name = entry.file_name();
            if ["node_modules", "dist", "dist-private"].contains(&name.to_str().unwrap()) {
                continue;
            }
            if entry.file_type().unwrap().is_dir() {
                copy(&entry.path(), &to.join(name));
            } else {
                std::fs::copy(entry.path(), to.join(name)).unwrap();
            }
        }
    }
    fn collect(root: &Path, dir: &Path, files: &mut BTreeMap<String, Vec<u8>>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                collect(root, &path, files);
            } else {
                let name = path.strip_prefix(root).unwrap().to_str().unwrap();
                files.insert(name.to_owned(), std::fs::read(&path).unwrap());
            }
        }
    }

    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../web");
    let mut root = source.join("dist");
    let mut kept = None;
    if !root.join("index.html").is_file() {
        let dir = TempDir::new_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
        let web = dir.path().join("web");
        copy(&source, &web);
        for args in [
            ["ci", "--no-audit", "--no-fund", "--prefer-offline"].as_slice(),
            &["run", "build"],
        ] {
            let out = Command::new("npm")
                .args(args)
                .current_dir(&web)
                .output()
                .expect("npm is needed to build the web UI: run `npm run build` in web/ first");
            assert!(
                out.status.success(),
                "npm {args:?} failed:\n{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
        }
        root = web.join("dist");
        kept = Some(dir);
    }
    let mut files = BTreeMap::new();
    collect(&root, &root, &mut files);

    // The page and all it loads must be there: a script, a style sheet, the icon.
    let page = String::from_utf8(files["index.html"].clone()).unwrap();
    let assets: Vec<&str> = page
        .split('"')
        .filter_map(|part| part.strip_prefix('/'))
        .collect();
    for kind in [".js", ".css", ".svg"] {
        assert!(
            assets.iter().any(|a| a.ends_with(kind)),
            "the built page loads no {kind} file: {page}"
        );
    }
    for asset in assets {
        assert!(files.contains_key(asset), "the build lacks {asset}");
    }
    BuiltWeb {
        root,
        files,
        _copy: kept,
    }
}

// ============================================================================
// 1. Disabled mode: indistinguishability, zero pg_roles changes, zero mentions
// ============================================================================

#[tokio::test]
async fn gateway_disabled_indistinguishable_and_leaves_roles_unchanged() {
    let Some(db) = TestDb::create("dis").await else {
        return;
    };
    let lock = RoleLock::acquire(&db.admin_url).await;

    // Seed migrations first so the roles exist, then establish a distinctive known role state
    let disabled_toml = r#"
[[principal]]
name = "owner"
kind = "user"
token_env = "OWNER_TOK"
grant = "admin"
"#;

    // First disabled boot migrates the fresh DB; verify all 20 routes across 7 methods
    // (including HEAD and OPTIONS) with unauth + owner + malformed + 2MiB bodies, and
    // verify real web assets + public APIs contain zero "insights" mentions.
    {
        let web = built_web();
        let web_args = [std::ffi::OsStr::new("--web-dir"), web.root.as_os_str()];
        let gw1 =
            SpawnedGateway::start_with(&db.owner_url, disabled_toml, None, &web_args, &[], &[]);
        let port = gw1.port;
        let fallback_get = http_request(port, "GET", "/api/v1/nope", &[], &[]);
        assert_eq!(fallback_get.status, 404);
        let fallback_head = http_request(port, "HEAD", "/api/v1/nope", &[], &[]);
        assert_eq!(fallback_head.status, 404);

        let auth = format!("Bearer {OWNER_TOKEN}");
        let origin = format!("http://127.0.0.1:{port}");
        let all_20_paths = [
            "/api/v1/modules",
            "/api/v1/modules/a/0000000000000000000000000000000000000000000000000000000000000000/module.js",
            "/api/v1/insights/sources",
            "/api/v1/insights/today",
            "/api/v1/insights/activity",
            "/api/v1/insights/activity/day",
            "/api/v1/insights/activity/repo",
            "/api/v1/insights/spending/work",
            "/api/v1/insights/spending/personal",
            "/api/v1/insights/ledger/rules/preview",
            "/api/v1/insights/ledger/transactions",
            "/api/v1/insights/ledger/transactions/1",
            "/api/v1/insights/ledger/transactions/1/category",
            "/api/v1/insights/ledger/transactions/1/duplicate",
            "/api/v1/insights/ledger/subscriptions/SINGTEL",
            "/api/v1/insights/ledger/imports/preview",
            "/api/v1/insights/ledger/imports",
            "/api/v1/insights/wealth",
            "/api/v1/insights/wealth/balances",
            "/api/v1/insights/wealth/prices",
        ];
        for path in all_20_paths {
            for method in ["GET", "HEAD", "OPTIONS", "POST", "PUT", "PATCH", "DELETE"] {
                let expected = if method == "HEAD" {
                    &fallback_head
                } else {
                    &fallback_get
                };
                let r_no_auth = http_request(port, method, path, &[], &[]);
                assert_eq_fallback(
                    &r_no_auth,
                    expected,
                    &format!("disabled noauth {method} {path}"),
                );
                let r_auth = http_request(
                    port,
                    method,
                    path,
                    &[("Authorization", &auth), ("Origin", &origin)],
                    &[],
                );
                assert_eq_fallback(&r_auth, expected, &format!("disabled auth {method} {path}"));
            }
        }
        // A malformed and a 2 MiB body change nothing on any path, for any method,
        // with and without the owner token.
        let big = vec![b'x'; 2 * 1024 * 1024];
        for path in all_20_paths {
            for method in ["GET", "HEAD", "OPTIONS", "POST", "PUT", "PATCH", "DELETE"] {
                let expected = if method == "HEAD" {
                    &fallback_head
                } else {
                    &fallback_get
                };
                for (kind, body) in [("malformed", b"{broken".as_slice()), ("2 MiB", &big)] {
                    for owner in [true, false] {
                        let mut headers = vec![
                            ("Origin", origin.as_str()),
                            ("Content-Type", "application/json"),
                        ];
                        if owner {
                            headers.push(("Authorization", auth.as_str()));
                        }
                        let r = http_request(port, method, path, &headers, body);
                        let label = format!("disabled {kind} {method} {path} owner={owner}");
                        assert_eq_fallback(&r, expected, &label);
                    }
                }
            }
        }

        let silent = |r: &HttpResp, label: &str| {
            let text = format!("{:?} {}", r.headers, String::from_utf8_lossy(&r.body));
            assert!(
                !text.to_ascii_lowercase().contains("insights"),
                "disabled gateway mentions insights in {label}: {text}"
            );
        };

        // Every registered public route, each with its own method. The bodies are
        // refused by validation, so nothing changes. The exact status and the body
        // show that the route's handler answered, not the fallback; the provisioning
        // and agent-update handlers say that no plugin enables them here.
        let mut wrong = Vec::new();
        let command = r#"{"device":1,"endpoint":1,"capability":"not a capability","value":1}"#;
        for (method, path, body, owner, anonymous) in [
            ("GET", "/health", "", 200, 200),
            ("GET", "/api/v1/provisioning", "", 404, 401),
            ("POST", "/api/v1/provisioning", "{}", 422, 422),
            ("DELETE", "/api/v1/provisioning/none", "", 404, 401),
            ("GET", "/api/v1/devices", "", 200, 401),
            ("GET", "/api/v1/devices/1", "", 404, 401),
            ("GET", "/api/v1/devices/1/telemetry", "", 404, 401),
            ("GET", "/api/v1/locations", "", 200, 401),
            ("POST", "/api/v1/locations", "{", 400, 401),
            ("GET", "/api/v1/locations/audit", "", 200, 401),
            ("GET", "/api/v1/agent-releases", "", 404, 401),
            ("POST", "/api/v1/agent-releases", "{", 404, 401),
            ("PATCH", "/api/v1/agent-releases/0", "{", 404, 401),
            ("DELETE", "/api/v1/agent-releases/0", "", 404, 401),
            ("GET", "/api/v1/agent-updates", "", 404, 401),
            ("GET", "/api/v1/agent-updates/audit", "", 404, 401),
            ("PUT", "/api/v1/agent-updates/none", "{", 404, 401),
            ("POST", "/api/v1/commands", command, 400, 401),
            ("GET", "/api/v1/audit", "", 200, 401),
        ] {
            for (who, status) in [("owner", owner), ("anonymous", anonymous)] {
                let mut headers = vec![("Origin", origin.as_str())];
                if !body.is_empty() {
                    headers.push(("Content-Type", "application/json"));
                }
                if who == "owner" {
                    headers.push(("Authorization", auth.as_str()));
                }
                let r = http_request(port, method, path, &headers, body.as_bytes());
                let label = format!("{who} {method} {path}");
                if r.status != status {
                    let text = String::from_utf8_lossy(&r.body).into_owned();
                    wrong.push(format!("{label}: {} {text}", r.status));
                }
                assert_ne!(r.body, fallback_get.body, "{label} is not a route");
                silent(&r, &label);
            }
        }

        assert!(wrong.is_empty(), "unexpected statuses: {wrong:#?}");

        // The whole built web UI, file by file, and the pages it answers itself.
        for headers in [vec![("Authorization", auth.as_str())], Vec::new()] {
            for (name, bytes) in &web.files {
                assert!(
                    !name.to_ascii_lowercase().contains("insights"),
                    "public file {name}"
                );
                let r = http_request(port, "GET", &format!("/{name}"), &headers, &[]);
                assert_eq!(r.status, 200, "{name}");
                assert!(r.body == *bytes, "{name} is not served as built");
                silent(&r, name);
            }
            for page in ["/", "/insights", "/devices/1"] {
                let r = http_request(port, "GET", page, &headers, &[]);
                assert_eq!(r.status, 200, "{page}");
                assert!(r.body == web.files["index.html"], "{page}");
            }
            for missing in ["/module.js", "/module.css", "/insights.js"] {
                let r = http_request(port, "GET", missing, &headers, &[]);
                assert_eq!(r.status, 404, "{missing}");
                silent(&r, missing);
            }
        }
        let _ = gw1.stop_and_read_logs();
    }

    // Establish a known mixed role state, boot disabled again, compare pg_roles before vs after
    let owner = db.connect_owner().await;
    owner
        .batch_execute(&format!(
            "ALTER ROLE insights_web LOGIN PASSWORD '{WEB_PASSWORD}';
             ALTER ROLE insights_config NOLOGIN PASSWORD NULL;
             ALTER ROLE insights_collector NOLOGIN PASSWORD NULL;"
        ))
        .await
        .unwrap();
    let roles_before = snapshot_insights_roles(&owner).await;

    let gw2 = SpawnedGateway::start(&db.owner_url, disabled_toml, None, &[], &[]);
    let roles_after = snapshot_insights_roles(&owner).await;
    assert_eq!(
        roles_before, roles_after,
        "disabled start changed pg_roles!"
    );
    let _ = gw2.stop_and_read_logs();

    drop(owner);
    lock.release().await;
    db.drop_db().await;
}

// ============================================================================
// 2. Enabled mode: owner vs second admin, private dir isolation, live revocation
// ============================================================================

#[tokio::test]
async fn gateway_enabled_two_admins_isolation_and_live_revocation() {
    let Some(db) = TestDb::create("en").await else {
        return;
    };
    let lock = RoleLock::acquire(&db.admin_url).await;

    let enabled_toml = r#"
[[principal]]
name = "owner"
kind = "user"
token_env = "OWNER_TOK"
grant = "admin"

[[principal]]
name = "admin2"
kind = "user"
token_env = "ADMIN2_TOK"
grant = "admin"

[insights]
enabled = true
owner = "owner"
origin = "http://127.0.0.1:{PORT}"
"#;

    let gw = SpawnedGateway::start(
        &db.owner_url,
        enabled_toml,
        Some((
            &[("index.html", "<!doctype html><h1>Public</h1>")],
            &[
                (
                    "module.js",
                    "export default { privateMarker: 'PENATIA_PRIV_JS' };",
                ),
                ("module.css", ".priv { color: green; }"),
            ],
        )),
        &[("PENATIA_INSIGHTS_WEB_DB_PASSWORD", WEB_PASSWORD)],
        &[],
    );
    let port = gw.port;
    let owner_auth = format!("Bearer {OWNER_TOKEN}");
    let admin2_auth = format!("Bearer {ADMIN2_TOKEN}");
    let fallback = http_request(port, "GET", "/api/v1/nope", &[], &[]);
    assert_eq!(fallback.status, 404);

    // Owner gets 200 on /sources with 10 not_configured sources
    let r_src = http_request(
        port,
        "GET",
        "/api/v1/insights/sources",
        &[("Authorization", &owner_auth)],
        &[],
    );
    assert_eq!(r_src.status, 200);
    let sv: Value = serde_json::from_slice(&r_src.body).unwrap();
    let srcs = sv["sources"].as_array().unwrap();
    assert_eq!(srcs.len(), 10);
    assert!(srcs.iter().all(|s| s["status"] == "not_configured"));

    // Owner gets descriptor on /api/v1/modules and fetches module.js via ticket
    let r_mod = http_request(
        port,
        "GET",
        "/api/v1/modules",
        &[("Authorization", &owner_auth)],
        &[],
    );
    assert_eq!(r_mod.status, 200);
    let mv: Value = serde_json::from_slice(&r_mod.body).unwrap();
    let script_url = mv["modules"][0]["script"].as_str().unwrap().to_owned();
    let ticket1 = script_url
        .strip_prefix("/api/v1/modules/a/")
        .unwrap()
        .strip_suffix("/module.js")
        .unwrap()
        .to_owned();
    let r_js = http_request(port, "GET", &script_url, &[], &[]);
    assert_eq!(r_js.status, 200);
    assert!(String::from_utf8_lossy(&r_js.body).contains("PENATIA_PRIV_JS"));

    // Second admin gets fallback on /sources and /modules, but 200 on /api/v1/devices
    let r_a2_src = http_request(
        port,
        "GET",
        "/api/v1/insights/sources",
        &[("Authorization", &admin2_auth)],
        &[],
    );
    assert_eq_fallback(&r_a2_src, &fallback, "admin2 /sources");
    let r_a2_mod = http_request(
        port,
        "GET",
        "/api/v1/modules",
        &[("Authorization", &admin2_auth)],
        &[],
    );
    assert_eq_fallback(&r_a2_mod, &fallback, "admin2 /modules");
    // The ordinary 404, never a 200 with an empty list: that would reveal the route.
    assert_eq!(r_a2_mod.status, 404);
    assert_eq!(r_a2_mod.body, br#"{"error":"not found"}"#);
    let r_a2_dev = http_request(
        port,
        "GET",
        "/api/v1/devices",
        &[("Authorization", &admin2_auth)],
        &[],
    );
    assert_eq!(r_a2_dev.status, 200);

    // Private dir unreachable via static paths
    for static_probe in [
        "/module.js",
        "/../web-private/module.js",
        "/web-private/module.js",
    ] {
        let r = http_request(port, "GET", static_probe, &[], &[]);
        assert!(
            !String::from_utf8_lossy(&r.body).contains("PENATIA_PRIV_JS"),
            "private file leaked at {static_probe}"
        );
    }

    // --- Live revocation in the running binary ---
    let owner_cli = db.connect_owner().await;
    let owner_id: i64 = owner_cli
        .query_one(
            "SELECT id FROM app.principals WHERE kind = 'user' AND name = 'owner' AND revoked_at IS NULL",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    let orig_digest: Vec<u8> = owner_cli
        .query_one(
            "SELECT token_sha256 FROM app.principals WHERE id = $1",
            &[&owner_id],
        )
        .await
        .unwrap()
        .get(0);

    // Case 1: Add a second live all/admin grant; expire all matching grants -> 404 everywhere
    owner_cli
        .execute(
            "INSERT INTO app.grants (principal_id, scope, privilege, created_at)
             VALUES ($1, 'all', 'admin', now())",
            &[&owner_id],
        )
        .await
        .unwrap();
    owner_cli
        .execute(
            "UPDATE app.grants SET expires_at = now() - interval '1 minute' WHERE principal_id = $1",
            &[&owner_id],
        )
        .await
        .unwrap();
    assert_eq_fallback(
        &http_request(
            port,
            "GET",
            "/api/v1/insights/sources",
            &[("Authorization", &owner_auth)],
            &[],
        ),
        &fallback,
        "expired grants /sources",
    );
    assert_eq_fallback(
        &http_request(
            port,
            "GET",
            "/api/v1/modules",
            &[("Authorization", &owner_auth)],
            &[],
        ),
        &fallback,
        "expired grants /modules",
    );
    assert_eq_fallback(
        &http_request(port, "GET", &script_url, &[], &[]),
        &fallback,
        "expired grants existing ticket",
    );
    // Restore grants
    owner_cli
        .execute(
            "UPDATE app.grants SET expires_at = NULL WHERE principal_id = $1",
            &[&owner_id],
        )
        .await
        .unwrap();

    // Case 2: Mint fresh ticket, replace digest -> fails & discards; restoring digest keeps ticket dead!
    let r_m2 = http_request(
        port,
        "GET",
        "/api/v1/modules",
        &[("Authorization", &owner_auth)],
        &[],
    );
    assert_eq!(r_m2.status, 200);
    let mv2: Value = serde_json::from_slice(&r_m2.body).unwrap();
    let script_url2 = mv2["modules"][0]["script"].as_str().unwrap().to_owned();
    let ticket2 = script_url2
        .strip_prefix("/api/v1/modules/a/")
        .unwrap()
        .strip_suffix("/module.js")
        .unwrap()
        .to_owned();

    let rotated = vec![0x42_u8; 32];
    owner_cli
        .execute(
            "UPDATE app.principals SET token_sha256 = $1 WHERE id = $2",
            &[&rotated, &owner_id],
        )
        .await
        .unwrap();
    assert_eq_fallback(
        &http_request(
            port,
            "GET",
            "/api/v1/insights/sources",
            &[("Authorization", &owner_auth)],
            &[],
        ),
        &fallback,
        "rotated digest /sources",
    );
    assert_eq_fallback(
        &http_request(port, "GET", &script_url2, &[], &[]),
        &fallback,
        "rotated digest ticket",
    );
    // Restore digest -> ticket2 MUST stay dead!
    owner_cli
        .execute(
            "UPDATE app.principals SET token_sha256 = $1 WHERE id = $2",
            &[&orig_digest, &owner_id],
        )
        .await
        .unwrap();
    assert_eq_fallback(
        &http_request(port, "GET", &script_url2, &[], &[]),
        &fallback,
        "discarded ticket2 stays dead after digest restore",
    );

    // Case 3: Mint ticket3, set revoked_at -> /sources, /modules, and ticket3 all return fallback 404
    let r_m3 = http_request(
        port,
        "GET",
        "/api/v1/modules",
        &[("Authorization", &owner_auth)],
        &[],
    );
    assert_eq!(r_m3.status, 200);
    let mv3: Value = serde_json::from_slice(&r_m3.body).unwrap();
    let script_url3 = mv3["modules"][0]["script"].as_str().unwrap().to_owned();
    let ticket3 = script_url3
        .strip_prefix("/api/v1/modules/a/")
        .unwrap()
        .strip_suffix("/module.js")
        .unwrap()
        .to_owned();

    owner_cli
        .execute(
            "UPDATE app.principals SET revoked_at = now() WHERE id = $1",
            &[&owner_id],
        )
        .await
        .unwrap();
    assert_eq_fallback(
        &http_request(
            port,
            "GET",
            "/api/v1/insights/sources",
            &[("Authorization", &owner_auth)],
            &[],
        ),
        &fallback,
        "revoked /sources",
    );
    assert_eq_fallback(
        &http_request(
            port,
            "GET",
            "/api/v1/modules",
            &[("Authorization", &owner_auth)],
            &[],
        ),
        &fallback,
        "revoked /modules",
    );
    assert_eq_fallback(
        &http_request(port, "GET", &script_url3, &[], &[]),
        &fallback,
        "revoked ticket3",
    );
    // Base /api/v1/devices still behaves as the base does (200 for in-memory token / base check)
    let r_dev_after = http_request(
        port,
        "GET",
        "/api/v1/devices",
        &[("Authorization", &admin2_auth)],
        &[],
    );
    assert_eq!(r_dev_after.status, 200);

    // Check gateway log redaction
    let logs = gw.stop_and_read_logs();
    for secret in [
        OWNER_TOKEN,
        ADMIN2_TOKEN,
        WEB_PASSWORD,
        &ticket1,
        &ticket2,
        &ticket3,
    ] {
        assert!(
            !logs.contains(secret),
            "gateway logs leaked secret {secret}"
        );
    }

    drop(owner_cli);
    lock.release().await;
    db.drop_db().await;
}

// ============================================================================
// 2b. The database stops while Insights is enabled
// ============================================================================

/// A test database that takes no session until this is dropped. A test that fails
/// before that leaves no closed database behind: it is opened again and removed.
struct ClosedDatabase {
    admin_url: String,
    name: String,
}

impl ClosedDatabase {
    async fn close(db: &TestDb) -> Self {
        let closed = Self {
            admin_url: db.admin_url.clone(),
            name: db.db_name.clone(),
        };
        closed.allow_connections(false).await;
        let (admin, conn) = tokio_postgres::connect(&closed.admin_url, NoTls)
            .await
            .unwrap();
        tokio::spawn(conn);
        admin
            .execute(
                "SELECT pg_terminate_backend(pid, 5000) FROM pg_stat_activity WHERE datname = $1",
                &[&closed.name],
            )
            .await
            .unwrap();
        closed
    }

    async fn allow_connections(&self, yes: bool) {
        self.run(&format!(
            "ALTER DATABASE \"{}\" WITH ALLOW_CONNECTIONS {yes}",
            self.name
        ))
        .await;
    }

    async fn run(&self, sql: &str) {
        let (admin, conn) = tokio_postgres::connect(&self.admin_url, NoTls)
            .await
            .unwrap();
        tokio::spawn(conn);
        admin.batch_execute(sql).await.unwrap();
    }
}

impl Drop for ClosedDatabase {
    fn drop(&mut self) {
        let failed = std::thread::panicking();
        // `drop` cannot wait, and the runtime of the test may be ending.
        std::thread::scope(|s| {
            s.spawn(|| {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap()
                    .block_on(async {
                        self.allow_connections(true).await;
                        if failed {
                            self.run(&format!("DROP DATABASE \"{}\" WITH (FORCE)", self.name))
                                .await;
                        }
                    });
            });
        });
    }
}

#[tokio::test]
async fn gateway_enabled_answers_unavailable_while_the_database_is_down() {
    let Some(db) = TestDb::create("down").await else {
        return;
    };
    let lock = RoleLock::acquire(&db.admin_url).await;
    let enabled_toml = r#"
[[principal]]
name = "owner"
kind = "user"
token_env = "OWNER_TOK"
grant = "admin"

[[principal]]
name = "admin2"
kind = "user"
token_env = "ADMIN2_TOK"
grant = "admin"

[insights]
enabled = true
owner = "owner"
origin = "http://127.0.0.1:{PORT}"
"#;
    let gw = SpawnedGateway::start(
        &db.owner_url,
        enabled_toml,
        Some((
            &[("index.html", "<!doctype html><h1>Public</h1>")],
            &[("module.js", "export default {};"), ("module.css", ".a {}")],
        )),
        &[("PENATIA_INSIGHTS_WEB_DB_PASSWORD", WEB_PASSWORD)],
        &[],
    );
    let port = gw.port;
    let owner_auth = format!("Bearer {OWNER_TOKEN}");
    let admin2_auth = format!("Bearer {ADMIN2_TOKEN}");
    let origin = format!("http://127.0.0.1:{port}");
    let get = |path: &str, headers: &[(&str, &str)]| http_request(port, "GET", path, headers, &[]);
    let owner = [("Authorization", owner_auth.as_str())];
    let fallback = get("/api/v1/nope", &[]);
    assert_eq!(fallback.status, 404);
    let modules = get("/api/v1/modules", &owner);
    assert_eq!(modules.status, 200);
    let modules: Value = serde_json::from_slice(&modules.body).unwrap();
    let script = modules["modules"][0]["script"].as_str().unwrap().to_owned();
    assert_eq!(get(&script, &[]).status, 200);

    // Take the database away: no new session, and the present ones end.
    let closed = ClosedDatabase::close(&db).await;

    let expected = serde_json::json!({
        "error": "insights data temporarily unavailable",
        "code": "unavailable",
    });
    let check = |resp: &HttpResp, label: &str| {
        let text = String::from_utf8_lossy(&resp.body);
        assert_eq!(resp.status, 503, "{label}: {text}");
        let body: Value = serde_json::from_slice(&resp.body).unwrap();
        assert_eq!(body, expected, "{label}");
        assert_eq!(resp.headers["cache-control"], ["no-store"], "{label}");
        assert!(!resp.headers.contains_key("retry-after"), "{label}");
    };
    for path in [
        "/api/v1/insights/sources",
        "/api/v1/insights/today",
        "/api/v1/insights/activity",
        "/api/v1/insights/spending/work",
        "/api/v1/insights/spending/personal",
        "/api/v1/insights/wealth",
        "/api/v1/modules",
    ] {
        check(&get(path, &owner), path);
        // Only the owner learns that there is something to be unavailable.
        for (label, headers) in [
            ("no token", vec![]),
            ("wrong token", vec![("Authorization", "Bearer wrong")]),
            (
                "second admin",
                vec![("Authorization", admin2_auth.as_str())],
            ),
            ("foreign host", vec![owner[0], ("Host", "example.org")]),
            (
                "foreign origin",
                vec![owner[0], ("Origin", "http://example.org")],
            ),
        ] {
            let resp = get(path, &headers);
            assert_eq_fallback(&resp, &fallback, &format!("{label} {path}"));
        }
    }
    check(&get(&script, &[]), "module file");
    let ticket = script
        .strip_prefix("/api/v1/modules/a/")
        .and_then(|rest| rest.strip_suffix("/module.js"))
        .unwrap();
    assert_eq!(ticket.len(), 64);
    let other = if ticket.starts_with('0') { "1" } else { "0" };
    let unknown = format!("/api/v1/modules/a/{other}{}/module.js", &ticket[1..]);
    assert_eq_fallback(&get(&unknown, &[]), &fallback, "unknown ticket");
    // A method that a route does not support is no question for the database.
    for (method, path) in [
        ("DELETE", "/api/v1/insights/sources"),
        ("POST", "/api/v1/insights/today"),
        ("GET", "/api/v1/insights/ledger/transactions"),
        ("PUT", "/api/v1/modules"),
        ("POST", script.as_str()),
    ] {
        let headers = [owner[0], ("Origin", origin.as_str())];
        let resp = http_request(port, method, path, &headers, b"{}");
        assert_eq_fallback(&resp, &fallback, &format!("{method} {path}"));
    }
    let write = http_request(
        port,
        "POST",
        "/api/v1/insights/ledger/transactions",
        &[
            owner[0],
            ("Origin", &origin),
            ("Content-Type", "application/json"),
        ],
        b"{}",
    );
    check(&write, "write");

    // The database returns: so do the pages, with the same ticket.
    drop(closed);
    let until = Instant::now() + Duration::from_secs(20);
    while get("/api/v1/insights/sources", &owner).status != 200 {
        assert!(Instant::now() < until, "the pages did not come back");
        std::thread::sleep(Duration::from_millis(100));
    }
    assert_eq!(get("/api/v1/modules", &owner).status, 200);
    assert_eq!(get(&script, &[]).status, 200, "the ticket still works");

    drop(gw);
    lock.release().await;
    db.drop_db().await;
}

// ============================================================================
// 3. Startup validation failures leave app.principals & app.grants unchanged
// ============================================================================

#[tokio::test]
async fn gateway_startup_validation_leaves_principals_and_grants_unchanged() {
    let Some(db) = TestDb::create("val").await else {
        return;
    };
    let lock = RoleLock::acquire(&db.admin_url).await;

    // 1. Missing web password on a FRESH DB (before any principal exists) -> fails & leaves 0 principals
    let valid_enabled_toml = r#"
[[principal]]
name = "owner"
kind = "user"
token_env = "OWNER_TOK"
grant = "admin"

[insights]
enabled = true
owner = "owner"
origin = "http://127.0.0.1:{PORT}"
"#;
    let (_, out_fresh_nopw) = run_expect_startup_failure(&db.owner_url, valid_enabled_toml, &[]);
    assert!(!out_fresh_nopw.contains(OWNER_TOKEN));
    // Also reject malformed/noncanonical origins on a FRESH DB before seeding (Finding 5)
    for bad_origin in [
        "https://[abc]",
        "https://[::0:1]",
        "https://[::ffff:192.0.2.128]",
        "https://127.1",
        "https://127.0.0.1:0443",
        "https://example.com:443",
        "http://127.0.0.1:80",
    ] {
        let bad_toml = format!(
            "[[principal]]\nname = \"owner\"\nkind = \"user\"\ntoken_env = \"OWNER_TOK\"\ngrant = \"admin\"\n[insights]\nenabled = true\nowner = \"owner\"\norigin = \"{bad_origin}\"\n"
        );
        let (_, out) = run_expect_startup_failure(
            &db.owner_url,
            &bad_toml,
            &[("PENATIA_INSIGHTS_WEB_DB_PASSWORD", WEB_PASSWORD)],
        );
        assert!(!out.contains(WEB_PASSWORD));
    }
    let owner_cli = db.connect_owner().await;
    let (p0, g0) = snapshot_principals_and_grants(&owner_cli).await;
    assert!(
        p0.is_empty(),
        "fresh missing-password failure must not seed principals"
    );
    assert!(
        g0.is_empty(),
        "fresh missing-password failure must not seed grants"
    );

    // Seed one baseline principal (`owner`) via a normal disabled start
    {
        let gw = SpawnedGateway::start(
            &db.owner_url,
            r#"
[[principal]]
name = "owner"
kind = "user"
token_env = "OWNER_TOK"
grant = "admin"
"#,
            None,
            &[],
            &[],
        );
        let _ = gw.stop_and_read_logs();
    }
    let before = snapshot_principals_and_grants(&owner_cli).await;
    assert_eq!(before.0.len(), 1);

    // Every invalid config below adds a new principal `admin2` to prove precheck aborts BEFORE seeding!
    type BadConfigCase = (
        &'static str,
        &'static str,
        Vec<(&'static str, &'static str)>,
    );
    let cases: Vec<BadConfigCase> = vec![
        (
            "missing_owner",
            r#"
[[principal]]
name = "admin2"
kind = "user"
token_env = "ADMIN2_TOK"
grant = "admin"
[insights]
enabled = true
origin = "http://127.0.0.1:{PORT}"
"#,
            vec![("PENATIA_INSIGHTS_WEB_DB_PASSWORD", WEB_PASSWORD)],
        ),
        (
            "unknown_owner",
            r#"
[[principal]]
name = "admin2"
kind = "user"
token_env = "ADMIN2_TOK"
grant = "admin"
[insights]
enabled = true
owner = "nobody"
origin = "http://127.0.0.1:{PORT}"
"#,
            vec![("PENATIA_INSIGHTS_WEB_DB_PASSWORD", WEB_PASSWORD)],
        ),
        (
            "non_admin_owner",
            r#"
[[principal]]
name = "admin2"
kind = "user"
token_env = "ADMIN2_TOK"
grant = "view"
[insights]
enabled = true
owner = "admin2"
origin = "http://127.0.0.1:{PORT}"
"#,
            vec![("PENATIA_INSIGHTS_WEB_DB_PASSWORD", WEB_PASSWORD)],
        ),
        (
            "duplicate_file_owner",
            r#"
[[principal]]
name = "owner"
kind = "user"
token_env = "OWNER_TOK"
grant = "admin"
[[principal]]
name = "owner"
kind = "user"
token_env = "ADMIN2_TOK"
grant = "admin"
[insights]
enabled = true
owner = "owner"
origin = "http://127.0.0.1:{PORT}"
"#,
            vec![("PENATIA_INSIGHTS_WEB_DB_PASSWORD", WEB_PASSWORD)],
        ),
        (
            "missing_origin",
            r#"
[[principal]]
name = "owner"
kind = "user"
token_env = "OWNER_TOK"
grant = "admin"
[[principal]]
name = "admin2"
kind = "user"
token_env = "ADMIN2_TOK"
grant = "admin"
[insights]
enabled = true
owner = "owner"
"#,
            vec![("PENATIA_INSIGHTS_WEB_DB_PASSWORD", WEB_PASSWORD)],
        ),
        (
            "malformed_origin_non_loopback_http",
            r#"
[[principal]]
name = "owner"
kind = "user"
token_env = "OWNER_TOK"
grant = "admin"
[[principal]]
name = "admin2"
kind = "user"
token_env = "ADMIN2_TOK"
grant = "admin"
[insights]
enabled = true
owner = "owner"
origin = "http://example.com:8080"
"#,
            vec![("PENATIA_INSIGHTS_WEB_DB_PASSWORD", WEB_PASSWORD)],
        ),
        (
            "malformed_origin_bad_ipv6_literal",
            r#"
[[principal]]
name = "owner"
kind = "user"
token_env = "OWNER_TOK"
grant = "admin"
[[principal]]
name = "admin2"
kind = "user"
token_env = "ADMIN2_TOK"
grant = "admin"
[insights]
enabled = true
owner = "owner"
origin = "https://[abc]"
"#,
            vec![("PENATIA_INSIGHTS_WEB_DB_PASSWORD", WEB_PASSWORD)],
        ),
        (
            "malformed_origin_noncanonical_ipv6",
            r#"
[[principal]]
name = "owner"
kind = "user"
token_env = "OWNER_TOK"
grant = "admin"
[[principal]]
name = "admin2"
kind = "user"
token_env = "ADMIN2_TOK"
grant = "admin"
[insights]
enabled = true
owner = "owner"
origin = "https://[::0:1]"
"#,
            vec![("PENATIA_INSIGHTS_WEB_DB_PASSWORD", WEB_PASSWORD)],
        ),
        (
            "malformed_origin_abbreviated_ipv4",
            r#"
[[principal]]
name = "owner"
kind = "user"
token_env = "OWNER_TOK"
grant = "admin"
[[principal]]
name = "admin2"
kind = "user"
token_env = "ADMIN2_TOK"
grant = "admin"
[insights]
enabled = true
owner = "owner"
origin = "https://127.1"
"#,
            vec![("PENATIA_INSIGHTS_WEB_DB_PASSWORD", WEB_PASSWORD)],
        ),
        (
            "malformed_origin_leading_zero_port",
            r#"
[[principal]]
name = "owner"
kind = "user"
token_env = "OWNER_TOK"
grant = "admin"
[[principal]]
name = "admin2"
kind = "user"
token_env = "ADMIN2_TOK"
grant = "admin"
[insights]
enabled = true
owner = "owner"
origin = "https://127.0.0.1:0443"
"#,
            vec![("PENATIA_INSIGHTS_WEB_DB_PASSWORD", WEB_PASSWORD)],
        ),
        (
            "missing_web_password_changed_principals",
            r#"
[[principal]]
name = "owner"
kind = "user"
token_env = "OWNER_TOK"
grant = "admin"
[[principal]]
name = "admin2"
kind = "user"
token_env = "ADMIN2_TOK"
grant = "admin"
[insights]
enabled = true
owner = "owner"
origin = "http://127.0.0.1:{PORT}"
"#,
            vec![],
        ),
    ];

    for (label, toml, env_vars) in cases {
        let (_, combined) = run_expect_startup_failure(&db.owner_url, toml, &env_vars);
        assert!(
            !combined.contains(WEB_PASSWORD),
            "{label}: error leaked web password"
        );
        let after = snapshot_principals_and_grants(&owner_cli).await;
        assert_eq!(
            after, before,
            "{label}: failed startup mutated app.principals or app.grants!"
        );
    }

    // Two active DB rows with the owner's name -> refused before seeding
    let extra_digest = vec![0x99_u8; 32];
    owner_cli
        .execute(
            "INSERT INTO app.principals (kind, name, token_sha256, created_at)
             VALUES ('user', 'owner', $1, now())",
            &[&extra_digest],
        )
        .await
        .unwrap();
    let before_dup_db = snapshot_principals_and_grants(&owner_cli).await;
    let _ = run_expect_startup_failure(
        &db.owner_url,
        r#"
[[principal]]
name = "owner"
kind = "user"
token_env = "OWNER_TOK"
grant = "admin"
[[principal]]
name = "admin2"
kind = "user"
token_env = "ADMIN2_TOK"
grant = "admin"
[insights]
enabled = true
owner = "owner"
origin = "http://127.0.0.1:{PORT}"
"#,
        &[("PENATIA_INSIGHTS_WEB_DB_PASSWORD", WEB_PASSWORD)],
    );
    let after_dup_db = snapshot_principals_and_grants(&owner_cli).await;
    assert_eq!(
        after_dup_db, before_dup_db,
        "duplicate DB owner rows must abort before seeding"
    );

    drop(owner_cli);
    lock.release().await;
    db.drop_db().await;
}

// ============================================================================
// 4. Enabled -> disabled -> operator revoke sequence (§3.2)
// ============================================================================

#[tokio::test]
async fn gateway_enabled_then_disabled_then_operator_revoke() {
    let Some(db) = TestDb::create("rev").await else {
        return;
    };
    let lock = RoleLock::acquire(&db.admin_url).await;

    let enabled_toml = r#"
[[principal]]
name = "owner"
kind = "user"
token_env = "OWNER_TOK"
grant = "admin"

[insights]
enabled = true
owner = "owner"
origin = "http://127.0.0.1:{PORT}"
"#;
    let disabled_toml = r#"
[[principal]]
name = "owner"
kind = "user"
token_env = "OWNER_TOK"
grant = "admin"

[insights]
enabled = false
"#;

    // 1. Start enabled with all 3 role passwords -> all 3 logins work
    {
        let gw = SpawnedGateway::start(
            &db.owner_url,
            enabled_toml,
            None,
            &[
                ("PENATIA_INSIGHTS_WEB_DB_PASSWORD", WEB_PASSWORD),
                ("PENATIA_INSIGHTS_CONFIG_DB_PASSWORD", CONFIG_PASSWORD),
                ("PENATIA_INSIGHTS_COLLECTOR_DB_PASSWORD", COLLECTOR_PASSWORD),
            ],
            &[],
        );
        let _ = gw.stop_and_read_logs();
    }
    assert!(db.try_login("insights_web", WEB_PASSWORD).await);
    assert!(db.try_login("insights_config", CONFIG_PASSWORD).await);
    assert!(db.try_login("insights_collector", COLLECTOR_PASSWORD).await);

    // 2. Restart disabled -> all 3 logins STILL work (disabled never alters roles)
    {
        let gw = SpawnedGateway::start(&db.owner_url, disabled_toml, None, &[], &[]);
        let _ = gw.stop_and_read_logs();
    }
    assert!(db.try_login("insights_web", WEB_PASSWORD).await);
    assert!(db.try_login("insights_config", CONFIG_PASSWORD).await);
    assert!(db.try_login("insights_collector", COLLECTOR_PASSWORD).await);

    // 3. Operator revokes the three roles -> all 3 logins now FAIL
    let owner = db.connect_owner().await;
    owner
        .batch_execute(
            "ALTER ROLE insights_web NOLOGIN PASSWORD NULL;
             ALTER ROLE insights_config NOLOGIN PASSWORD NULL;
             ALTER ROLE insights_collector NOLOGIN PASSWORD NULL;",
        )
        .await
        .unwrap();
    assert!(!db.try_login("insights_web", WEB_PASSWORD).await);
    assert!(!db.try_login("insights_config", CONFIG_PASSWORD).await);
    assert!(!db.try_login("insights_collector", COLLECTOR_PASSWORD).await);

    drop(owner);
    lock.release().await;
    db.drop_db().await;
}
