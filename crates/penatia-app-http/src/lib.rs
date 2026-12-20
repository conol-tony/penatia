//! The HTTP API: a first-party northbound application on the core contract
//! (DR-0010). It is not core code — it holds a handle to the core and calls
//! the same contract any other application would.
//!
//! * `GET /health` — liveness, unauthenticated.
//! * `GET /api/v1/devices`, `GET /api/v1/devices/{id}` — devices, endpoints
//!   and capability state the caller holds a `view` grant on.
//! * `POST /api/v1/commands` — ask a capability to hold a value. The core
//!   evaluates the grant and writes the audit record; only then is the command
//!   handed to the plugin. The call waits a bounded time for the outcome.
//! * `GET /api/v1/audit` — recent audit records for what the caller manages.
//!
//! Every `/api` route needs a bearer token. There is no TLS, no sessions, and
//! no SSE: keep the listener on loopback or behind something that adds them.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::routing::{get, post};
use axum::{Json, Router};
use penatia_core::Core;
use penatia_core::core::{Refusal, Ticket};
use penatia_core::events::Event;
use penatia_core::model::{
    CapabilityRef, DeviceId, Principal, Privilege, UnixMillis, Value, ValueType,
};
use penatia_core::registry::Device;
use serde::Deserialize;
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
        self.insert_sha256(Self::digest(token), principal);
    }

    /// For tokens loaded from storage, where only the hash exists.
    pub fn insert_sha256(&mut self, token_sha256: [u8; 32], principal: Principal) {
        self.0.insert(token_sha256, principal);
    }

    pub fn digest(token: &str) -> [u8; 32] {
        Sha256::digest(token.as_bytes()).into()
    }

    fn principal(&self, token: &str) -> Option<&Principal> {
        self.0.get(&Self::digest(token))
    }
}

/// Hands an audited command to whatever runs the plugin that owns the device.
/// The application never talks to a plugin itself.
pub type Dispatch = Arc<dyn Fn(Ticket) + Send + Sync>;

#[derive(Clone)]
pub struct App {
    pub core: Arc<Mutex<Core>>,
    pub tokens: Arc<Tokens>,
    /// `None`: nothing runs plugins, so commands are refused.
    pub dispatch: Option<Dispatch>,
}

pub fn router(app: App) -> Router {
    Router::new()
        .route("/health", get(health))
        .route("/api/v1/devices", get(devices))
        .route("/api/v1/devices/{id}", get(device))
        .route("/api/v1/commands", post(command))
        .route("/api/v1/audit", get(audit))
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

type Reply = (StatusCode, Json<Json_>);

fn error(status: StatusCode, message: impl std::fmt::Display) -> Reply {
    (status, Json(json!({ "error": message.to_string() })))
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

fn authenticate(app: &App, headers: &HeaderMap) -> Result<Principal, Reply> {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .and_then(|token| app.tokens.principal(token))
        .cloned()
        .ok_or_else(|| error(StatusCode::UNAUTHORIZED, "a bearer token is required"))
}

fn poisoned<T>(_: T) -> Reply {
    error(StatusCode::INTERNAL_SERVER_ERROR, "the core is unavailable")
}

/// One capability as the caller may see it, or `None` without a `view` grant.
fn capability_json(
    core: &Core,
    principal: &Principal,
    target: &CapabilityRef,
    now: UnixMillis,
) -> Option<Json_> {
    let state = core.read(principal, target, now).ok()?;
    let schema = &core.registry().capability(target)?.schema;
    Some(json!({
        "id": schema.id,
        "type": schema.value_type,
        "unit": schema.unit,
        "min": schema.min,
        "max": schema.max,
        "writable": schema.access.writable,
        "fidelity": schema.fidelity,
        "value": state.effective(),
        "reported": state.reported.as_ref().map(|r| &r.value),
        "reported_at": state.reported.as_ref().map(|r| r.at),
        "desired": state.desired.as_ref().map(|d| &d.value),
        "pending": state.desired.is_some(),
    }))
}

fn device_json(core: &Core, principal: &Principal, device: &Device, now: UnixMillis) -> Json_ {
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
                    capability_json(core, principal, &target, now)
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
        "plugin": device.plugin,
        "name": device.name,
        "vendor": device.vendor,
        "model": device.model,
        "lifecycle": device.lifecycle,
        "availability": core.availability(device.id),
        "endpoints": endpoints,
    })
}

