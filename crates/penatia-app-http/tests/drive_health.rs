//! HTTP API tests for per-drive SMART health capabilities (Penatia #12).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use http_body_util::BodyExt;
use penatia_app_http::{App, History, HistoryBucket, HistoryQuery, Tokens, router};
use penatia_core::Core;
use penatia_core::grants::Scope;
use penatia_core::model::{
    Access, CapabilityId, CapabilitySchema, Fidelity, Principal, Privilege, SeriesId, ValueType,
};
use penatia_core::registry::{DeviceSpec, EndpointSpec};
use serde_json::Value as Json;
use tower::ServiceExt;

const DRIVE_ID: &str = "76d4f8102b90";

fn ro_nullable() -> Access {
    Access {
        readable: true,
        writable: false,
        reportable: true,
        nullable: true,
    }
}

fn drive_app(buckets_by_series: HashMap<SeriesId, Vec<HistoryBucket>>) -> App {
    let mut core = Core::in_memory();
    let ep4_caps = vec![
        CapabilitySchema {
            id: CapabilityId::extension("x.host.drive-scan").unwrap(),
            value_type: ValueType::Text,
            access: ro_nullable(),
            unit: None,
            min: None,
            max: None,
            fidelity: Fidelity::Reported,
        },
        CapabilitySchema {
            id: CapabilityId::extension(&format!("x.host.drive-{DRIVE_ID}-info")).unwrap(),
            value_type: ValueType::Text,
            access: ro_nullable(),
            unit: None,
            min: None,
            max: None,
            fidelity: Fidelity::Reported,
        },
        CapabilitySchema {
            id: CapabilityId::extension(&format!("x.host.drive-{DRIVE_ID}-health")).unwrap(),
            value_type: ValueType::Bool,
            access: ro_nullable(),
            unit: None,
            min: None,
            max: None,
            fidelity: Fidelity::Reported,
        },
        CapabilitySchema {
            id: CapabilityId::extension(&format!("x.host.drive-{DRIVE_ID}-temperature")).unwrap(),
            value_type: ValueType::Float,
            access: ro_nullable(),
            unit: Some("°C".into()),
            min: Some(-40.0),
            max: Some(150.0),
            fidelity: Fidelity::Reported,
        },
    ];
    let device = core
        .declare(DeviceSpec {
            plugin: "dev.conol.host@test".into(),
            key: "host".into(),
            name: "Computer".into(),
            vendor: None,
            model: Some("Penatia Agent".into()),
            endpoints: vec![
                EndpointSpec {
                    number: 1,
                    device_type: None,
                    label: "Processor".into(),
                    capabilities: vec![CapabilitySchema {
                        id: CapabilityId::extension("x.host.cpu-percent").unwrap(),
                        value_type: ValueType::Float,
                        access: Access::READ,
                        unit: Some("%".into()),
                        min: Some(0.0),
                        max: Some(100.0),
                        fidelity: Fidelity::Reported,
                    }],
                },
                EndpointSpec {
                    number: 4,
                    device_type: None,
                    label: "Root volume · /".into(),
                    capabilities: ep4_caps,
                },
            ],
        })
        .unwrap();
    core.adopt(device).unwrap();
    core.grants_mut()
        .grant(Principal::User(1), Scope::All, Privilege::Admin, None);
    // Restricted agent only sees endpoint 1 (Processor), not endpoint 4 (drives).
    core.grants_mut().grant(
        Principal::Agent(1),
        Scope::Endpoint(device, 1),
        Privilege::View,
        None,
    );

    let mut tokens = Tokens::new();
    tokens.insert("owner", Principal::User(1));
    tokens.insert("ep1-only", Principal::Agent(1));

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
        catalog: Arc::default(),
        dispatch: Some(Arc::new(|ticket| {
            panic!("dispatch must never be called for read-only drive capability: {ticket:?}");
        })),
        history: Some(history),
        locations: None,
        updates: None,
        web: None,
    }
}

async fn req_json(
    app: &App,
    method: Method,
    path: &str,
    token: &str,
    body: Option<String>,
) -> (StatusCode, Json) {
    let mut builder = Request::builder()
        .method(method)
        .uri(path)
        .header(header::AUTHORIZATION, format!("Bearer {token}"));
    if body.is_some() {
        builder = builder.header(header::CONTENT_TYPE, "application/json");
    }
    let req = builder
        .body(body.map(Body::from).unwrap_or_else(Body::empty))
        .unwrap();
    let resp = router(app.clone()).oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&bytes).unwrap_or(Json::Null))
}

