//! HTTP API tests for GPU monitoring capabilities and telemetry (Penatia #13).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use http_body_util::BodyExt;
use penatia_app_http::{App, History, HistoryBucket, HistoryQuery, Tokens, router};
use penatia_core::Core;
use penatia_core::grants::Scope;
use penatia_core::model::{
    Access, CapabilityId, CapabilitySchema, Fidelity, Principal, Privilege, SeriesId, Value,
    ValueType,
};
use penatia_core::registry::{DeviceSpec, EndpointSpec};
use serde_json::Value as Json_;
use tower::ServiceExt;

fn gpu_schema(
    id: &str,
    value_type: ValueType,
    unit: Option<&str>,
    min: Option<f64>,
    max: Option<f64>,
) -> CapabilitySchema {
    CapabilitySchema {
        id: CapabilityId::extension(id).unwrap(),
        value_type,
        access: Access::READ.nullable(),
        unit: unit.map(str::to_owned),
        min,
        max,
        fidelity: Fidelity::Reported,
    }
}

fn app_with_gpu(buckets: HashMap<SeriesId, Vec<HistoryBucket>>) -> App {
    let mut core = Core::in_memory();
    let device = core
        .declare(DeviceSpec {
            plugin: "dev.conol.host@test".into(),
            key: "host".into(),
            name: "Workstation".into(),
            vendor: None,
            model: Some("Penatia Agent".into()),
            endpoints: vec![
                EndpointSpec {
                    number: 1,
                    device_type: None,
                    label: "Processor".into(),
                    capabilities: vec![
                        gpu_schema(
                            "x.host.cpu-percent",
                            ValueType::Float,
                            Some("%"),
                            Some(0.0),
                            Some(100.0),
                        ),
                        gpu_schema("x.host.gpu-scan", ValueType::Text, None, None, None),
                        gpu_schema(
                            "x.host.gpu-3f9c0a17b2e4-info",
                            ValueType::Text,
                            None,
                            None,
                            None,
                        ),
                        gpu_schema(
                            "x.host.gpu-3f9c0a17b2e4-utilization",
                            ValueType::Float,
                            Some("%"),
                            Some(0.0),
                            Some(100.0),
                        ),
                        gpu_schema(
                            "x.host.gpu-3f9c0a17b2e4-temperature",
                            ValueType::Float,
                            Some("°C"),
                            Some(-50.0),
                            Some(200.0),
                        ),
                    ],
                },
                EndpointSpec {
                    number: 2,
                    device_type: None,
                    label: "Memory and swap".into(),
                    capabilities: vec![gpu_schema(
                        "x.host.memory-percent",
                        ValueType::Float,
                        Some("%"),
                        Some(0.0),
                        Some(100.0),
                    )],
                },
            ],
        })
        .unwrap();
    core.adopt(device).unwrap();
    core.ingest(
        "dev.conol.host@test",
        "host",
        1,
        &CapabilityId::extension("x.host.gpu-scan").unwrap(),
        Value::Text(r#"{"v":1,"n":1,"more":0}"#.into()),
        1_000,
    )
    .unwrap();
    core.ingest(
        "dev.conol.host@test",
        "host",
        1,
        &CapabilityId::extension("x.host.gpu-3f9c0a17b2e4-utilization").unwrap(),
        Value::Float(47.0),
        1_000,
    )
    .unwrap();

    core.grants_mut()
        .grant(Principal::User(1), Scope::All, Privilege::Admin, None);
    // Agent granted ONLY endpoint 2 (Memory), so endpoint 1 (including GPUs) must be hidden.
    core.grants_mut().grant(
        Principal::Agent(2),
        Scope::Endpoint(device, 2),
        Privilege::View,
        None,
    );

    let mut tokens = Tokens::new();
    tokens.insert("owner", Principal::User(1));
    tokens.insert("ep2-agent", Principal::Agent(2));

    let map = Arc::new(buckets);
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
        catalog: Arc::default(),
        dispatch: Some(Arc::new(|_| {})),
        history: Some(history),
        locations: None,
        updates: None,
        web: None,
    }
}

async fn request(
    app: &App,
    method: Method,
    path: &str,
    token: &str,
    body: Option<Json_>,
) -> (StatusCode, Json_) {
    let mut builder = Request::builder()
        .method(method)
        .uri(path)
        .header(header::AUTHORIZATION, format!("Bearer {token}"));
    let req = if let Some(b) = body {
        builder = builder.header(header::CONTENT_TYPE, "application/json");
        builder.body(Body::from(b.to_string())).unwrap()
    } else {
        builder.body(Body::empty()).unwrap()
    };
    let resp = router(app.clone()).oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Json_::Null),
    )
}

