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
    while let Some((len_line, after_len)) = rest.split_once("\r\n") {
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

    // 7. C2 point mode on Studio (1/2) at B - 1 hour (on sample) AND B - 58 min (off sample):
    //    device 5 (NAS) has exact seeded CPU value 8.0 (`6 + wave[(12*3)%7] = 6 + 2`),
    //    sample_at = B - 1h, age_ms = 0 at B - 1h and age_ms = 120_000 at B - 58 min.
    let hist_at = b_ms - 3_600_000;
    let off_sample_at = b_ms - 58 * 60_000;
    let (st, studio_before) = http_request(
        port,
        "GET",
        &format!(
            "/api/v1/locations/telemetry?place=1/2&capabilities=x.host.cpu-percent&at={hist_at},{off_sample_at}"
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
    assert_eq!(nas_before["readings"][0]["value"], 8.0);
    assert_eq!(nas_before["readings"][0]["sample_at"], hist_at);
    assert_eq!(nas_before["readings"][0]["age_ms"], 0);
    assert_eq!(nas_before["readings"][0]["fresh"], true);

    let nas_off_sample = studio_before["moments"][1]["devices"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["device"] == 5)
        .expect("NAS in Studio at B - 58 min");
    assert_eq!(nas_off_sample["inside"], true);
    assert_eq!(nas_off_sample["readings"][0]["reason"], "ok");
    assert_eq!(nas_off_sample["readings"][0]["value"], 8.0);
    assert_eq!(nas_off_sample["readings"][0]["sample_at"], hist_at);
    assert_eq!(nas_off_sample["readings"][0]["age_ms"], 120_000);
    assert_eq!(nas_off_sample["readings"][0]["fresh"], true);

    // 7b. C2 bucket mode on Studio (1/2) over [B - 24h, B + 5 min) with CPU + disk ratio.
    let (st, studio_buckets) = http_request(
        port,
        "GET",
        &format!(
            "/api/v1/locations/telemetry?place=1/2&capabilities=x.host.cpu-percent&ratios=x.host.disk-used:x.host.disk-total&from={}&to={}&buckets=24",
            b_ms - 86_400_000,
            b_ms + 300_000
        ),
        Some(ADMIN_TOKEN),
        None,
    );
    assert_eq!(st, 200, "studio buckets: {studio_buckets}");
    assert_eq!(studio_buckets["mode"], "buckets");
    assert_eq!(studio_buckets["format"], "compact-v1");
    let nas_b = studio_buckets["devices"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["device"] == 5)
        .expect("NAS in Studio buckets");
    assert_eq!(nas_b["current"], true);
    assert_eq!(nas_b["retired"], false);
    assert_eq!(nas_b["series"][0]["kind"], "capability");
    assert_eq!(nas_b["series"][0]["samples"], 289);
    assert_eq!(nas_b["series"][1]["kind"], "ratio");
    assert_eq!(nas_b["series"][1]["samples"], 289);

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

    // 13. C5 audit filtered by Study (1/1) includes exact 6 rows (5 seeded + our move) and excludes denials.
    let (st, audit) = http_request(
        port,
        "GET",
        "/api/v1/locations/audit?place=1/1&after=0",
        Some(ADMIN_TOKEN),
        None,
    );
    assert_eq!(st, 200, "audit: {audit}");
    let events = audit["events"].as_array().unwrap();
    assert_eq!(events.len(), 6, "expected 6 Study audit events: {events:?}");
    assert!(events.iter().all(|e| e["outcome"] == "changed"));
    assert_eq!(events[0]["revision"], 13);
    assert_eq!(events[0]["target"]["id"], 5);

    // 14. Reader authorization on the real binary (C1, C2 bucket & point, C5):
    //     - 404 on empty Bedroom (1/4) for C1 and both C2 modes
    //     - 200 on Studio (1/2) for C1 (no revisions, place = null) and both C2 modes
    //     - 403 on audit
    let (st, _) = http_request(
        port,
        "GET",
        "/api/v1/locations/placements?place=1/4",
        Some(READER_TOKEN),
        None,
    );
    assert_eq!(st, 404);
    let (st, _) = http_request(
        port,
        "GET",
        &format!(
            "/api/v1/locations/telemetry?place=1/4&capabilities=x.host.cpu-percent&from={}&to={}&buckets=4",
            b_ms - 3_600_000,
            b_ms
        ),
        Some(READER_TOKEN),
        None,
    );
    assert_eq!(st, 404);
    let (st, _) = http_request(
        port,
        "GET",
        &format!(
            "/api/v1/locations/telemetry?place=1/4&capabilities=x.host.cpu-percent&at={hist_at}"
        ),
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
    let (st, r_c2_b) = http_request(
        port,
        "GET",
        &format!(
            "/api/v1/locations/telemetry?place=1/2&capabilities=x.host.cpu-percent&from={}&to={}&buckets=4",
            b_ms - 3_600_000,
            b_ms
        ),
        Some(READER_TOKEN),
        None,
    );
    assert_eq!(st, 200, "reader C2 buckets: {r_c2_b}");
    assert_eq!(r_c2_b["mode"], "buckets");
    assert!(!r_c2_b["devices"].as_array().unwrap().is_empty());

    let (st, r_c2_p) = http_request(
        port,
        "GET",
        &format!(
            "/api/v1/locations/telemetry?place=1/2&capabilities=x.host.cpu-percent&at={hist_at}"
        ),
        Some(READER_TOKEN),
        None,
    );
    assert_eq!(st, 200, "reader C2 points: {r_c2_p}");
    assert_eq!(r_c2_p["mode"], "points");
    let r_nas = r_c2_p["moments"][0]["devices"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["device"] == 5)
        .expect("Reader sees NAS in Studio at B - 1h");
    assert_eq!(r_nas["inside"], true);
    assert_eq!(r_nas["readings"][0]["value"], 8.0);

    let (st, _) = http_request(
        port,
        "GET",
        "/api/v1/locations/audit",
        Some(READER_TOKEN),
        None,
    );
    assert_eq!(st, 403);

    // 15. Astra #9: Real gateway reader-hidden & retired-device checks:
    //     a) Move every device currently in Study (devices 1, 5, 6) into Studio (1/2) so Study
    //        becomes empty -> hidden from Reader (404 on C1 & C2!), while Mac mini's (dev 4)
    //        past Study visit is redacted to `unknown` for Reader in C1 and C2!
    let (st, empty_study) = http_request(
        port,
        "POST",
        "/api/v1/locations",
        Some(ADMIN_TOKEN),
        Some(&json!({
            "op": "place_many",
            "revision": 13,
            "placements": [
                {"device_id": 1, "site_id": 1, "room_id": 2},
                {"device_id": 5, "site_id": 1, "room_id": 2},
                {"device_id": 6, "site_id": 1, "room_id": 2}
            ]
        })),
    );
    assert_eq!(st, 200, "empty Study via place_many: {empty_study}");
    assert_eq!(empty_study["revision"], 16);

    // Reader cannot address now-empty Study (1/1) on C1 or C2.
    assert_eq!(
        http_request(
            port,
            "GET",
            "/api/v1/locations/placements?place=1/1",
            Some(READER_TOKEN),
            None
        )
        .0,
        404
    );
    assert_eq!(
        http_request(
            port,
            "GET",
            &format!(
                "/api/v1/locations/telemetry?place=1/1&capabilities=x.host.cpu-percent&at={hist_at}"
            ),
            Some(READER_TOKEN),
            None
        )
        .0,
        404
    );
    // Reader C1 on Mac mini (device 4) sees its earlier Study visit redacted to `unknown`
    // with exact bounds [b_ms - 164_340_000, b_ms - 141_120_000)!
    let study_from = b_ms - 164_340_000;
    let study_to = b_ms - 141_120_000;
    let study_mid = b_ms - 150_000_000;
    let (st, r_mac_c1) = http_request(
        port,
        "GET",
        &format!(
            "/api/v1/locations/placements?device_id=4&from={}&to={}",
            study_from - 60_000,
            b_ms + 300_000
        ),
        Some(READER_TOKEN),
        None,
    );
    assert_eq!(st, 200, "reader C1 dev 4: {r_mac_c1}");
    assert!(
        r_mac_c1["spans"].as_array().unwrap().iter().any(|s| {
            s["kind"] == "unknown"
                && s["site_id"].is_null()
                && s["room_id"].is_null()
                && s["from"] == study_from
                && s["to"] == study_to
        }),
        "Reader must see exact redacted unknown span [{study_from}, {study_to}) for hidden Study visit: {r_mac_c1}"
    );

    // Astra #9: Verify device 4's exact hidden Study visit via visible Studio (1/2) in BOTH
    // C2 bucket mode (`unknown[]` exact bounds) AND C2 point mode (`inside: null, reason: "unknown"`).
    let (st, r_studio_b) = http_request(
        port,
        "GET",
        &format!(
            "/api/v1/locations/telemetry?place=1/2&capabilities=x.host.cpu-percent&from={}&to={}&buckets=10",
            study_from - 60_000,
            b_ms + 300_000
        ),
        Some(READER_TOKEN),
        None,
    );
    assert_eq!(st, 200, "reader C2 buckets Studio: {r_studio_b}");
    let r_d4_b = r_studio_b["devices"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["device"] == 4)
        .expect("device 4 present in Reader Studio buckets");
    assert!(
        r_d4_b["unknown"]
            .as_array()
            .unwrap()
            .iter()
            .any(|u| u["from"] == study_from && u["to"] == study_to),
        "Reader Studio buckets must carry exact hidden Study unknown bounds [{study_from}, {study_to}): {r_d4_b}"
    );

    let (st, r_studio_p) = http_request(
        port,
        "GET",
        &format!(
            "/api/v1/locations/telemetry?place=1/2&capabilities=x.host.cpu-percent&at={study_mid}"
        ),
        Some(READER_TOKEN),
        None,
    );
    assert_eq!(
        st, 200,
        "reader C2 points Studio at hidden Study mid: {r_studio_p}"
    );
    let r_d4_p = r_studio_p["moments"][0]["devices"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["device"] == 4)
        .expect("device 4 present in Reader Studio points");
    assert!(
        r_d4_p["inside"].is_null(),
        "expected inside: null, got {r_d4_p}"
    );
    assert!(
        r_d4_p["visit"].is_null(),
        "expected visit: null, got {r_d4_p}"
    );
    assert_eq!(r_d4_p["readings"][0]["reason"], "unknown");
    assert!(r_d4_p["readings"][0]["value"].is_null());

    // Fable R2-4: Reader C3 on visible device 4 succeeds with reported measurement stats.
    let (st, r_c3) = http_request(
        port,
        "GET",
        &format!(
            "/api/v1/devices/4/measurements?from={}&to={}",
            b_ms - 86_400_000,
            b_ms + 300_000
        ),
        Some(READER_TOKEN),
        None,
    );
    assert_eq!(st, 200, "reader C3 dev 4: {r_c3}");
    assert_eq!(r_c3["device"], 4);
    let r_c3_cpu = r_c3["measurements"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["capability"] == "x.host.cpu-percent")
        .expect("reader C3 lists x.host.cpu-percent");
    assert!(r_c3_cpu["samples"].as_i64().unwrap() > 0);

    //     b) Insert a retired device (id 99) placed in Studio during [B - 2h, B - 30m) with a
    //        historical CPU reading at B - 1h directly in DB, and verify through the live gateway:
    //        - Admin sees retired: true in C1, C2 buckets, and C2 points
    //        - Reader omits retired device 99 from C1, C2 buckets, C2 points, and gets 404 on C1 device_id=99 & C3
    //        - place_many targeting retired device 99 returns 404!
    let (db_c, db_conn) = tokio_postgres::connect(&owner_url, NoTls).await.unwrap();
    tokio::spawn(db_conn);
    let ret_from = b_ms - 2 * 3_600_000;
    let ret_to = b_ms - 30 * 60_000;
    db_c.execute(
        "INSERT INTO app.devices (id, plugin_id, key, name, lifecycle, created_at, site_id, room_id)
         OVERRIDING SYSTEM VALUE
         VALUES (99, 'host', 'retired-99', 'Retired Box', 'removed',
                 timestamptz 'epoch' + ($1::bigint * interval '1 millisecond'), NULL, NULL)",
        &[&(b_ms - 48 * 3_600_000)],
    )
    .await
    .unwrap();
    db_c.execute(
        "UPDATE app.device_removals
         SET removed_at = timestamptz 'epoch' + ($1::bigint * interval '1 millisecond'),
             provenance = 'recorded'
         WHERE device_id = 99",
        &[&ret_to],
    )
    .await
    .unwrap();
    db_c.execute(
        "INSERT INTO app.endpoints (device_id, number, label) VALUES (99, 1, 'Host')",
        &[],
    )
    .await
    .unwrap();
    db_c.execute(
        "INSERT INTO app.capabilities
             (id, device_id, endpoint, extension, value_type, readable, unit, fidelity)
         OVERRIDING SYSTEM VALUE
         VALUES (991, 99, 1, 'x.host.cpu-percent', 'float', true, '%', 'reported')",
        &[],
    )
    .await
    .unwrap();
    db_c.execute(
        "INSERT INTO app.device_placements
             (device_id, site_id, room_id, from_at, to_at, from_revision, to_revision, provenance)
         VALUES (99, 1, 2,
                 timestamptz 'epoch' + ($1::bigint * interval '1 millisecond'),
                 timestamptz 'epoch' + ($2::bigint * interval '1 millisecond'),
                 1, 2, 'live')",
        &[&ret_from, &ret_to],
    )
    .await
    .unwrap();
    db_c.execute(
        "INSERT INTO telemetry.telemetry (ts, device_id, metric_id, value)
         VALUES (timestamptz 'epoch' + ($1::bigint * interval '1 millisecond'), 99, 991, 42.5)",
        &[&hist_at],
    )
    .await
    .unwrap();
    drop(db_c);

    // Admin C1: sees retired device 99 with exact [ret_from, ret_to) bounds on both ?place=1/2 and ?device_id=99.
    let (st, adm_ret_c1_place) = http_request(
        port,
        "GET",
        &format!(
            "/api/v1/locations/placements?place=1/2&from={}&to={}",
            ret_from - 60_000,
            b_ms + 300_000
        ),
        Some(ADMIN_TOKEN),
        None,
    );
    assert_eq!(st, 200, "admin C1 place retired 99: {adm_ret_c1_place}");
    assert!(
        adm_ret_c1_place["spans"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| {
                s["device_id"] == 99
                    && s["retired"] == true
                    && s["kind"] == "placed"
                    && s["from"] == ret_from
                    && s["to"] == ret_to
            }),
        "Admin C1 ?place=1/2 must include retired device 99: {adm_ret_c1_place}"
    );
    let (st, adm_ret_c1_dev) = http_request(
        port,
        "GET",
        &format!(
            "/api/v1/locations/placements?device_id=99&from={}&to={}",
            ret_from - 60_000,
            b_ms + 300_000
        ),
        Some(ADMIN_TOKEN),
        None,
    );
    assert_eq!(st, 200, "admin C1 device 99: {adm_ret_c1_dev}");
    assert!(
        adm_ret_c1_dev["spans"].as_array().unwrap().iter().any(|s| {
            s["device_id"] == 99
                && s["retired"] == true
                && s["kind"] == "placed"
                && s["from"] == ret_from
                && s["to"] == ret_to
        }),
        "Admin C1 ?device_id=99 must include retired span: {adm_ret_c1_dev}"
    );

    // Reader C1: omits retired device 99 from ?place=1/2 and returns 404 on ?device_id=99 & C3.
    let (st, rdr_ret_c1_place) = http_request(
        port,
        "GET",
        &format!(
            "/api/v1/locations/placements?place=1/2&from={}&to={}",
            ret_from - 60_000,
            b_ms + 300_000
        ),
        Some(READER_TOKEN),
        None,
    );
    assert_eq!(st, 200);
    assert!(
        rdr_ret_c1_place["spans"]
            .as_array()
            .unwrap()
            .iter()
            .all(|s| s["device_id"] != 99),
        "Reader C1 ?place=1/2 must omit retired device 99"
    );
    assert_eq!(
        http_request(
            port,
            "GET",
            "/api/v1/locations/placements?device_id=99",
            Some(READER_TOKEN),
            None
        )
        .0,
        404
    );
    assert_eq!(
        http_request(
            port,
            "GET",
            "/api/v1/devices/99/measurements",
            Some(READER_TOKEN),
            None
        )
        .0,
        404
    );

    // Admin C2 buckets: sees retired device 99 with retired: true, current: false, avg 42.5;
    // Reader C2 buckets: omits retired device 99.
    let (st, adm_ret_b) = http_request(
        port,
        "GET",
        &format!(
            "/api/v1/locations/telemetry?place=1/2&capabilities=x.host.cpu-percent&from={}&to={}&buckets=4",
            ret_from - 60_000,
            b_ms + 300_000
        ),
        Some(ADMIN_TOKEN),
        None,
    );
    assert_eq!(st, 200, "admin C2 buckets retired 99: {adm_ret_b}");
    let d99_adm_b = adm_ret_b["devices"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["device"] == 99)
        .expect("Admin sees retired device 99 in C2 buckets");
    assert_eq!(d99_adm_b["retired"], true);
    assert_eq!(d99_adm_b["current"], false);
    assert_eq!(d99_adm_b["series"][0]["samples"], 1);
    assert_eq!(d99_adm_b["series"][0]["points"][0][1], 42.5);

    let (st, rdr_ret_b) = http_request(
        port,
        "GET",
        &format!(
            "/api/v1/locations/telemetry?place=1/2&capabilities=x.host.cpu-percent&from={}&to={}&buckets=4",
            ret_from - 60_000,
            b_ms + 300_000
        ),
        Some(READER_TOKEN),
        None,
    );
    assert_eq!(st, 200);
    assert!(
        rdr_ret_b["devices"]
            .as_array()
            .unwrap()
            .iter()
            .all(|d| d["device"] != 99),
        "Reader C2 buckets must omit retired device 99"
    );

    // Admin sees retired device 99 with value 42.5 in C2 points; Reader omits it.
    let (st, adm_ret_p) = http_request(
        port,
        "GET",
        &format!(
            "/api/v1/locations/telemetry?place=1/2&capabilities=x.host.cpu-percent&at={hist_at}"
        ),
        Some(ADMIN_TOKEN),
        None,
    );
    assert_eq!(st, 200);
    let d99_adm = adm_ret_p["moments"][0]["devices"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["device"] == 99)
        .expect("Admin sees retired device 99 in C2 points");
    assert_eq!(d99_adm["retired"], true);
    assert_eq!(d99_adm["inside"], true);
    assert_eq!(d99_adm["readings"][0]["value"], 42.5);

    let (st, rdr_ret_p) = http_request(
        port,
        "GET",
        &format!(
            "/api/v1/locations/telemetry?place=1/2&capabilities=x.host.cpu-percent&at={hist_at}"
        ),
        Some(READER_TOKEN),
        None,
    );
    assert_eq!(st, 200);
    assert!(
        rdr_ret_p["moments"][0]["devices"]
            .as_array()
            .unwrap()
            .iter()
            .all(|d| d["device"] != 99),
        "Reader must not see retired device 99"
    );

    // Attempting place_many on retired device 99 returns 404.
    let (st, ret_move_err) = http_request(
        port,
        "POST",
        "/api/v1/locations",
        Some(ADMIN_TOKEN),
        Some(&json!({
            "op": "place_many",
            "revision": 16,
            "placements": [{"device_id": 99, "site_id": 1, "room_id": 2}]
        })),
    );
    assert_eq!(st, 404, "move retired device: {ret_move_err}");
    assert_eq!(ret_move_err["code"], "not_found");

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