async fn devices(State(app): State<App>, headers: HeaderMap) -> Result<Json<Json_>, Reply> {
    let principal = authenticate(&app, &headers)?;
    let core = app.core.lock().map_err(poisoned)?;
    let now = now();
    let devices: Vec<Json_> = core
        .visible_devices(&principal, now)
        .into_iter()
        .map(|device| device_json(&core, &principal, device, now))
        .collect();
    Ok(Json(json!({ "devices": devices })))
}

async fn device(
    State(app): State<App>,
    headers: HeaderMap,
    Path(id): Path<i64>,
) -> Result<Json<Json_>, Reply> {
    let principal = authenticate(&app, &headers)?;
    let core = app.core.lock().map_err(poisoned)?;
    let now = now();
    // A device the caller may not see does not exist, as far as they can tell.
    core.visible_devices(&principal, now)
        .into_iter()
        .find(|device| device.id == DeviceId(id))
        .map(|device| Json(device_json(&core, &principal, device, now)))
        .ok_or_else(|| error(StatusCode::NOT_FOUND, "no such device"))
}

#[derive(Deserialize)]
struct SetRequest {
    device: i64,
    endpoint: u16,
    /// `0x0201/0x0011` or `x.vendor.name`.
    capability: String,
    value: Json_,
    /// How long to wait for the outcome before answering `pending`.
    wait_ms: Option<u32>,
    /// How long the command may wait to be delivered.
    ttl_ms: Option<u32>,
}

const DEFAULT_WAIT_MS: u32 = 5_000;
const MAX_WAIT_MS: u32 = 30_000;
const DEFAULT_TTL_MS: u32 = 10_000;

async fn command(
    State(app): State<App>,
    headers: HeaderMap,
    Json(body): Json<SetRequest>,
) -> Reply {
    let principal = match authenticate(&app, &headers) {
        Ok(principal) => principal,
        Err(reply) => return reply,
    };
    // The audit record is written to storage inside the core call and the
    // outcome is awaited on a std channel: neither belongs on an async worker.
    tokio::task::spawn_blocking(move || set(&app, &principal, &body))
        .await
        .unwrap_or_else(poisoned)
}

