//! The HTTP API: a first-party northbound application on the core contract
//! (DR-0010). It is not core code — it holds a handle to the core and calls
//! the same contract any other application would.
//!
//! The skeleton serves two routes:
//!
//! * `GET /health` — liveness, unauthenticated.
//! * `GET /api/v1/devices` — the devices, endpoints and capability state the
//!   caller holds a `view` grant on.
//!
//! There is no write route yet: a `set` needs the plugin actor loop to deliver
//! it, and that loop is not written. There is no TLS, no sessions, and no SSE.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, header};
use axum::routing::get;
use axum::{Json, Router};
use penatia_core::Core;
use penatia_core::model::{CapabilityRef, Principal, UnixMillis};
use serde_json::{Value as Json_, json};
use sha2::{Digest, Sha256};

/// Maps a bearer token to a principal. Tokens are compared by SHA-256, the way
/// they are stored: hashed at rest, never logged.
#[derive(Clone, Default)]
pub struct Tokens(HashMap<[u8; 32], Principal>);

impl Tokens {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert(&mut self, token: &str, principal: Principal) {
        self.0
            .insert(Sha256::digest(token.as_bytes()).into(), principal);
    }

    fn principal(&self, token: &str) -> Option<&Principal> {
        let digest: [u8; 32] = Sha256::digest(token.as_bytes()).into();
        self.0.get(&digest)
    }
}

#[derive(Clone)]
pub struct App {
    pub core: Arc<Mutex<Core>>,
    pub tokens: Arc<Tokens>,
}

pub fn router(app: App) -> Router {
    Router::new()
        .route("/health", get(health))
        .route("/api/v1/devices", get(devices))
        .with_state(app)
}

/// Serve until `shutdown` resolves.
pub async fn serve(
    listener: tokio::net::TcpListener,
    app: App,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> std::io::Result<()> {
    axum::serve(listener, router(app))
        .with_graceful_shutdown(shutdown)
        .await
}

async fn health() -> Json<Json_> {
    Json(json!({ "status": "ok" }))
}

fn now() -> UnixMillis {
    let since_epoch = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    i64::try_from(since_epoch.as_millis()).unwrap_or(i64::MAX)
}

fn authenticate<'a>(app: &'a App, headers: &HeaderMap) -> Option<&'a Principal> {
    let value = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    app.tokens.principal(value.strip_prefix("Bearer ")?)
}

async fn devices(State(app): State<App>, headers: HeaderMap) -> Result<Json<Json_>, StatusCode> {
    let principal = authenticate(&app, &headers).ok_or(StatusCode::UNAUTHORIZED)?;
    let core = app
        .core
        .lock()
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let now = now();

    let devices: Vec<Json_> = core
        .visible_devices(principal, now)
        .into_iter()
        .map(|device| {
            let endpoints: Vec<Json_> = device
                .endpoints
                .iter()
                .map(|endpoint| {
                    // Only the capabilities this principal may view.
                    let capabilities: Vec<Json_> = endpoint
                        .capabilities
                        .iter()
                        .filter_map(|capability| {
                            let target = CapabilityRef {
                                device: device.id,
                                endpoint: endpoint.number,
                                capability: capability.schema.id.clone(),
                            };
                            let state = core.read(principal, &target, now).ok()?;
                            Some(json!({
                                "id": capability.schema.id,
                                "unit": capability.schema.unit,
                                "writable": capability.schema.access.writable,
                                "fidelity": capability.schema.fidelity,
                                "value": state.effective(),
                                "reported_at": state.reported.as_ref().map(|r| r.at),
                                "pending": state.desired.is_some(),
                            }))
                        })
                        .collect();
                    json!({
                        "number": endpoint.number,
                        "device_type": endpoint.device_type,
                        "label": endpoint.label,
                        "capabilities": capabilities,
                    })
                })
                .collect();
            json!({
                "id": device.id,
                "name": device.name,
                "vendor": device.vendor,
                "model": device.model,
                "lifecycle": device.lifecycle,
                "endpoints": endpoints,
            })
        })
        .collect();
    Ok(Json(json!({ "devices": devices })))
}