#[tokio::test]
async fn device_detail_lists_drive_capabilities_read_only() {
    let app = drive_app(HashMap::new());
    let (status, body) = req_json(&app, Method::GET, "/api/v1/devices/1", "owner", None).await;
    assert_eq!(status, StatusCode::OK);
    let ep4 = body["endpoints"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["number"] == 4)
        .unwrap();
    let caps = ep4["capabilities"].as_array().unwrap();
    assert_eq!(caps.len(), 4);
    for c in caps {
        assert_eq!(c["writable"], false);
        assert_eq!(c["can_set"], false);
        assert_eq!(c["nullable"], true);
    }
}

#[tokio::test]
async fn drive_temperature_history_matches_in_compact_and_object_formats() {
    // Series IDs: 1 = ep1 cpu, 2 = drive-scan, 3 = info, 4 = health, 5 = temperature.
    let mut map = HashMap::new();
    map.insert(
        SeriesId(5),
        vec![
            HistoryBucket {
                index: 1,
                samples: 2,
                avg: 42.5,
                min: 42.0,
                max: 43.0,
            },
            HistoryBucket {
                index: 4,
                samples: 1,
                avg: 44.0,
                min: 44.0,
                max: 44.0,
            },
        ],
    );
    let app = drive_app(map);
    let cap = format!("x.host.drive-{DRIVE_ID}-temperature");
    let base =
        format!("/api/v1/devices/1/telemetry?capabilities={cap}&from=1000000&to=1060000&buckets=6");
    let (st_obj, obj) = req_json(&app, Method::GET, &base, "owner", None).await;
    let (st_cmp, cmp) = req_json(
        &app,
        Method::GET,
        &format!("{base}&format=compact-v1"),
        "owner",
        None,
    )
    .await;
    assert_eq!(st_obj, StatusCode::OK);
    assert_eq!(st_cmp, StatusCode::OK);
    assert_eq!(cmp["format"], "compact-v1");
    let obj_pts = obj["series"][0]["points"].as_array().unwrap();
    let cmp_pts = cmp["series"][0]["points"].as_array().unwrap();
    assert_eq!(obj_pts.len(), 2);
    assert_eq!(cmp_pts.len(), 2);
    assert_eq!(cmp_pts[0][0], 1);
    assert_eq!(cmp_pts[0][1], obj_pts[0]["v"]);
    assert_eq!(cmp_pts[1][0], 4);
    assert_eq!(cmp_pts[1][1], obj_pts[1]["v"]);
}

#[tokio::test]
async fn ungranted_drive_capabilities_are_hidden() {
    let mut map = HashMap::new();
    map.insert(
        SeriesId(5),
        vec![HistoryBucket {
            index: 0,
            samples: 1,
            avg: 41.0,
            min: 41.0,
            max: 41.0,
        }],
    );
    let app = drive_app(map);
    let (st, detail) = req_json(&app, Method::GET, "/api/v1/devices/1", "ep1-only", None).await;
    assert_eq!(st, StatusCode::OK);
    let endpoints = detail["endpoints"].as_array().unwrap();
    let visible_ids: Vec<&str> = endpoints
        .iter()
        .flat_map(|e| e["capabilities"].as_array().unwrap())
        .filter_map(|c| c["id"].as_str())
        .collect();
    assert!(
        visible_ids
            .iter()
            .all(|id| !id.starts_with("x.host.drive-")),
        "ungranted drive capabilities leaked: {visible_ids:?}"
    );

    let cap = format!("x.host.drive-{DRIVE_ID}-temperature");
    let (st_t, telem) = req_json(
        &app,
        Method::GET,
        &format!("/api/v1/devices/1/telemetry?capabilities={cap}&from=0&to=60000&buckets=6"),
        "ep1-only",
        None,
    )
    .await;
    assert_eq!(st_t, StatusCode::OK);
    assert!(telem["series"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn writes_to_drive_capabilities_are_rejected() {
    let app = drive_app(HashMap::new());
    let payload = serde_json::json!({
        "device": 1,
        "endpoint": 4,
        "capability": format!("x.host.drive-{DRIVE_ID}-temperature"),
        "value": 30.0
    });
    let (status, body) = req_json(
        &app,
        Method::POST,
        "/api/v1/commands",
        "owner",
        Some(payload.to_string()),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "expected 422 rejecting write to read-only drive capability, got {status}: {body}"
    );
    let err_msg = body["error"].as_str().unwrap_or("").to_ascii_lowercase();
    assert!(
        err_msg.contains("read-only") || err_msg.contains("not writable"),
        "expected read-only refusal message, got {body}"
    );
}