fn set(app: &App, principal: &Principal, body: &SetRequest) -> Reply {
    let Ok(capability) = body.capability.parse() else {
        return error(
            StatusCode::BAD_REQUEST,
            "`capability` is not a capability id",
        );
    };
    let target = CapabilityRef {
        device: DeviceId(body.device),
        endpoint: body.endpoint,
        capability,
    };
    let Some(dispatch) = &app.dispatch else {
        return error(StatusCode::SERVICE_UNAVAILABLE, "no plugin runner");
    };

    let (ticket, finished) = {
        let Ok(mut core) = app.core.lock() else {
            return poisoned(());
        };
        // JSON has one number type; the capability's schema says which is meant.
        let wanted = core
            .registry()
            .capability(&target)
            .map(|found| found.schema.value_type);
        let value = match (&body.value, wanted) {
            (Json_::Null, _) => Value::Null,
            (Json_::Bool(flag), _) => Value::Bool(*flag),
            (Json_::String(text), _) => Value::Text(text.clone()),
            (Json_::Number(number), Some(ValueType::Float)) => match number.as_f64() {
                Some(float) => Value::Float(float),
                None => return error(StatusCode::BAD_REQUEST, "`value` is out of range"),
            },
            (Json_::Number(number), _) => match (number.as_i64(), number.as_f64()) {
                (Some(integer), _) => Value::Int(integer),
                (None, Some(float)) => Value::Float(float),
                (None, None) => return error(StatusCode::BAD_REQUEST, "`value` is out of range"),
            },
            (Json_::Array(_) | Json_::Object(_), _) => {
                return error(StatusCode::BAD_REQUEST, "`value` must be a scalar");
            }
        };
        let finished = core.bus_mut().subscribe(256);
        let ttl = body.ttl_ms.unwrap_or(DEFAULT_TTL_MS);
        match core.request_set(principal, &target, value, now(), ttl) {
            Ok(ticket) => (ticket, finished),
            Err(refusal) => {
                let status = match refusal {
                    Refusal::Denied => StatusCode::FORBIDDEN,
                    Refusal::NotWritable | Refusal::Invalid(_) => StatusCode::UNPROCESSABLE_ENTITY,
                    Refusal::NotAccepting(_) => StatusCode::CONFLICT,
                    Refusal::AuditUnavailable => StatusCode::SERVICE_UNAVAILABLE,
                    Refusal::Expired | Refusal::UnknownCommand => StatusCode::INTERNAL_SERVER_ERROR,
                };
                return error(status, refusal);
            }
        }
    };

    let id = ticket.command;
    dispatch(ticket);

    let wait = Duration::from_millis(u64::from(
        body.wait_ms.unwrap_or(DEFAULT_WAIT_MS).min(MAX_WAIT_MS),
    ));
    let deadline = Instant::now() + wait;
    let outcome = loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        match finished.recv_timeout(remaining) {
            Ok(Event::CommandFinished {
                command, failure, ..
            }) if command == id => break Some(failure),
            Ok(_) => {}
            Err(_) => break None,
        }
    };
    let state = app
        .core
        .lock()
        .ok()
        .and_then(|core| capability_json(&core, principal, &target, now()));
    let (status, name, failure) = match outcome {
        Some(None) => (StatusCode::OK, "succeeded", None),
        Some(Some(reason)) => (StatusCode::BAD_GATEWAY, "failed", Some(reason)),
        // Still in flight: the audit log will say how it ended.
        None => (StatusCode::ACCEPTED, "pending", None),
    };
    (
        status,
        Json(json!({ "command": id, "status": name, "failure": failure, "state": state })),
    )
}

#[derive(Deserialize)]
struct AuditQuery {
    limit: Option<usize>,
}