#[tokio::test]
async fn device_detail_lists_gpu_capabilities_read_only() {
    let app = app_with_gpu(HashMap::new());
    let (status, body) = request(&app, Method::GET, "/api/v1/devices/1", "owner", None).await;
    assert_eq!(status, StatusCode::OK);
    let ep1 = body["endpoints"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["number"] == 1)
        .unwrap();
    let gpu_caps: Vec<&Json_> = ep1["capabilities"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|c| c["id"].as_str().unwrap().starts_with("x.host.gpu-"))
        .collect();
    assert_eq!(gpu_caps.len(), 4);
    for cap in gpu_caps {
        assert_eq!(cap["writable"], false);
        assert_eq!(cap["can_set"], false);
        assert_eq!(cap["nullable"], true);
    }
}

#[tokio::test]
async fn gpu_history_matches_in_compact_and_object_formats() {
    // Series IDs on endpoint 1: 1=cpu, 2=gpu-scan, 3=gpu-info, 4=gpu-utilization, 5=gpu-temperature.
    let mut buckets = HashMap::new();
    buckets.insert(
        SeriesId(4),
        vec![HistoryBucket {
            index: 1,
            samples: 4,
            avg: 47.5,
            min: 40.0,
            max: 55.0,
        }],
    );
    buckets.insert(
        SeriesId(5),
        vec![HistoryBucket {
            index: 1,
            samples: 4,
            avg: 61.2,
            min: 60.0,
            max: 62.5,
        }],
    );
    let app = app_with_gpu(buckets);
    let caps =
        "capabilities=x.host.gpu-3f9c0a17b2e4-utilization,x.host.gpu-3f9c0a17b2e4-temperature";
    let (st_l, legacy) = request(
        &app,
        Method::GET,
        &format!("/api/v1/devices/1/telemetry?from=1000000&to=1060000&buckets=6&{caps}"),
        "owner",
        None,
    )
    .await;
    let (st_c, compact) = request(
        &app,
        Method::GET,
        &format!(
            "/api/v1/devices/1/telemetry?from=1000000&to=1060000&buckets=6&{caps}&format=compact-v1"
        ),
        "owner",
        None,
    )
    .await;
    assert_eq!(st_l, StatusCode::OK);
    assert_eq!(st_c, StatusCode::OK);
    let ls = legacy["series"].as_array().unwrap();
    let cs = compact["series"].as_array().unwrap();
    assert_eq!(ls.len(), 2);
    assert_eq!(cs.len(), 2);
    let from = compact["from"].as_i64().unwrap();
    let bucket_ms = compact["bucket_ms"].as_f64().unwrap();
    for (l, c) in ls.iter().zip(cs.iter()) {
        assert_eq!(l["capability"], c["capability"]);
        let row = c["points"][0].as_array().unwrap();
        let idx = row[0].as_u64().unwrap();
        #[allow(clippy::cast_possible_truncation, clippy::cast_precision_loss)]
        let t = from + ((idx as f64 + 0.5) * bucket_ms).round() as i64;
        assert_eq!(l["points"][0]["t"], t);
        assert_eq!(l["points"][0]["v"], row[1]);
        assert_eq!(l["points"][0]["min"], row[2]);
        assert_eq!(l["points"][0]["max"], row[3]);
        assert_eq!(l["points"][0]["n"], row[4]);
    }
}

#[tokio::test]
async fn ungranted_gpu_capabilities_are_hidden() {
    let mut buckets = HashMap::new();
    buckets.insert(
        SeriesId(4),
        vec![HistoryBucket {
            index: 0,
            samples: 1,
            avg: 50.0,
            min: 50.0,
            max: 50.0,
        }],
    );
    let app = app_with_gpu(buckets);
    let (st, detail) = request(&app, Method::GET, "/api/v1/devices/1", "ep2-agent", None).await;
    assert_eq!(st, StatusCode::OK);
    let visible_ids: Vec<&str> = detail["endpoints"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|e| e["capabilities"].as_array().unwrap())
        .map(|c| c["id"].as_str().unwrap())
        .collect();
    assert_eq!(visible_ids, vec!["x.host.memory-percent"]);
    assert!(!visible_ids.iter().any(|id| id.starts_with("x.host.gpu-")));

    let (st_t, telem) = request(
        &app,
        Method::GET,
        "/api/v1/devices/1/telemetry?from=0&to=60000&buckets=6&capabilities=x.host.gpu-3f9c0a17b2e4-utilization",
        "ep2-agent",
        None,
    )
    .await;
    assert_eq!(st_t, StatusCode::OK);
    assert!(telem["series"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn writes_to_gpu_capabilities_are_rejected() {
    let app = app_with_gpu(HashMap::new());
    let (status, _) = request(
        &app,
        Method::POST,
        "/api/v1/commands",
        "owner",
        Some(serde_json::json!({
            "device": 1,
            "endpoint": 1,
            "capability": "x.host.gpu-3f9c0a17b2e4-utilization",
            "value": 10.0,
        })),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "expected 422 rejecting write to read-only GPU capability"
    );
}
