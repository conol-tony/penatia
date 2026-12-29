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
//! * `GET /api/v1/devices/{id}/telemetry` — history, downsampled into time
//!   buckets (see [`telemetry`]).
//! * everything else — the web UI's static files, when a directory is
//!   configured, with `index.html` for client-side routes.
//!
//! Every `/api` route needs a bearer token. The static files carry none: the
//! browser asks the person for it. There is no TLS, no sessions, and
//! no SSE: keep the listener on loopback or behind something that adds them.

use std::collections::HashMap;
use std::path::{Component, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, Method, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use penatia_core::Core;
use penatia_core::core::{Refusal, Ticket};
use penatia_core::events::Event;
use penatia_core::model::{
    CapabilityId, CapabilityInfo, CapabilityRef, DeviceId, Principal, Privilege, SeriesId,
    UnixMillis, Value, ValueType,
};
use penatia_core::registry::Device;
use serde::Deserialize;
use serde_json::{Value as Json_, json};
use sha2::{Digest, Sha256};

pub mod agent_updates;
pub mod insights;
pub mod locations;

pub use crate::agent_updates::{
    AgentUpdatesService, ComputerUpdateDto, ReleaseDto, ReleasesView, UpdateEventDto,
    UpdateServiceError, supported_targets,
};
pub use crate::locations::{
    DENIAL_LOG_TIMEOUT, LOCATIONS_TIMEOUT, LocationAuditEvent, LocationAuditPage,
    LocationAuditQuery, LocationAuditRef, LocationAuditSnapshot, LocationAuditTarget,
    LocationDenialOp, LocationMutation, LocationServiceError, LocationSnapshot, LocationsService,
    MeasurementStats, MovedDevice, PlaceBucketDevice, PlaceBucketPoint, PlaceBucketsQuery,
    PlaceBucketsResult, PlaceFilter, PlaceManyMutation, PlaceOccupancy, PlacePointsQuery,
    PlacePointsResult, PlaceTelemetrySeries, PlacementCaller, PlacementSpan, PlacementSpanKind,
    PlacementsQuery, PlacementsResult, PlacementsTarget, PointMoment, PointMomentDevice,
    PointReading, PointReadingReason, RatioSpec, TelemetrySeriesKind, UnknownBounds, VisitBounds,
};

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

/// What to read from telemetry storage: `[from, to)` split into `buckets`
/// equal spans.
#[derive(Clone, Debug, PartialEq)]
pub struct HistoryQuery {
    pub device: DeviceId,
    pub series: Vec<SeriesId>,
    pub from: UnixMillis,
    pub to: UnixMillis,
    pub buckets: u32,
}

/// The readings of one series that fell in one bucket.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HistoryBucket {
    /// 0-based position in the range.
    pub index: u32,
    pub samples: i64,
    pub avg: f64,
    pub min: f64,
    pub max: f64,
}

pub type HistoryResult = Result<Vec<(SeriesId, Vec<HistoryBucket>)>, String>;

/// Reads history from wherever telemetry is stored. The application decides
/// who may read which series; this only fetches.
pub type History =
    Arc<dyn Fn(HistoryQuery) -> Pin<Box<dyn Future<Output = HistoryResult> + Send>> + Send + Sync>;

#[derive(Clone)]
pub struct App {
    pub core: Arc<Mutex<Core>>,
    pub tokens: Arc<Tokens>,
    pub provision: Option<Provision>,
    /// Plugin instance → canonical capability id → optional vocabulary.
    pub catalog: Arc<HashMap<String, HashMap<String, CapabilityInfo>>>,
    /// `None`: nothing runs plugins, so commands are refused.
    pub dispatch: Option<Dispatch>,
    /// `None`: no telemetry storage, so there is no history.
    pub history: Option<History>,
    /// `None`: no locations storage configured.
    pub locations: Option<Arc<dyn LocationsService>>,
    /// `None`: agent updates are disabled on this gateway.
    pub updates: Option<Arc<dyn AgentUpdatesService>>,
    /// The built web UI (`index.html` and its assets). `None`: API only.
    pub web: Option<PathBuf>,
}

