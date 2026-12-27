//! HTTP tests for opt-in `format=compact-v1` telemetry encoding (Penatia #4).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use penatia_app_http::{App, History, HistoryBucket, HistoryQuery, Tokens, router};
use penatia_core::Core;
use penatia_core::grants::Scope;
use penatia_core::model::{
    Access, CapabilityId, CapabilitySchema, Fidelity, Principal, Privilege, SeriesId, ValueType,
};
use penatia_core::registry::{DeviceSpec, EndpointSpec};
use serde_json::Value as Json_;
use tower::ServiceExt;

const TEMP: CapabilityId = CapabilityId::matter(0x0402, 0x0000);
const HUM: CapabilityId = CapabilityId::matter(0x0405, 0x0000);

fn schema(id: CapabilityId, unit: &str, fidelity: Fidelity) -> CapabilitySchema {
    CapabilitySchema {
        id,
        value_type: ValueType::Float,
        access: Access::READ,
        unit: Some(unit.into()),
        min: None,
        max: None,
        fidelity,
    }
}

/// Device with two endpoints sharing the same capability ID (`TEMP`), plus an
/// empty series (`HUM`), an owner, and an agent granted only endpoint 1.
fn app_with_history(buckets_by_series: HashMap<SeriesId, Vec<HistoryBucket>>) -> App {
    let mut core = Core::in_memory();
    let device = core
        .declare(DeviceSpec {
            plugin: "test".into(),
            key: "dual".into(),
            name: "Dual sensor".into(),
            vendor: None,
            model: None,
            endpoints: vec![
                EndpointSpec {
                    number: 1,
                    device_type: None,
                    label: "Indoor".into(),
                    capabilities: vec![
                        schema(TEMP, "°C", Fidelity::Reported),
                        schema(HUM, "%", Fidelity::Reported),
                    ],
                },
                EndpointSpec {
                    number: 2,
                    device_type: None,
                    label: "Outdoor".into(),
                    capabilities: vec![schema(TEMP, "°C", Fidelity::Assumed)],
                },
            ],
        })
        .unwrap();
    core.adopt(device).unwrap();
    core.grants_mut()
        .grant(Principal::User(1), Scope::All, Privilege::Admin, None);
    core.grants_mut().grant(
        Principal::Agent(1),
        Scope::Endpoint(device, 1),
        Privilege::View,
        None,
    );

    let mut tokens = Tokens::new();
    tokens.insert("owner", Principal::User(1));
    tokens.insert("ep1-agent", Principal::Agent(1));

    let map = Arc::new(buckets_by_series);
    let history: History = Arc::new(move |query: HistoryQuery| {
        let map = map.clone();
        Box::pin(async move {
            Ok(query
                .series
                .iter()
                .filter_map(|id| map.get(id).map(|b| (*id, b.clone())))
                .collect())
        })
    });

    App {
        core: Arc::new(Mutex::new(core)),
        tokens: Arc::new(tokens),
        provision: None,
        locations: None,
        catalog: Arc::default(),
        dispatch: None,
        history: Some(history),
        updates: None,
        web: None,
    }
}

async fn get(app: &App, path: &str, token: &str) -> (StatusCode, Json_) {
    let req = Request::builder()
        .uri(path)
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .body(Body::empty())
        .unwrap();
    let resp = router(app.clone()).oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Json_::Null),
    )
}

fn decode_compact_points(from: i64, bucket_ms: f64, raw: &[Json_]) -> Vec<Json_> {
    raw.iter()
        .map(|row| {
            let arr = row.as_array().expect("compact tuple");
            assert_eq!(arr.len(), 5);
            let idx = arr[0].as_u64().expect("bucket index");
            #[allow(clippy::cast_possible_truncation, clippy::cast_precision_loss)]
            let t = from + ((idx as f64 + 0.5) * bucket_ms).round() as i64;
            serde_json::json!({
                "t": t,
                "v": arr[1],
                "min": arr[2],
                "max": arr[3],
                "n": arr[4],
            })
        })
        .collect()
}

