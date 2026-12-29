//! End-to-end gateway binary test for Locations backend (penatia#21, contract §6.4 & §8.8).
//!
//! Migrates a fresh disposable PostgreSQL database, applies `fixtures/places/live.sql`,
//! spawns the real `penatia` binary on the wall clock, and exercises C1, C2 (bucket + point),
//! C3, C4 (`place_many`), C5 (`audit`), and reader vs admin authorization over real HTTP/1.1.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use penatia_store::{DbConfig, Store};
use serde_json::{Value as Json, json};
use tokio_postgres::NoTls;

const LIVE_SQL: &str = include_str!("../../penatia-store/tests/fixtures/places/live.sql");
const APP_PASSWORD: &str = "app' password";
const TELEMETRY_PASSWORD: &str = "telemetry-password";
const ADMIN_TOKEN: &str = "penatia-21-gateway-admin-token-0001";
const READER_TOKEN: &str = "penatia-21-gateway-reader-token-0002";

static DB_SEQ: AtomicU64 = AtomicU64::new(1);

fn unix_ms_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}

fn replace_db_name(url: &str, new_db: &str) -> String {
    let (without_query, query) = match url.split_once('?') {
        Some((a, b)) => (a, Some(b)),
        None => (url, None),
    };
    let slash = without_query.rfind('/').expect("postgres URL has /dbname");
    let base = &without_query[..=slash];
    match query {
        Some(q) => format!("{base}{new_db}?{q}"),
        None => format!("{base}{new_db}"),
    }
}

fn free_loopback_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
    listener.local_addr().unwrap().port()
}

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Minimal HTTP/1.1 client over `std::net::TcpStream` (no extra dependencies).
fn http_request(
    port: u16,
    method: &str,
    path: &str,
    token: Option<&str>,
    body: Option<&Json>,
) -> (u16, Json) {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("connect gateway");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    stream
        .set_write_timeout(Some(Duration::from_secs(10)))
        .unwrap();

    let payload = body.map(|b| serde_json::to_string(b).unwrap());
    let mut req =
        format!("{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n");
    if let Some(tok) = token {
        req.push_str(&format!("Authorization: Bearer {tok}\r\n"));
    }
    if let Some(ref p) = payload {
        req.push_str("Content-Type: application/json\r\n");
        req.push_str(&format!("Content-Length: {}\r\n", p.len()));
    }
    req.push_str("\r\n");
    if let Some(ref p) = payload {
        req.push_str(p);
    }

    stream.write_all(req.as_bytes()).expect("write request");
    stream.flush().expect("flush request");

    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).expect("read response");
    let text = String::from_utf8(raw).expect("utf-8 response");
    let (head, body_part) = text
        .split_once("\r\n\r\n")
        .expect("HTTP header/body separator");
    let status_line = head.lines().next().expect("status line");
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .expect("status code")
        .parse()
        .expect("numeric status");

    // Decode chunked transfer encoding if present.
    let is_chunked = head.lines().any(|l| {
        let lower = l.to_ascii_lowercase();
        lower.starts_with("transfer-encoding:") && lower.contains("chunked")
    });
    let decoded_body = if is_chunked {
        decode_chunked(body_part)
    } else {
        body_part.to_owned()
    };
    let json_body: Json = serde_json::from_str(&decoded_body).unwrap_or_else(|e| {
        panic!("invalid JSON (status {status}): {e}\nraw body:\n{decoded_body}")
    });
    (status, json_body)
}

fn decode_chunked(input: &str) -> String {
    let mut out = String::new();
    let mut rest = input;
    loop {
        let Some((len_line, after_len)) = rest.split_once("\r\n") else {
            break;
        };
        let len_hex = len_line.split(';').next().unwrap_or("").trim();
        let len = usize::from_str_radix(len_hex, 16).unwrap_or(0);
        if len == 0 {
            break;
        }
        out.push_str(&after_len[..len]);
        rest = &after_len[len + 2..];
    }
    out
}