#[cfg(test)]
mod tests {
    use axum::body::Body;
    use axum::http::Request;
    use http_body_util::BodyExt;
    use penatia_core::grants::Scope;
    use penatia_core::model::{
        Access, CapabilityId, CapabilitySchema, Fidelity, Privilege, Value, ValueType,
    };
    use penatia_core::registry::{DeviceSpec, EndpointSpec};
    use tower::ServiceExt;

    use super::*;

    const SETPOINT: CapabilityId = CapabilityId::matter(0x0201, 0x0011);
    const TEMPERATURE: CapabilityId = CapabilityId::matter(0x0402, 0x0000);

    fn schema(id: CapabilityId, access: Access, fidelity: Fidelity) -> CapabilitySchema {
        CapabilitySchema {
            id,
            value_type: ValueType::Float,
            access,
            unit: Some("°C".into()),
            min: None,
            max: None,
            fidelity,
        }
    }

    /// One air conditioner; an owner who sees everything and an agent who may
    /// only view the room temperature.
    fn app() -> App {
        let mut core = Core::in_memory();
        let device = core
            .declare(DeviceSpec {
                plugin: "test".into(),
                key: "ac".into(),
                name: "Living room AC".into(),
                vendor: None,
                model: None,
                endpoints: vec![EndpointSpec {
                    number: 1,
                    device_type: None,
                    label: "ac".into(),
                    capabilities: vec![
                        schema(SETPOINT, Access::READ_WRITE, Fidelity::Assumed),
                        schema(TEMPERATURE, Access::READ, Fidelity::Reported),
                    ],
                }],
            })
            .unwrap();
        core.adopt(device).unwrap();
        core.ingest("test", "ac", 1, &SETPOINT, Value::Float(24.5), 1)
            .unwrap();
        core.ingest("test", "ac", 1, &TEMPERATURE, Value::Float(26.0), 1)
            .unwrap();
        core.grants_mut()
            .grant(Principal::User(1), Scope::All, Privilege::Admin, None);
        core.grants_mut().grant(
            Principal::Agent(1),
            Scope::CapabilityType(TEMPERATURE),
            Privilege::View,
            None,
        );

        let mut tokens = Tokens::new();
        tokens.insert("owner-token", Principal::User(1));
        tokens.insert("agent-token", Principal::Agent(1));
        tokens.insert("stranger-token", Principal::Agent(2));
        App {
            core: Arc::new(Mutex::new(core)),
            tokens: Arc::new(tokens),
        }
    }

    async fn get(path: &str, token: Option<&str>) -> (StatusCode, Json_) {
        let mut request = Request::builder().uri(path);
        if let Some(token) = token {
            request = request.header(header::AUTHORIZATION, format!("Bearer {token}"));
        }
        let response = router(app())
            .oneshot(request.body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Json_::Null),
        )
    }

    #[tokio::test]
    async fn health_needs_no_token() {
        let (status, body) = get("/health", None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, json!({ "status": "ok" }));
    }

    #[tokio::test]
    async fn the_api_needs_a_known_token() {
        assert_eq!(
            get("/api/v1/devices", None).await.0,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            get("/api/v1/devices", Some("wrong")).await.0,
            StatusCode::UNAUTHORIZED
        );
    }

    #[tokio::test]
    async fn the_owner_sees_state_with_its_fidelity() {
        let (status, body) = get("/api/v1/devices", Some("owner-token")).await;
        assert_eq!(status, StatusCode::OK);
        let capabilities = &body["devices"][0]["endpoints"][0]["capabilities"];
        assert_eq!(capabilities[0]["id"], "0x0201/0x0011");
        assert_eq!(capabilities[0]["value"], 24.5);
        assert_eq!(capabilities[0]["fidelity"], "assumed");
        assert_eq!(capabilities[1]["fidelity"], "reported");
    }

    #[tokio::test]
    async fn an_agent_sees_only_what_it_was_granted() {
        let (_, body) = get("/api/v1/devices", Some("agent-token")).await;
        let capabilities = body["devices"][0]["endpoints"][0]["capabilities"]
            .as_array()
            .unwrap();
        assert_eq!(capabilities.len(), 1);
        assert_eq!(capabilities[0]["id"], "0x0402/0x0000");

        let (status, body) = get("/api/v1/devices", Some("stranger-token")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, json!({ "devices": [] }));
    }
}