#[tokio::test]
async fn compact_v1_matches_legacy_and_rejects_unknown_formats() {
    // Series IDs assigned by Core::declare in order: 1 (ep1 TEMP), 2 (ep1 HUM, empty), 3 (ep2 TEMP).
    let mut map = HashMap::new();
    // Nonzero first index + sparse + full numeric precision.
    map.insert(
        SeriesId(1),
        vec![
            HistoryBucket {
                index: 2,
                samples: 3,
                avg: 23.456_789_012_3,
                min: 23.1,
                max: 23.9,
            },
            HistoryBucket {
                index: 5,
                samples: 1,
                avg: 0.0,
                min: 0.0,
                max: 0.0,
            },
        ],
    );
    // Series 2 (HUM) deliberately omitted to test empty series retention.
    map.insert(
        SeriesId(3),
        vec![HistoryBucket {
            index: 0,
            samples: 7,
            avg: 31.25,
            min: 30.0,
            max: 32.5,
        }],
    );

    let app = app_with_history(map);

    // 1. Unknown or empty explicit format -> 400 BAD_REQUEST.
    for bad in [
        "format=unknown",
        "format=",
        "format=compact-v2",
        "format=json",
    ] {
        let (st, _) = get(
            &app,
            &format!("/api/v1/devices/1/telemetry?from=0&to=60000&buckets=6&{bad}"),
            "owner",
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{bad}");
    }

    // 2. Exact equivalence on standard integer widths AND fractional widths (e.g. 10000 / 3).
    for query in [
        "from=1000000&to=1060000&buckets=6",
        "from=1000000&to=1010000&buckets=7", // fractional bucket_ms = 1428.571428...
    ] {
        let (st_l, legacy) = get(
            &app,
            &format!("/api/v1/devices/1/telemetry?{query}"),
            "owner",
        )
        .await;
        let (st_c, compact) = get(
            &app,
            &format!("/api/v1/devices/1/telemetry?{query}&format=compact-v1"),
            "owner",
        )
        .await;
        assert_eq!(st_l, StatusCode::OK);
        assert_eq!(st_c, StatusCode::OK);
        assert!(legacy.get("format").is_none(), "legacy must omit format");
        assert_eq!(compact["format"], "compact-v1");
        assert_eq!(compact["device"], legacy["device"]);
        assert_eq!(compact["from"], legacy["from"]);
        assert_eq!(compact["to"], legacy["to"]);
        assert_eq!(compact["bucket_ms"], legacy["bucket_ms"]);

        let ls = legacy["series"].as_array().unwrap();
        let cs = compact["series"].as_array().unwrap();
        assert_eq!(ls.len(), 3);
        assert_eq!(cs.len(), 3);

        // Repeated TEMP across endpoints 1 and 2, plus empty HUM series present.
        assert_eq!(cs[0]["endpoint"], 1);
        assert_eq!(cs[0]["capability"], "0x0402/0x0000");
        assert_eq!(cs[1]["endpoint"], 1);
        assert_eq!(cs[1]["capability"], "0x0405/0x0000");
        assert_eq!(cs[1]["points"].as_array().unwrap().len(), 0);
        assert_eq!(cs[2]["endpoint"], 2);
        assert_eq!(cs[2]["capability"], "0x0402/0x0000");
        assert_eq!(cs[2]["fidelity"], "assumed");

        let from = compact["from"].as_i64().unwrap();
        let bucket_ms = compact["bucket_ms"].as_f64().unwrap();
        for (l, c) in ls.iter().zip(cs.iter()) {
            assert_eq!(c["endpoint"], l["endpoint"]);
            assert_eq!(c["capability"], l["capability"]);
            assert_eq!(c["unit"], l["unit"]);
            assert_eq!(c["fidelity"], l["fidelity"]);
            let decoded = decode_compact_points(from, bucket_ms, c["points"].as_array().unwrap());
            assert_eq!(Json_::Array(decoded), l["points"]);
        }
    }

    // 3. Grant filtering works identically under compact-v1 (ep1-agent sees only endpoint 1).
    let (st_l, legacy_agent) = get(
        &app,
        "/api/v1/devices/1/telemetry?from=0&to=60000&buckets=6",
        "ep1-agent",
    )
    .await;
    let (st_c, compact_agent) = get(
        &app,
        "/api/v1/devices/1/telemetry?from=0&to=60000&buckets=6&format=compact-v1",
        "ep1-agent",
    )
    .await;
    assert_eq!(st_l, StatusCode::OK);
    assert_eq!(st_c, StatusCode::OK);
    let cs = compact_agent["series"].as_array().unwrap();
    assert_eq!(cs.len(), 2);
    assert!(cs.iter().all(|s| s["endpoint"] == 1));
    let from = compact_agent["from"].as_i64().unwrap();
    let bucket_ms = compact_agent["bucket_ms"].as_f64().unwrap();
    for (l, c) in legacy_agent["series"]
        .as_array()
        .unwrap()
        .iter()
        .zip(cs.iter())
    {
        let decoded = decode_compact_points(from, bucket_ms, c["points"].as_array().unwrap());
        assert_eq!(Json_::Array(decoded), l["points"]);
    }
}