/// Newest first. A record is shown to a principal who holds `manage` on its
/// target. This reads the core's recent window; the full log is in storage.
async fn audit(
    State(app): State<App>,
    headers: HeaderMap,
    Query(query): Query<AuditQuery>,
) -> Result<Json<Json_>, Reply> {
    let principal = authenticate(&app, &headers)?;
    let core = app.core.lock().map_err(poisoned)?;
    let now = now();
    let records: Vec<&_> = core
        .audit()
        .records()
        .iter()
        .rev()
        .filter(|record| {
            core.grants()
                .allows(&principal, &record.entry.target, Privilege::Manage, now)
        })
        .take(query.limit.unwrap_or(50).min(500))
        .collect();
    Ok(Json(json!({ "audit": records })))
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
        let core = Arc::new(Mutex::new(core));
        // Stands in for the plugin runner: the device does what it is told.
        let plugin = core.clone();
        let dispatch: Dispatch = Arc::new(move |ticket| {
            let mut core = plugin.lock().unwrap();
            core.ingest("test", "ac", 1, &SETPOINT, ticket.value.clone(), 2)
                .unwrap();
            core.complete(ticket.command, None, 2).unwrap();
        });
        App {
            core,
            tokens: Arc::new(tokens),
            dispatch: Some(dispatch),
        }
    }

    async fn get(path: &str, token: Option<&str>) -> (StatusCode, Json_) {
        call(&app(), "GET", path, token, None).await
    }

    async fn call(
        app: &App,
        method: &str,
        path: &str,
        token: Option<&str>,
        body: Option<Json_>,
    ) -> (StatusCode, Json_) {
        let mut request = Request::builder().method(method).uri(path);
        if let Some(token) = token {
            request = request.header(header::AUTHORIZATION, format!("Bearer {token}"));
        }
        let body = match body {
            Some(json) => {
                request = request.header(header::CONTENT_TYPE, "application/json");
                Body::from(json.to_string())
            }
            None => Body::empty(),
        };
        let response = router(app.clone())
            .oneshot(request.body(body).unwrap())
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

    fn set_request(capability: &str, value: Json_) -> Option<Json_> {
        Some(json!({ "device": 1, "endpoint": 1, "capability": capability, "value": value }))
    }

    #[tokio::test]
    async fn a_set_is_audited_delivered_and_read_back() {
        let app = app();
        // `25` is JSON for a float capability too.
        let body = set_request("0x0201/0x0011", json!(25));
        let (status, reply) =
            call(&app, "POST", "/api/v1/commands", Some("owner-token"), body).await;
        assert_eq!(status, StatusCode::OK, "{reply}");
        assert_eq!(reply["status"], "succeeded");
        assert_eq!(reply["state"]["value"], 25.0);

        let (_, log) = call(&app, "GET", "/api/v1/audit", Some("owner-token"), None).await;
        let kinds: Vec<&str> = log["audit"]
            .as_array()
            .unwrap()
            .iter()
            .map(|record| record["kind"].as_str().unwrap())
            .collect();
        assert_eq!(kinds, ["action_succeeded", "action_requested"]);
        assert_eq!(log["audit"][0]["command"], reply["command"]);

        let (_, device) = call(&app, "GET", "/api/v1/devices/1", Some("owner-token"), None).await;
        assert_eq!(device["endpoints"][0]["capabilities"][0]["value"], 25.0);
    }

    #[tokio::test]
    async fn a_set_without_operate_is_denied_and_the_denial_is_audited() {
        let app = app();
        let body = set_request("0x0402/0x0000", json!(20.0));
        let (status, _) = call(&app, "POST", "/api/v1/commands", Some("agent-token"), body).await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        let (_, log) = call(&app, "GET", "/api/v1/audit", Some("owner-token"), None).await;
        assert_eq!(log["audit"][0]["kind"], "action_denied");
        // The agent holds no `manage` grant: it sees no audit records at all.
        let (status, log) = call(&app, "GET", "/api/v1/audit", Some("agent-token"), None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(log, json!({ "audit": [] }));
    }

    #[tokio::test]
    async fn a_set_the_capability_cannot_take_is_refused() {
        let app = app();
        // Read-only.
        let body = set_request("0x0402/0x0000", json!(20.0));
        let (status, _) = call(&app, "POST", "/api/v1/commands", Some("owner-token"), body).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        // Wrong type.
        let body = set_request("0x0201/0x0011", json!("warm"));
        let (status, _) = call(&app, "POST", "/api/v1/commands", Some("owner-token"), body).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        // Not a capability id.
        let body = set_request("thermostat", json!(20.0));
        let (status, _) = call(&app, "POST", "/api/v1/commands", Some("owner-token"), body).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn without_a_plugin_runner_commands_are_refused() {
        let app = App {
            dispatch: None,
            ..app()
        };
        let body = set_request("0x0201/0x0011", json!(25));
        let (status, _) = call(&app, "POST", "/api/v1/commands", Some("owner-token"), body).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    }

    #[tokio::test]
    async fn a_device_the_caller_cannot_see_is_not_found() {
        let app = app();
        let (status, _) = call(
            &app,
            "GET",
            "/api/v1/devices/1",
            Some("stranger-token"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = call(&app, "GET", "/api/v1/devices/9", Some("owner-token"), None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }
}