#[tokio::test]
async fn places_gateway_end_to_end_with_live_seed() {
    let Ok(base_url) = std::env::var("PENATIA_TEST_DATABASE_URL") else {
        eprintln!("skipped: PENATIA_TEST_DATABASE_URL is not set");
        return;
    };

    // 1. Create a fresh disposable database.
    let seq = DB_SEQ.fetch_add(1, Ordering::Relaxed);
    let db_name = format!("penatia_places_gw_{}_{seq}", std::process::id());
    let (admin_client, admin_conn) = tokio_postgres::connect(&base_url, NoTls).await.unwrap();
    tokio::spawn(admin_conn);
    admin_client
        .batch_execute(&format!("CREATE DATABASE \"{db_name}\""))
        .await
        .unwrap();
    let owner_url = replace_db_name(&base_url, &db_name);

    // 2. Run migrations via Store::connect, then disconnect before seeding.
    let (store, applied) = Store::connect(&DbConfig {
        owner_url: owner_url.clone(),
        app_password: APP_PASSWORD.to_owned(),
        telemetry_password: TELEMETRY_PASSWORD.to_owned(),
    })
    .await
    .unwrap();
    assert!(applied.contains(&"0008_placement_history.sql"));
    drop(store);

    // 3. Apply fixtures/places/live.sql as owner and capture B (`b_ms`).
    let (owner_client, owner_conn) = tokio_postgres::connect(&owner_url, NoTls).await.unwrap();
    tokio::spawn(owner_conn);
    let messages = owner_client.simple_query(LIVE_SQL).await.unwrap();
    let mut b_ms: Option<i64> = None;
    for msg in messages {
        if let tokio_postgres::SimpleQueryMessage::Row(row) = msg
            && let Some(val) = row.get(0)
        {
            b_ms = Some(val.parse::<i64>().expect("b_ms integer"));
        }
    }
    let b_ms = b_ms.expect("live.sql final SELECT must return B in milliseconds");
    drop(owner_client);

    // 4. Write temporary gateway config (no plugins, admin + reader principals).
    let dir = tempfile::tempdir().unwrap();
    let config_path = dir.path().join("penatia.toml");
    std::fs::write(
        &config_path,
        r#"
[[principal]]
kind = "user"
name = "owner"
token_env = "PENATIA_GW_ADMIN_TOKEN"
grant = "admin"

[[principal]]
kind = "user"
name = "viewer"
token_env = "PENATIA_GW_READER_TOKEN"
grant = "view"
"#,
    )
    .unwrap();

    // 5. Spawn the real `penatia` binary ONLY AFTER migration + seeding!
    let port = free_loopback_port();
    let bin = env!("CARGO_BIN_EXE_penatia");
    let child = Command::new(bin)
        .args([
            "serve",
            "--listen",
            &format!("127.0.0.1:{port}"),
            "--config",
            config_path.to_str().unwrap(),
        ])
        .env("PENATIA_DATABASE_URL", &owner_url)
        .env("PENATIA_APP_DB_PASSWORD", APP_PASSWORD)
        .env("PENATIA_TELEMETRY_DB_PASSWORD", TELEMETRY_PASSWORD)
        .env("PENATIA_GW_ADMIN_TOKEN", ADMIN_TOKEN)
        .env("PENATIA_GW_READER_TOKEN", READER_TOKEN)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn penatia gateway binary");
    let _guard = ChildGuard(child);

    // Wait for /health to answer 200.
    let mut ready = false;
    for _ in 0..100 {
        if TcpStream::connect(("127.0.0.1", port)).is_ok() {
            let (st, body) = http_request(port, "GET", "/health", None, None);
            if st == 200 && body["status"] == "ok" {
                ready = true;
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(
        ready,
        "penatia gateway did not become healthy on port {port}"
    );

    // 6. Verify legacy GET /api/v1/locations returns seeded revision 12 and 7 placements.
    let (st, loc) = http_request(port, "GET", "/api/v1/locations", Some(ADMIN_TOKEN), None);
    assert_eq!(st, 200);
    assert_eq!(loc["revision"], 12);
    assert_eq!(loc["can_manage"], true);
    assert_eq!(loc["sites"].as_array().unwrap().len(), 1);
    assert_eq!(loc["rooms"].as_array().unwrap().len(), 4);
    assert_eq!(loc["placements"].as_array().unwrap().len(), 7);

    // 7. C2 point mode on Studio (1/2) at B - 1 hour: device 5 (NAS) has its seeded reading
    //    with exact timestamp B - 1h.
    let hist_at = b_ms - 3_600_000;
    let (st, studio_before) = http_request(
        port,
        "GET",
        &format!(
            "/api/v1/locations/telemetry?place=1/2&capabilities=x.host.cpu-percent&at={hist_at}"
        ),
        Some(ADMIN_TOKEN),
        None,
    );
    assert_eq!(st, 200, "studio point before move: {studio_before}");
    assert_eq!(studio_before["mode"], "points");
    let nas_before = studio_before["moments"][0]["devices"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["device"] == 5)
        .expect("NAS in Studio before move");
    assert_eq!(nas_before["inside"], true);
    assert_eq!(nas_before["readings"][0]["reason"], "ok");
    assert_eq!(nas_before["readings"][0]["sample_at"], hist_at);
    assert_eq!(nas_before["readings"][0]["age_ms"], 0);
    assert_eq!(nas_before["readings"][0]["fresh"], true);

    // 8. C3 device measurements on device 5: reports all 4 host capabilities with samples > 0.
    let (st, meas) = http_request(
        port,
        "GET",
        &format!(
            "/api/v1/devices/5/measurements?from={}&to={}",
            b_ms - 86_400_000,
            b_ms + 60_000
        ),
        Some(ADMIN_TOKEN),
        None,
    );
    assert_eq!(st, 200, "measurements: {meas}");
    assert_eq!(meas["device"], 5);
    assert_eq!(meas["measurements"].as_array().unwrap().len(), 4);
    assert!(
        meas["measurements"]
            .as_array()
            .unwrap()
            .iter()
            .all(|m| m["samples"].as_i64().unwrap() == 289)
    );

    // 9. C4 place_many: move NAS (device 5) from Studio (1/2) to Study (1/1) at wall clock.
    let send_ms = unix_ms_now() - 5; // allow 5ms clock skew against Postgres clock_timestamp()
    let (st, move_res) = http_request(
        port,
        "POST",
        "/api/v1/locations",
        Some(ADMIN_TOKEN),
        Some(&json!({
            "op": "place_many",
            "revision": 12,
            "placements": [{"device_id": 5, "site_id": 1, "room_id": 1}]
        })),
    );
    let recv_ms = unix_ms_now() + 5;
    assert_eq!(st, 200, "place_many: {move_res}");
    assert_eq!(move_res["revision"], 13);
    assert_eq!(move_res["changed"], true);
    assert_eq!(move_res["id"], 5);
    assert_eq!(move_res["moved"][0]["device_id"], 5);
    assert_eq!(move_res["moved"][0]["from"]["site_id"], 1);
    assert_eq!(move_res["moved"][0]["from"]["room_id"], 2);
    assert_eq!(move_res["unchanged"], json!([]));

    // 10. C1 placements for device 5: new Study span starts between send_ms and recv_ms.
    let (st, c1) = http_request(
        port,
        "GET",
        "/api/v1/locations/placements?device_id=5",
        Some(ADMIN_TOKEN),
        None,
    );
    assert_eq!(st, 200, "c1: {c1}");
    let spans = c1["spans"].as_array().unwrap();
    let study_span = spans
        .iter()
        .find(|s| s["kind"] == "placed" && s["room_id"] == 1 && s["to"].is_null())
        .expect("open Study span for NAS");
    let eff_from = study_span["from"].as_i64().unwrap();
    assert!(
        eff_from >= send_ms && eff_from <= recv_ms,
        "Study span start {eff_from} outside [{send_ms}, {recv_ms}]"
    );

    // 11. C2 point mode on ORIGINAL room Studio (1/2) at B - 1h STILL returns seeded reading!
    let (st, studio_after) = http_request(
        port,
        "GET",
        &format!(
            "/api/v1/locations/telemetry?place=1/2&capabilities=x.host.cpu-percent&at={hist_at}"
        ),
        Some(ADMIN_TOKEN),
        None,
    );
    assert_eq!(st, 200);
    let nas_studio_after = studio_after["moments"][0]["devices"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["device"] == 5)
        .expect("NAS historical Studio reading");
    assert_eq!(nas_studio_after["inside"], true);
    assert_eq!(nas_studio_after["readings"][0]["reason"], "ok");
    assert_eq!(nas_studio_after["readings"][0]["sample_at"], hist_at);

    // 12. C2 point mode on DESTINATION Study (1/1) at post-move instant >= eff_from:
    //     NAS is inside, reason = "missing" (no sample since entering Study!).
    let post_at = unix_ms_now().max(eff_from);
    let (st, study_after) = http_request(
        port,
        "GET",
        &format!(
            "/api/v1/locations/telemetry?place=1/1&capabilities=x.host.cpu-percent&at={post_at}"
        ),
        Some(ADMIN_TOKEN),
        None,
    );
    assert_eq!(st, 200, "study point after move: {study_after}");
    let nas_study_after = study_after["moments"][0]["devices"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["device"] == 5)
        .expect("NAS in Study after move");
    assert_eq!(nas_study_after["inside"], true);
    assert_eq!(nas_study_after["readings"][0]["reason"], "missing");
    assert!(nas_study_after["readings"][0]["value"].is_null());

    // 13. C5 audit filtered by Study (1/1) includes the move row and excludes denials.
    let (st, audit) = http_request(
        port,
        "GET",
        "/api/v1/locations/audit?place=1/1&after=0",
        Some(ADMIN_TOKEN),
        None,
    );
    assert_eq!(st, 200, "audit: {audit}");
    let events = audit["events"].as_array().unwrap();
    assert!(events.iter().all(|e| e["outcome"] == "changed"));
    assert_eq!(events[0]["revision"], 13);
    assert_eq!(events[0]["target"]["id"], 5);

    // 14. Reader authorization on the real binary:
    //     - 404 on empty Bedroom (1/4)
    //     - 200 on Studio (1/2) with no revisions and place = null
    //     - 403 on audit
    let (st, _) = http_request(
        port,
        "GET",
        "/api/v1/locations/placements?place=1/4",
        Some(READER_TOKEN),
        None,
    );
    assert_eq!(st, 404);
    let (st, r_c1) = http_request(
        port,
        "GET",
        "/api/v1/locations/placements?place=1/2",
        Some(READER_TOKEN),
        None,
    );
    assert_eq!(st, 200);
    assert!(r_c1["place"].is_null());
    assert!(
        r_c1["spans"]
            .as_array()
            .unwrap()
            .iter()
            .all(|s| !s.as_object().unwrap().contains_key("from_revision"))
    );
    let (st, _) = http_request(
        port,
        "GET",
        "/api/v1/locations/audit",
        Some(READER_TOKEN),
        None,
    );
    assert_eq!(st, 403);

    // Stop child before dropping database.
    drop(_guard);
    let _ = admin_client
        .execute(
            "SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE datname = $1",
            &[&db_name],
        )
        .await;
    let _ = admin_client
        .batch_execute(&format!("DROP DATABASE IF EXISTS \"{db_name}\""))
        .await;
}