pub fn router(app: App) -> Router {
    Router::new()
        .route("/health", get(health))
        .route("/api/v1/provisioning", get(discovery).post(adopt))
        .route("/api/v1/provisioning/{id}", axum::routing::delete(remove))
        .route("/api/v1/devices", get(devices))
        .route("/api/v1/devices/{id}", get(device))
        .route("/api/v1/devices/{id}/telemetry", get(telemetry))
        .route(
            "/api/v1/devices/{id}/measurements",
            get(locations::get_device_measurements),
        )
        .route(
            "/api/v1/locations",
            get(locations::get_locations).post(locations::post_locations),
        )
        .route(
            "/api/v1/locations/audit",
            get(locations::get_locations_audit),
        )
        .route(
            "/api/v1/locations/placements",
            get(locations::get_placements),
        )
        .route(
            "/api/v1/locations/telemetry",
            get(locations::get_place_telemetry),
        )
        .route(
            "/api/v1/agent-releases",
            get(agent_updates::get_releases).post(agent_updates::post_release),
        )
        .route(
            "/api/v1/agent-releases/{id}",
            axum::routing::patch(agent_updates::patch_release)
                .delete(agent_updates::delete_release),
        )
        .route("/api/v1/agent-updates", get(agent_updates::get_fleet))
        .route("/api/v1/agent-updates/audit", get(agent_updates::get_audit))
        .route(
            "/api/v1/agent-updates/{enrollment}",
            axum::routing::put(agent_updates::put_policy),
        )
        .route("/api/v1/commands", post(command))
        .route("/api/v1/audit", get(audit))
        .fallback(web)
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

/// Serve an already assembled router until `shutdown` resolves.
pub async fn serve_router(
    listener: tokio::net::TcpListener,
    router: Router,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> std::io::Result<()> {
    axum::serve(listener, router)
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

pub(crate) fn now() -> UnixMillis {
    let since_epoch = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    i64::try_from(since_epoch.as_millis()).unwrap_or(i64::MAX)
}

pub(crate) fn authenticate_principal(app: &App, headers: &HeaderMap) -> Option<Principal> {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .and_then(|token| app.tokens.principal(token))
        .cloned()
}

fn authenticate(app: &App, headers: &HeaderMap) -> Result<Principal, Reply> {
    authenticate_principal(app, headers)
        .ok_or_else(|| error(StatusCode::UNAUTHORIZED, "a bearer token is required"))
}

/// Shared predicate for owner-level global administration (provisioning and locations).
pub(crate) fn is_global_user_admin(core: &Core, principal: &Principal, now: UnixMillis) -> bool {
    matches!(principal, Principal::User(_))
        && core.grants().of(principal).any(|g| {
            g.privilege == Privilege::Admin
                && g.scope == penatia_core::grants::Scope::All
                && g.expires_at.is_none_or(|t| now < t)
        })
}

fn poisoned<T>(_: T) -> Reply {
    error(StatusCode::INTERNAL_SERVER_ERROR, "the core is unavailable")
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Adoption {
    pub id: String,
    #[serde(default)]
    pub name: String,
    pub kind: String,
}
pub enum Enrollment {
    List,
    Adopt(Adoption),
    Remove { id: String, actor: Principal },
}
pub type ProvisionResult = Result<Json_, &'static str>;
pub type Provision =
    Arc<dyn Fn(Enrollment) -> Pin<Box<dyn Future<Output = ProvisionResult> + Send>> + Send + Sync>;

async fn provision(
    app: App,
    headers: HeaderMap,
    build: impl FnOnce(Principal) -> Enrollment,
) -> Result<Json<Json_>, Reply> {
    let principal = authenticate(&app, &headers)?;
    let allowed = {
        let core = app.core.lock().map_err(poisoned)?;
        is_global_user_admin(&core, &principal, now())
    };
    if !allowed {
        return Err(error(StatusCode::FORBIDDEN, "owner access required"));
    }
    let handler = app
        .provision
        .ok_or_else(|| error(StatusCode::NOT_FOUND, "provisioning disabled"))?;
    handler(build(principal))
        .await
        .map(Json)
        .map_err(|why| error(StatusCode::CONFLICT, why))
}
async fn discovery(State(app): State<App>, headers: HeaderMap) -> Result<Json<Json_>, Reply> {
    provision(app, headers, |_| Enrollment::List).await
}
async fn adopt(
    State(app): State<App>,
    headers: HeaderMap,
    Json(body): Json<Adoption>,
) -> Result<Json<Json_>, Reply> {
    provision(app, headers, |_| Enrollment::Adopt(body)).await
}
async fn remove(
    State(app): State<App>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<Json_>, Reply> {
    provision(app, headers, |actor| Enrollment::Remove { id, actor }).await
}

/// One capability as the caller may see it, or `None` without a `view` grant.
fn capability_json(
    app: &App,
    core: &Core,
    principal: &Principal,
    target: &CapabilityRef,
    now: UnixMillis,
) -> Option<Json_> {
    let state = core.read(principal, target, now).ok()?;
    let schema = &core.registry().capability(target)?.schema;
    let plugin = &core.registry().device(target.device)?.plugin;
    let info = app
        .catalog
        .get(plugin)
        .or_else(|| {
            plugin
                .split_once('@')
                .and_then(|(base, _)| app.catalog.get(base))
        })
        .and_then(|entries| entries.get(&schema.id.to_string()));
    Some(json!({
        "id": schema.id,
        "type": schema.value_type,
        "unit": schema.unit,
        "min": schema.min,
        "max": schema.max,
        "writable": schema.access.writable,
        "nullable": schema.access.nullable,
        "can_set": schema.access.writable && core.grants().allows(principal, target, Privilege::Operate, now),
        "label": info.map(|entry| &entry.label),
        "choices": info.map(|entry| entry.choices.as_slice()).unwrap_or_default(),
        "fidelity": schema.fidelity,
        "value": state.effective(),
        "reported": state.reported.as_ref().map(|r| &r.value),
        "reported_at": state.reported.as_ref().map(|r| r.at),
        "desired": state.desired.as_ref().map(|d| &d.value),
        "pending": state.desired.is_some(),
    }))
}

fn device_json(
    app: &App,
    core: &Core,
    principal: &Principal,
    device: &Device,
    now: UnixMillis,
) -> Json_ {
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
                    capability_json(app, core, principal, &target, now)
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
        .map(|device| device_json(&app, &core, &principal, device, now))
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
        .map(|device| Json(device_json(&app, &core, &principal, device, now)))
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
        .and_then(|core| capability_json(app, &core, principal, &target, now()));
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
    device: Option<i64>,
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
            query
                .device
                .is_none_or(|id| record.entry.target.device == DeviceId(id))
        })
        .filter(|record| {
            core.grants()
                .allows(&principal, &record.entry.target, Privilege::Manage, now)
        })
        .take(query.limit.unwrap_or(50).min(500))
        .collect();
    Ok(Json(json!({ "audit": records })))
}

// ---- telemetry -------------------------------------------------------------

const DEFAULT_SPAN_MS: i64 = 60 * 60 * 1000;
const MAX_SPAN_MS: i64 = 31 * 24 * 60 * 60 * 1000;
const DEFAULT_BUCKETS: u32 = 120;
const MAX_BUCKETS: u32 = 500;
/// No bucket is shorter than this: finer than the devices report.
const MIN_BUCKET_MS: i64 = 1_000;

/// The time range of a telemetry query, and how it is cut up.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Window {
    from: UnixMillis,
    to: UnixMillis,
    buckets: u32,
}

impl Window {
    /// `to` defaults to now, `from` to an hour before `to`, `buckets` to 120.
    /// `buckets` is capped at 500 and so that no bucket is under a second.
    fn plan(
        from: Option<UnixMillis>,
        to: Option<UnixMillis>,
        buckets: Option<u32>,
        now: UnixMillis,
    ) -> Result<Self, &'static str> {
        let to = to.unwrap_or(now);
        let from = from.unwrap_or(to.saturating_sub(DEFAULT_SPAN_MS));
        let span = to.saturating_sub(from);
        if span <= 0 {
            return Err("`from` must be before `to`");
        }
        if span > MAX_SPAN_MS {
            return Err("the range is longer than 31 days");
        }
        let finest = u32::try_from((span / MIN_BUCKET_MS).max(1)).unwrap_or(MAX_BUCKETS);
        let buckets = buckets
            .unwrap_or(DEFAULT_BUCKETS)
            .clamp(1, MAX_BUCKETS)
            .min(finest);
        Ok(Self { from, to, buckets })
    }

    #[allow(clippy::cast_precision_loss)]
    fn bucket_ms(&self) -> f64 {
        (self.to - self.from) as f64 / f64::from(self.buckets)
    }

    /// The middle of bucket `index`: where its point is drawn.
    #[allow(clippy::cast_possible_truncation)]
    fn midpoint(&self, index: u32) -> UnixMillis {
        self.from + ((f64::from(index) + 0.5) * self.bucket_ms()).round() as i64
    }
}

/// A point in time as RFC 3339 (`2026-12-20T10:00:00Z`) or Unix milliseconds.
fn parse_time(text: &str) -> Option<UnixMillis> {
    if let Ok(millis) = text.parse::<i64>() {
        return Some(millis);
    }
    let parsed =
        time::OffsetDateTime::parse(text, &time::format_description::well_known::Rfc3339).ok()?;
    i64::try_from(parsed.unix_timestamp_nanos() / 1_000_000).ok()
}

#[derive(Deserialize)]
struct TelemetryQuery {
    /// Comma-separated capability ids. Default: every capability the caller
    /// may view on the device.
    capabilities: Option<String>,
    from: Option<String>,
    to: Option<String>,
    buckets: Option<u32>,
    /// Optional wire encoding (`compact-v1`). Absent keeps legacy object points.
    format: Option<String>,
}

/// `GET /api/v1/devices/{id}/telemetry?capabilities=…&from=…&to=…&buckets=…`
///
/// History for one device, downsampled on the server: `[from, to)` is split
/// into `buckets` equal spans (default 120, at most 500) and each series gets
/// at most one point per span — the average of the readings in it, with their
/// minimum, maximum and count. A span with no reading has no point, so a gap
/// in the data is a gap in the points. `from` / `to` are RFC 3339 or Unix
/// milliseconds; the default is the last hour.
///
/// ```json
/// { "device": 1, "from": 1797760000000, "to": 1797763600000, "bucket_ms": 30000,
///   "series": [ { "endpoint": 2, "capability": "0x0402/0x0000", "unit": "°C",
///                 "fidelity": "reported",
///                 "points": [ { "t": 1797760015000, "v": 28.5, "min": 28.4, "max": 28.6, "n": 3 } ] } ] }
/// ```
///
/// Only capabilities the caller holds `view` on are returned; the rest are
/// left out without saying so.
async fn telemetry(
    State(app): State<App>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    Query(query): Query<TelemetryQuery>,
) -> Result<Json<Json_>, Reply> {
    let principal = authenticate(&app, &headers)?;
    let bad = |message: &str| error(StatusCode::BAD_REQUEST, message);
    let time = |text: &Option<String>, name: &str| match text {
        None => Ok(None),
        Some(text) => parse_time(text)
            .map(Some)
            .ok_or_else(|| bad(&format!("`{name}` is not RFC 3339 or Unix milliseconds"))),
    };
    let compact = match query.format.as_deref() {
        None => false,
        Some("compact-v1") => true,
        Some(_) => return Err(bad("`format` must be `compact-v1` when specified")),
    };
    let now = now();
    let window = Window::plan(
        time(&query.from, "from")?,
        time(&query.to, "to")?,
        query.buckets,
        now,
    )
    .map_err(bad)?;
    let wanted: Option<Vec<CapabilityId>> = match &query.capabilities {
        None => None,
        Some(list) => Some(
            list.split(',')
                .map(|id| id.trim().parse())
                .collect::<Result<_, _>>()
                .map_err(|_| bad("`capabilities` holds something that is not a capability id"))?,
        ),
    };

    // Resolve what the caller may read, then let go of the core.
    let series: Vec<(SeriesId, Json_)> = {
        let core = app.core.lock().map_err(poisoned)?;
        let device = core
            .visible_devices(&principal, now)
            .into_iter()
            .find(|device| device.id == DeviceId(id))
            .ok_or_else(|| error(StatusCode::NOT_FOUND, "no such device"))?;
        let mut series = Vec::new();
        for endpoint in &device.endpoints {
            for capability in &endpoint.capabilities {
                let schema = &capability.schema;
                if wanted.as_ref().is_some_and(|ids| !ids.contains(&schema.id)) {
                    continue;
                }
                let target = CapabilityRef {
                    device: device.id,
                    endpoint: endpoint.number,
                    capability: schema.id.clone(),
                };
                if core.read(&principal, &target, now).is_err() {
                    continue;
                }
                series.push((
                    capability.series,
                    json!({
                        "endpoint": endpoint.number,
                        "capability": schema.id,
                        "unit": schema.unit,
                        "fidelity": schema.fidelity,
                    }),
                ));
            }
        }
        series
    };

    let history = app
        .history
        .as_ref()
        .ok_or_else(|| error(StatusCode::SERVICE_UNAVAILABLE, "no telemetry storage"))?;
    let mut read = history(HistoryQuery {
        device: DeviceId(id),
        series: series.iter().map(|(id, _)| *id).collect(),
        from: window.from,
        to: window.to,
        buckets: window.buckets,
    })
    .await
    .map_err(|_| {
        error(
            StatusCode::SERVICE_UNAVAILABLE,
            "telemetry storage is unavailable",
        )
    })?;

    let series: Vec<Json_> = series
        .into_iter()
        .map(|(id, mut description)| {
            let buckets = read
                .iter()
                .position(|(found, _)| *found == id)
                .map(|at| read.swap_remove(at).1)
                .unwrap_or_default();
            let points: Vec<Json_> = buckets
                .iter()
                .map(|bucket| {
                    if compact {
                        json!([
                            bucket.index,
                            bucket.avg,
                            bucket.min,
                            bucket.max,
                            bucket.samples,
                        ])
                    } else {
                        json!({
                            "t": window.midpoint(bucket.index),
                            "v": bucket.avg,
                            "min": bucket.min,
                            "max": bucket.max,
                            "n": bucket.samples,
                        })
                    }
                })
                .collect();
            description["points"] = Json_::Array(points);
            description
        })
        .collect();
    if compact {
        Ok(Json(json!({
            "format": "compact-v1",
            "device": id,
            "from": window.from,
            "to": window.to,
            "bucket_ms": window.bucket_ms(),
            "series": series,
        })))
    } else {
        Ok(Json(json!({
            "device": id,
            "from": window.from,
            "to": window.to,
            "bucket_ms": window.bucket_ms(),
            "series": series,
        })))
    }
}

// ---- the web UI ------------------------------------------------------------

/// What the page may load: itself. No inline script, no other origin.
const CONTENT_SECURITY_POLICY: &str = "default-src 'self'; style-src 'self' 'unsafe-inline'; \
     img-src 'self' data:; base-uri 'none'; form-action 'none'; frame-ancestors 'none'";

fn content_type(path: &std::path::Path) -> &'static str {
    match path.extension().and_then(|extension| extension.to_str()) {
        Some("html") => "text/html; charset=utf-8",
        Some("js") => "text/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("svg") => "image/svg+xml",
        Some("json" | "map" | "webmanifest") => "application/json",
        Some("png") => "image/png",
        Some("ico") => "image/x-icon",
        Some("woff2") => "font/woff2",
        Some("txt") => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

/// Everything that is not an API route: a file from the web UI's directory,
/// or `index.html` for a path the client-side router owns.
async fn web(State(app): State<App>, method: Method, uri: Uri) -> Response {
    let not_found = || error(StatusCode::NOT_FOUND, "not found").into_response();
    let path = uri.path();
    if path == "/api" || path.starts_with("/api/") {
        return not_found();
    }
    let Some(root) = &app.web else {
        return not_found();
    };
    if method != Method::GET && method != Method::HEAD {
        return error(StatusCode::METHOD_NOT_ALLOWED, "method not allowed").into_response();
    }
    // Only plain names below the root: no `..`, no encoded anything, no
    // dotfiles. The build's file names never need more.
    let relative = std::path::Path::new(path.trim_start_matches('/'));
    let plain = !path.contains(['%', '\\'])
        && relative.components().all(|part| {
            matches!(part, Component::Normal(name) if !name.to_string_lossy().starts_with('.'))
        });
    if !plain {
        return not_found();
    }

    let mut file = root.join(relative);
    let is_file = tokio::fs::metadata(&file)
        .await
        .is_ok_and(|found| found.is_file());
    if !is_file {
        // A missing asset is missing; anything else is a page of the app.
        if relative.extension().is_some() {
            return not_found();
        }
        file = root.join("index.html");
    }
    let Ok(bytes) = tokio::fs::read(&file).await else {
        return not_found();
    };
    let is_page = file
        .extension()
        .is_some_and(|extension| extension == "html");
    // Built assets have their hash in the name; the page must be re-checked.
    let cache = if relative.starts_with("assets") && !is_page {
        "public, max-age=31536000, immutable"
    } else {
        "no-cache"
    };
    let mut response = (
        [
            (header::CONTENT_TYPE, content_type(&file)),
            (header::CACHE_CONTROL, cache),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            (header::REFERRER_POLICY, "no-referrer"),
        ],
        bytes,
    )
        .into_response();
    if is_page {
        response.headers_mut().insert(
            header::CONTENT_SECURITY_POLICY,
            header::HeaderValue::from_static(CONTENT_SECURITY_POLICY),
        );
    }
    response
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
            provision: None,
            catalog: Arc::new(HashMap::from([(
                "test".into(),
                HashMap::from([(
                    SETPOINT.to_string(),
                    CapabilityInfo {
                        label: "Target".into(),
                        choices: vec![],
                    },
                )]),
            )])),
            dispatch: Some(dispatch),
            history: None,
            locations: None,
            updates: None,
            web: None,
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
    async fn provisioning_requires_a_global_user_admin() {
        let mut app = app();
        app.provision = Some(Arc::new(|_| Box::pin(async { Ok(json!({})) })));
        for (token, status) in [
            (None, 401),
            (Some("agent-token"), 403),
            (Some("owner-token"), 200),
        ] {
            for (method, path) in [
                ("GET", "/api/v1/provisioning"),
                ("DELETE", "/api/v1/provisioning/legacy"),
            ] {
                assert_eq!(
                    call(&app, method, path, token, None).await.0.as_u16(),
                    status
                );
            }
        }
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
        assert_eq!(capabilities[0]["can_set"], true);
        assert_eq!(capabilities[0]["label"], "Target");
        assert_eq!(capabilities[1]["label"], Json_::Null);
        assert_eq!(capabilities[1]["choices"], json!([]));
        assert_eq!(capabilities[1]["can_set"], false);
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
        let (_, other) = call(
            &app,
            "GET",
            "/api/v1/audit?device=2",
            Some("owner-token"),
            None,
        )
        .await;
        assert_eq!(other["audit"], json!([]));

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

    #[test]
    fn a_telemetry_window_defaults_to_the_last_hour_in_120_buckets() {
        let window = Window::plan(None, None, None, 10_000_000).unwrap();
        assert_eq!(window.to, 10_000_000);
        assert_eq!(window.from, 10_000_000 - 3_600_000);
        assert_eq!(window.buckets, 120);
        assert!((window.bucket_ms() - 30_000.0).abs() < f64::EPSILON);
        // Points sit in the middle of their bucket.
        assert_eq!(window.midpoint(0), window.from + 15_000);
        assert_eq!(window.midpoint(119), window.to - 15_000);
    }

    #[test]
    fn a_telemetry_window_is_bounded() {
        let plan = |from, to, buckets| Window::plan(Some(from), Some(to), buckets, 0);
        // At most 500 points per series, at least one.
        assert_eq!(plan(0, 86_400_000, Some(100_000)).unwrap().buckets, 500);
        assert_eq!(plan(0, 86_400_000, Some(0)).unwrap().buckets, 1);
        // No bucket under a second: 30 s gives at most 30 buckets.
        assert_eq!(plan(0, 30_000, Some(120)).unwrap().buckets, 30);
        assert_eq!(plan(0, 10, None).unwrap().buckets, 1);
        // Backwards, empty and absurd ranges are refused.
        assert!(plan(5, 5, None).is_err());
        assert!(plan(6, 5, None).is_err());
        assert!(plan(0, MAX_SPAN_MS + 1, None).is_err());
        assert!(plan(0, MAX_SPAN_MS, None).is_ok());
    }

    #[test]
    fn times_are_rfc_3339_or_unix_milliseconds() {
        assert_eq!(parse_time("1797760580803"), Some(1_797_760_580_803));
        assert_eq!(parse_time("1970-01-01T00:00:01.5Z"), Some(1_500));
        assert_eq!(parse_time("1970-01-01T08:00:00+08:00"), Some(0));
        assert_eq!(parse_time("yesterday"), None);
    }

    /// A history that answers every series it is asked for with two buckets,
    /// and records what it was asked.
    fn with_history(app: App) -> (App, Arc<Mutex<Vec<HistoryQuery>>>) {
        let asked = Arc::new(Mutex::new(Vec::new()));
        let log = asked.clone();
        let history: History = Arc::new(move |query: HistoryQuery| {
            log.lock().unwrap().push(query.clone());
            Box::pin(async move {
                let bucket = |index, avg| HistoryBucket {
                    index,
                    samples: 3,
                    avg,
                    min: avg - 0.1,
                    max: avg + 0.1,
                };
                Ok(query
                    .series
                    .iter()
                    .map(|series| (*series, vec![bucket(0, 28.5), bucket(3, 29.0)]))
                    .collect())
            })
        });
        (
            App {
                history: Some(history),
                ..app
            },
            asked,
        )
    }

    #[tokio::test]
    async fn telemetry_is_bucketed_and_placed_in_time() {
        let (app, asked) = with_history(app());
        let path =
            "/api/v1/devices/1/telemetry?capabilities=0x0402/0x0000&from=0&to=40000&buckets=4";
        let (status, body) = call(&app, "GET", path, Some("owner-token"), None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["bucket_ms"], 10_000.0);
        let series = body["series"].as_array().unwrap();
        assert_eq!(series.len(), 1);
        assert_eq!(series[0]["capability"], "0x0402/0x0000");
        assert_eq!(series[0]["unit"], "°C");
        assert_eq!(series[0]["fidelity"], "reported");
        // Buckets 0 and 3 of four 10 s buckets; the two between have no point.
        assert_eq!(
            series[0]["points"],
            json!([
                { "t": 5_000, "v": 28.5, "min": 28.4, "max": 28.6, "n": 3 },
                { "t": 35_000, "v": 29.0, "min": 28.9, "max": 29.1, "n": 3 },
            ])
        );
        let asked = asked.lock().unwrap();
        assert_eq!(
            (asked[0].from, asked[0].to, asked[0].buckets),
            (0, 40_000, 4)
        );
        assert_eq!(asked[0].series.len(), 1);
    }

    #[tokio::test]
    async fn telemetry_only_covers_what_the_caller_may_view() {
        let (app, asked) = with_history(app());
        // The agent asks for both; it holds `view` on the temperature only.
        let path = "/api/v1/devices/1/telemetry?capabilities=0x0201/0x0011,0x0402/0x0000";
        let (status, body) = call(&app, "GET", path, Some("agent-token"), None).await;
        assert_eq!(status, StatusCode::OK);
        let series = body["series"].as_array().unwrap();
        assert_eq!(series.len(), 1);
        assert_eq!(series[0]["capability"], "0x0402/0x0000");
        assert_eq!(asked.lock().unwrap()[0].series.len(), 1);

        // With no list, the owner gets every capability of the device.
        let path = "/api/v1/devices/1/telemetry";
        let (_, body) = call(&app, "GET", path, Some("owner-token"), None).await;
        assert_eq!(body["series"].as_array().unwrap().len(), 2);

        let (status, _) = call(&app, "GET", path, Some("stranger-token"), None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = call(&app, "GET", path, None, None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn a_telemetry_query_that_makes_no_sense_is_refused() {
        let (app, _) = with_history(app());
        for query in ["from=soon", "from=5&to=5", "capabilities=thermostat"] {
            let path = format!("/api/v1/devices/1/telemetry?{query}");
            let (status, _) = call(&app, "GET", &path, Some("owner-token"), None).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{query}");
        }
        // No storage behind the API: say so.
        let path = "/api/v1/devices/1/telemetry";
        let (status, _) = call(&super::tests::app(), "GET", path, Some("owner-token"), None).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    }

    /// A built web UI in a scratch directory, with a file next to it that
    /// must never be served.
    fn with_web(app: App, name: &str) -> App {
        let scratch =
            std::env::temp_dir().join(format!("penatia-web-{name}-{}", std::process::id()));
        let root = scratch.join("dist");
        std::fs::create_dir_all(root.join("assets")).unwrap();
        std::fs::write(
            root.join("index.html"),
            "<!doctype html><title>Penatia</title>",
        )
        .unwrap();
        std::fs::write(root.join("assets/app-1a2b.js"), "console.log(1)").unwrap();
        std::fs::write(root.join(".secret"), "hidden").unwrap();
        std::fs::write(scratch.join("outside.txt"), "outside").unwrap();
        App {
            web: Some(root),
            ..app
        }
    }

    async fn fetch(app: &App, path: &str) -> (StatusCode, HeaderMap, String) {
        let request = Request::builder().uri(path).body(Body::empty()).unwrap();
        let response = router(app.clone()).oneshot(request).await.unwrap();
        let (status, headers) = (response.status(), response.headers().clone());
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        (
            status,
            headers,
            String::from_utf8_lossy(&bytes).into_owned(),
        )
    }

    #[tokio::test]
    async fn the_web_ui_is_served_with_no_token_and_no_secret_in_it() {
        let app = with_web(app(), "serve");
        let (status, headers, body) = fetch(&app, "/").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers[header::CONTENT_TYPE], "text/html; charset=utf-8");
        assert_eq!(headers[header::CACHE_CONTROL], "no-cache");
        assert!(
            headers[header::CONTENT_SECURITY_POLICY]
                .to_str()
                .unwrap()
                .contains("default-src 'self'")
        );
        assert!(body.contains("<title>Penatia</title>"));
        assert!(!body.contains("owner-token"));

        let (status, headers, body) = fetch(&app, "/assets/app-1a2b.js").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            headers[header::CONTENT_TYPE],
            "text/javascript; charset=utf-8"
        );
        assert!(
            headers[header::CACHE_CONTROL]
                .to_str()
                .unwrap()
                .contains("immutable")
        );
        assert_eq!(body, "console.log(1)");

        // A client-side route is the page; a missing asset is missing.
        let (status, _, body) = fetch(&app, "/devices/1").await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("<title>Penatia</title>"));
        assert_eq!(
            fetch(&app, "/assets/gone.js").await.0,
            StatusCode::NOT_FOUND
        );
    }

    #[tokio::test]
    async fn the_web_ui_serves_nothing_outside_its_directory() {
        let app = with_web(app(), "confine");
        for path in [
            "/../outside.txt",
            "/assets/../../outside.txt",
            "/%2e%2e/outside.txt",
            "/..%2foutside.txt",
            "/.secret",
            "//etc/passwd",
        ] {
            let (status, _, body) = fetch(&app, path).await;
            assert!(
                !body.contains("outside") && !body.contains("hidden"),
                "{path}"
            );
            assert_ne!(
                (status, body.contains("root:")),
                (StatusCode::OK, true),
                "{path}"
            );
        }
        assert_eq!(
            fetch(&app, "/../outside.txt").await.0,
            StatusCode::NOT_FOUND
        );
        assert_eq!(fetch(&app, "/.secret").await.0, StatusCode::NOT_FOUND);

        // Unknown API paths are not the page, and without a directory there
        // is no page at all.
        let (status, _, body) = fetch(&app, "/api/v1/nope").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert!(body.contains("error"));
        assert_eq!(
            fetch(&super::tests::app(), "/").await.0,
            StatusCode::NOT_FOUND
        );
    }
}
