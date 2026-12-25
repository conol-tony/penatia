//! HTTP handlers and service trait for `/api/v1/locations` and
//! `/api/v1/locations/audit`.

use std::collections::BTreeSet;
use std::fmt;
use std::pin::Pin;
use std::time::Duration;

use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use penatia_core::Core;
use penatia_core::grants::Scope;
use penatia_core::locations::{Catalog, LocationChange, MAX_SAFE_INT, RoomId, SiteId};
use penatia_core::model::{DeviceId, Principal, Privilege, UnixMillis};
use serde::de::{self, Deserializer, MapAccess, Visitor};
use serde::{Deserialize, Serialize};
use serde_json::{Value as Json_, json};

use crate::{App, authenticate_principal, is_global_user_admin, now};

/// Maximum time any location read or write may spend in the store (including pool acquisition).
pub const LOCATIONS_TIMEOUT: Duration = Duration::from_secs(4);
/// Maximum time a best-effort denial audit insert may take before returning 403 anyway.
pub const DENIAL_LOG_TIMEOUT: Duration = Duration::from_secs(1);
/// Maximum accepted POST body size for location operations.
const MAX_BODY_BYTES: usize = 16 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocationSnapshot {
    pub revision: i64,
    pub catalog: Catalog,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LocationMutation {
    pub revision: i64,
    pub changed: bool,
    pub id: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct LocationAuditTarget {
    pub kind: String,
    pub id: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct LocationAuditRef {
    pub id: i64,
    pub name: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct LocationAuditSnapshot {
    pub site: Option<LocationAuditRef>,
    pub room: Option<LocationAuditRef>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct LocationAuditEvent {
    pub seq: i64,
    pub at: UnixMillis,
    pub principal: String,
    pub outcome: String,
    pub op: String,
    pub revision: Option<i64>,
    pub target: Option<LocationAuditTarget>,
    pub before: Option<LocationAuditSnapshot>,
    pub after: Option<LocationAuditSnapshot>,
    pub reason: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LocationDenialOp {
    ChangeLocations,
    ReadAudit,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LocationServiceError {
    StaleRevision,
    NotFound(String),
    DuplicateName(String),
    Limit(String),
    NotEmpty {
        device_count: usize,
        room_count: usize,
    },
    RegistrationPending,
    InvalidName,
    RoomNotInSite,
    Unavailable,
}

/// Async locations persistence boundary injected into [`App`].
pub trait LocationsService: Send + Sync {
    fn snapshot(
        &self,
    ) -> Pin<Box<dyn Future<Output = Result<LocationSnapshot, LocationServiceError>> + Send + '_>>;

    fn apply(
        &self,
        principal: Principal,
        expected_revision: i64,
        change: LocationChange,
    ) -> Pin<Box<dyn Future<Output = Result<LocationMutation, LocationServiceError>> + Send + '_>>;

    fn audit(
        &self,
        limit: u32,
    ) -> Pin<
        Box<dyn Future<Output = Result<Vec<LocationAuditEvent>, LocationServiceError>> + Send + '_>,
    >;

    fn log_denial(
        &self,
        principal: Principal,
        op: LocationDenialOp,
    ) -> Pin<Box<dyn Future<Output = Result<(), LocationServiceError>> + Send + '_>>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LocationAccess {
    Admin,
    Reader,
}

fn location_access(core: &Core, principal: &Principal, now: UnixMillis) -> Option<LocationAccess> {
    if !matches!(principal, Principal::User(_)) {
        return None;
    }
    let mut reader = false;
    for grant in core.grants().of(principal) {
        if grant.scope != Scope::All || grant.expires_at.is_some_and(|t| now >= t) {
            continue;
        }
        if grant.privilege == Privilege::Admin {
            return Some(LocationAccess::Admin);
        }
        if matches!(
            grant.privilege,
            Privilege::View | Privilege::Operate | Privilege::Manage
        ) {
            reader = true;
        }
    }
    reader.then_some(LocationAccess::Reader)
}

fn json_no_store(status: StatusCode, body: Json_) -> Response {
    let mut response = (status, axum::Json(body)).into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

fn loc_error(status: StatusCode, code: &str, message: impl fmt::Display) -> Response {
    json_no_store(
        status,
        json!({
            "error": message.to_string(),
            "code": code,
        }),
    )
}

fn map_service_error(err: LocationServiceError) -> Response {
    match err {
        LocationServiceError::StaleRevision => loc_error(
            StatusCode::CONFLICT,
            "stale_revision",
            "locations changed; refresh and try again",
        ),
        LocationServiceError::NotFound(msg) => loc_error(StatusCode::NOT_FOUND, "not_found", msg),
        LocationServiceError::DuplicateName(msg) => {
            loc_error(StatusCode::CONFLICT, "duplicate_name", msg)
        }
        LocationServiceError::Limit(msg) => loc_error(StatusCode::CONFLICT, "limit", msg),
        LocationServiceError::NotEmpty {
            device_count,
            room_count,
        } => json_no_store(
            StatusCode::CONFLICT,
            json!({
                "error": "cannot delete while still in use",
                "code": "not_empty",
                "device_count": device_count,
                "room_count": room_count,
            }),
        ),
        LocationServiceError::RegistrationPending => loc_error(
            StatusCode::CONFLICT,
            "registration_pending",
            "device registration is still pending",
        ),
        LocationServiceError::InvalidName => loc_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_name",
            "name must be 1–64 valid characters after trimming spaces",
        ),
        LocationServiceError::RoomNotInSite => loc_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "room_not_in_site",
            "room does not belong to the specified site",
        ),
        LocationServiceError::Unavailable => loc_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "unavailable",
            "locations storage is unavailable",
        ),
    }
}

async fn record_denial(app: &App, principal: Principal, op: LocationDenialOp) {
    let Some(service) = app.locations.as_ref() else {
        return;
    };
    match tokio::time::timeout(DENIAL_LOG_TIMEOUT, service.log_denial(principal, op)).await {
        Ok(Ok(())) => {}
        Ok(Err(_)) => {
            tracing::warn!(op = ?op, "location denial audit write failed");
        }
        Err(_) => {
            tracing::warn!(op = ?op, "location denial audit write timed out");
        }
    }
}

fn is_json_content_type(headers: &HeaderMap) -> bool {
    let Some(raw) = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
    else {
        return false;
    };
    let media_type = raw.split(';').next().unwrap_or("").trim();
    media_type.eq_ignore_ascii_case("application/json")
}

fn parse_audit_limit(query: Option<&str>) -> Result<u32, &'static str> {
    let Some(query) = query else {
        return Ok(50);
    };
    let Some((key, value)) = query.split_once('=') else {
        return Err("invalid query parameter");
    };
    if key != "limit" || value.contains('&') {
        return Err("only the `limit` query parameter is accepted");
    }
    if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
        return Err("`limit` must be a decimal integer between 1 and 100");
    }
    let parsed: u32 = value
        .parse()
        .map_err(|_| "`limit` must be a decimal integer between 1 and 100")?;
    if !(1..=100).contains(&parsed) {
        return Err("`limit` must be between 1 and 100");
    }
    Ok(parsed)
}

/// Strictly deserialize a JSON integer within `min..=MAX_SAFE_INT` (rejecting
/// floats such as `1.0`, strings, booleans, and out-of-range integers).
struct SafeInt<const MIN: i64>(i64);

impl<'de, const MIN: i64> Deserialize<'de> for SafeInt<MIN> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct SafeIntVisitor<const MIN: i64>;
        impl<const MIN: i64> Visitor<'_> for SafeIntVisitor<MIN> {
            type Value = SafeInt<MIN>;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, "a safe integer between {MIN} and {MAX_SAFE_INT}")
            }

            fn visit_i64<E: de::Error>(self, v: i64) -> Result<Self::Value, E> {
                if (MIN..=MAX_SAFE_INT).contains(&v) {
                    Ok(SafeInt(v))
                } else {
                    Err(E::custom("integer out of safe range"))
                }
            }

            fn visit_u64<E: de::Error>(self, v: u64) -> Result<Self::Value, E> {
                let Ok(v) = i64::try_from(v) else {
                    return Err(E::custom("integer out of safe range"));
                };
                self.visit_i64(v)
            }
        }
        deserializer.deserialize_any(SafeIntVisitor::<MIN>)
    }
}

/// Either `null` or a positive JSON safe integer (`1..=MAX_SAFE_INT`).
struct NullableSafeId(Option<i64>);

impl<'de> Deserialize<'de> for NullableSafeId {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct NullableIdVisitor;
        impl<'de> Visitor<'de> for NullableIdVisitor {
            type Value = NullableSafeId;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, "null or a positive safe integer")
            }

            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(NullableSafeId(None))
            }

            fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(NullableSafeId(None))
            }

            fn visit_i64<E: de::Error>(self, v: i64) -> Result<Self::Value, E> {
                if (1..=MAX_SAFE_INT).contains(&v) {
                    Ok(NullableSafeId(Some(v)))
                } else {
                    Err(E::custom("id out of safe range"))
                }
            }

            fn visit_u64<E: de::Error>(self, v: u64) -> Result<Self::Value, E> {
                let Ok(v) = i64::try_from(v) else {
                    return Err(E::custom("id out of safe range"));
                };
                self.visit_i64(v)
            }
        }
        deserializer.deserialize_any(NullableIdVisitor)
    }
}

struct StrictString(String);

impl<'de> Deserialize<'de> for StrictString {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct StrVisitor;
        impl Visitor<'_> for StrVisitor {
            type Value = StrictString;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a string")
            }

            fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
                Ok(StrictString(v.to_owned()))
            }

            fn visit_string<E: de::Error>(self, v: String) -> Result<Self::Value, E> {
                Ok(StrictString(v))
            }
        }
        deserializer.deserialize_any(StrVisitor)
    }
}

struct RawChangeRequest {
    revision: i64,
    change: LocationChange,
}

impl<'de> Deserialize<'de> for RawChangeRequest {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ReqVisitor;
        impl<'de> Visitor<'de> for ReqVisitor {
            type Value = RawChangeRequest;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a location change JSON object")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut op: Option<String> = None;
                let mut revision: Option<i64> = None;
                let mut name: Option<String> = None;
                let mut site_id: Option<Option<i64>> = None;
                let mut room_id: Option<Option<i64>> = None;
                let mut device_id: Option<i64> = None;

                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "op" => {
                            if op.is_some() {
                                return Err(de::Error::custom("duplicate key `op`"));
                            }
                            op = Some(map.next_value::<StrictString>()?.0);
                        }
                        "revision" => {
                            if revision.is_some() {
                                return Err(de::Error::custom("duplicate key `revision`"));
                            }
                            revision = Some(map.next_value::<SafeInt<0>>()?.0);
                        }
                        "name" => {
                            if name.is_some() {
                                return Err(de::Error::custom("duplicate key `name`"));
                            }
                            name = Some(map.next_value::<StrictString>()?.0);
                        }
                        "site_id" => {
                            if site_id.is_some() {
                                return Err(de::Error::custom("duplicate key `site_id`"));
                            }
                            site_id = Some(map.next_value::<NullableSafeId>()?.0);
                        }
                        "room_id" => {
                            if room_id.is_some() {
                                return Err(de::Error::custom("duplicate key `room_id`"));
                            }
                            room_id = Some(map.next_value::<NullableSafeId>()?.0);
                        }
                        "device_id" => {
                            if device_id.is_some() {
                                return Err(de::Error::custom("duplicate key `device_id`"));
                            }
                            device_id = Some(map.next_value::<SafeInt<1>>()?.0);
                        }
                        other => {
                            return Err(de::Error::custom(format!("unknown key `{other}`")));
                        }
                    }
                }

                let op = op.ok_or_else(|| de::Error::custom("missing key `op`"))?;
                let revision =
                    revision.ok_or_else(|| de::Error::custom("missing key `revision`"))?;

                let require_id = |val: Option<Option<i64>>, field: &str| -> Result<i64, A::Error> {
                    match val {
                        Some(Some(id)) => Ok(id),
                        Some(None) => Err(de::Error::custom(format!("`{field}` cannot be null"))),
                        None => Err(de::Error::custom(format!("missing key `{field}`"))),
                    }
                };
                let forbid = |present: bool, field: &str| -> Result<(), A::Error> {
                    if present {
                        Err(de::Error::custom(format!(
                            "unexpected key `{field}` for `{op}`"
                        )))
                    } else {
                        Ok(())
                    }
                };

                let change = match op.as_str() {
                    "create_site" => {
                        forbid(site_id.is_some(), "site_id")?;
                        forbid(room_id.is_some(), "room_id")?;
                        forbid(device_id.is_some(), "device_id")?;
                        let name = name.ok_or_else(|| de::Error::custom("missing key `name`"))?;
                        LocationChange::CreateSite { name }
                    }
                    "rename_site" => {
                        forbid(room_id.is_some(), "room_id")?;
                        forbid(device_id.is_some(), "device_id")?;
                        let sid = SiteId(require_id(site_id, "site_id")?);
                        let name = name.ok_or_else(|| de::Error::custom("missing key `name`"))?;
                        LocationChange::RenameSite { site_id: sid, name }
                    }
                    "delete_site" => {
                        forbid(name.is_some(), "name")?;
                        forbid(room_id.is_some(), "room_id")?;
                        forbid(device_id.is_some(), "device_id")?;
                        let sid = SiteId(require_id(site_id, "site_id")?);
                        LocationChange::DeleteSite { site_id: sid }
                    }
                    "create_room" => {
                        forbid(room_id.is_some(), "room_id")?;
                        forbid(device_id.is_some(), "device_id")?;
                        let sid = SiteId(require_id(site_id, "site_id")?);
                        let name = name.ok_or_else(|| de::Error::custom("missing key `name`"))?;
                        LocationChange::CreateRoom { site_id: sid, name }
                    }
                    "rename_room" => {
                        forbid(site_id.is_some(), "site_id")?;
                        forbid(device_id.is_some(), "device_id")?;
                        let rid = RoomId(require_id(room_id, "room_id")?);
                        let name = name.ok_or_else(|| de::Error::custom("missing key `name`"))?;
                        LocationChange::RenameRoom { room_id: rid, name }
                    }
                    "delete_room" => {
                        forbid(name.is_some(), "name")?;
                        forbid(site_id.is_some(), "site_id")?;
                        forbid(device_id.is_some(), "device_id")?;
                        let rid = RoomId(require_id(room_id, "room_id")?);
                        LocationChange::DeleteRoom { room_id: rid }
                    }
                    "place" => {
                        forbid(name.is_some(), "name")?;
                        let dev = DeviceId(
                            device_id
                                .ok_or_else(|| de::Error::custom("missing key `device_id`"))?,
                        );
                        let sid = site_id
                            .ok_or_else(|| de::Error::custom("missing key `site_id`"))?
                            .map(SiteId);
                        let rid = room_id
                            .ok_or_else(|| de::Error::custom("missing key `room_id`"))?
                            .map(RoomId);
                        LocationChange::Place {
                            device_id: dev,
                            site_id: sid,
                            room_id: rid,
                        }
                    }
                    _ => return Err(de::Error::custom(format!("unknown op `{op}`"))),
                };

                Ok(RawChangeRequest { revision, change })
            }
        }
        deserializer.deserialize_map(ReqVisitor)
    }
}

/// `GET /api/v1/locations`
pub(crate) async fn get_locations(
    State(app): State<App>,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    let Some(principal) = authenticate_principal(&app, &headers) else {
        return loc_error(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "a bearer token is required",
        );
    };
    {
        let Ok(core) = app.core.lock() else {
            return loc_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "unavailable",
                "the core is unavailable",
            );
        };
        if location_access(&core, &principal, now()).is_none() {
            // A 403 on GET /api/v1/locations is intentionally NOT logged.
            return loc_error(
                StatusCode::FORBIDDEN,
                "forbidden",
                "global user access required",
            );
        }
    }
    let Some(service) = app.locations.as_ref() else {
        return loc_error(
            StatusCode::NOT_FOUND,
            "disabled",
            "locations are not configured on this gateway",
        );
    };
    if uri.query().is_some() {
        return loc_error(
            StatusCode::BAD_REQUEST,
            "bad_request",
            "unexpected query parameters",
        );
    }

    let snapshot = match tokio::time::timeout(LOCATIONS_TIMEOUT, service.snapshot()).await {
        Ok(Ok(snapshot)) => snapshot,
        Ok(Err(err)) => return map_service_error(err),
        Err(_) => {
            return loc_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "unavailable",
                "locations storage is unavailable",
            );
        }
    };

    // Recheck access and intersect durable non-removed placements with Core::visible_devices.
    let (access, visible_ids): (LocationAccess, BTreeSet<DeviceId>) = {
        let Ok(core) = app.core.lock() else {
            return loc_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "unavailable",
                "the core is unavailable",
            );
        };
        let ts = now();
        let Some(access) = location_access(&core, &principal, ts) else {
            return loc_error(
                StatusCode::FORBIDDEN,
                "forbidden",
                "global user access required",
            );
        };
        let visible = core
            .visible_devices(&principal, ts)
            .into_iter()
            .map(|d| d.id)
            .collect();
        (access, visible)
    };

    let view = match access {
        LocationAccess::Admin => snapshot.catalog.admin_view(&visible_ids),
        LocationAccess::Reader => snapshot.catalog.reader_view(&visible_ids),
    };
    let sites: Vec<Json_> = view
        .sites
        .into_iter()
        .map(|s| json!({ "id": s.id.0, "name": s.name.as_str() }))
        .collect();
    let rooms: Vec<Json_> = view
        .rooms
        .into_iter()
        .map(|r| json!({ "id": r.id.0, "site_id": r.site_id.0, "name": r.name.as_str() }))
        .collect();
    let placements: Vec<Json_> = view
        .placements
        .into_iter()
        .map(|(device_id, p)| {
            json!({
                "device_id": device_id.0,
                "site_id": p.site_id().map(|s| s.0),
                "room_id": p.room_id().map(|r| r.0),
            })
        })
        .collect();

    let body = match access {
        LocationAccess::Admin => json!({
            "can_manage": true,
            "revision": snapshot.revision,
            "sites": sites,
            "rooms": rooms,
            "placements": placements,
        }),
        LocationAccess::Reader => json!({
            "can_manage": false,
            "sites": sites,
            "rooms": rooms,
            "placements": placements,
        }),
    };
    json_no_store(StatusCode::OK, body)
}

/// `POST /api/v1/locations`
pub(crate) async fn post_locations(
    State(app): State<App>,
    headers: HeaderMap,
    uri: Uri,
    body: Body,
) -> Response {
    let Some(principal) = authenticate_principal(&app, &headers) else {
        return loc_error(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "a bearer token is required",
        );
    };
    let allowed = {
        let Ok(core) = app.core.lock() else {
            return loc_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "unavailable",
                "the core is unavailable",
            );
        };
        is_global_user_admin(&core, &principal, now())
    };
    if !allowed {
        record_denial(&app, principal, LocationDenialOp::ChangeLocations).await;
        return loc_error(StatusCode::FORBIDDEN, "forbidden", "owner access required");
    }
    let Some(service) = app.locations.as_ref() else {
        return loc_error(
            StatusCode::NOT_FOUND,
            "disabled",
            "locations are not configured on this gateway",
        );
    };
    if uri.query().is_some() {
        return loc_error(
            StatusCode::BAD_REQUEST,
            "bad_request",
            "unexpected query parameters",
        );
    }
    if !is_json_content_type(&headers) {
        return loc_error(
            StatusCode::BAD_REQUEST,
            "bad_request",
            "Content-Type must be application/json",
        );
    }
    let body = match axum::body::to_bytes(body, MAX_BODY_BYTES).await {
        Ok(body) => body,
        Err(_) => {
            return loc_error(
                StatusCode::BAD_REQUEST,
                "bad_request",
                "request body is too large",
            );
        }
    };
    // Re-check global user Admin after body collection (mirroring snapshot/audit
    // post-await rechecks) so a grant downgraded, revoked, or expired while a
    // slow body streamed cannot apply any mutation.
    let still_allowed = {
        let Ok(core) = app.core.lock() else {
            return loc_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "unavailable",
                "the core is unavailable",
            );
        };
        is_global_user_admin(&core, &principal, now())
    };
    if !still_allowed {
        record_denial(&app, principal, LocationDenialOp::ChangeLocations).await;
        return loc_error(StatusCode::FORBIDDEN, "forbidden", "owner access required");
    }
    let req: RawChangeRequest = match serde_json::from_slice(&body) {
        Ok(req) => req,
        Err(err) => return loc_error(StatusCode::BAD_REQUEST, "bad_request", err),
    };

    // For placement, require a currently visible device before touching storage.
    if let LocationChange::Place { device_id, .. } = req.change {
        let visible = {
            let Ok(core) = app.core.lock() else {
                return loc_error(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "unavailable",
                    "the core is unavailable",
                );
            };
            core.visible_devices(&principal, now())
                .into_iter()
                .any(|d| d.id == device_id)
        };
        if !visible {
            return loc_error(StatusCode::NOT_FOUND, "not_found", "device not found");
        }
    }

    let is_create = matches!(
        req.change,
        LocationChange::CreateSite { .. } | LocationChange::CreateRoom { .. }
    );
    match tokio::time::timeout(
        LOCATIONS_TIMEOUT,
        service.apply(principal, req.revision, req.change),
    )
    .await
    {
        Ok(Ok(outcome)) => {
            let status = if outcome.changed && is_create {
                StatusCode::CREATED
            } else {
                StatusCode::OK
            };
            json_no_store(
                status,
                json!({
                    "revision": outcome.revision,
                    "changed": outcome.changed,
                    "id": outcome.id,
                }),
            )
        }
        Ok(Err(err)) => map_service_error(err),
        Err(_) => loc_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "unavailable",
            "locations storage is unavailable",
        ),
    }
}

/// `GET /api/v1/locations/audit`
pub(crate) async fn get_locations_audit(
    State(app): State<App>,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    let Some(principal) = authenticate_principal(&app, &headers) else {
        return loc_error(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "a bearer token is required",
        );
    };
    let allowed = {
        let Ok(core) = app.core.lock() else {
            return loc_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "unavailable",
                "the core is unavailable",
            );
        };
        is_global_user_admin(&core, &principal, now())
    };
    if !allowed {
        record_denial(&app, principal, LocationDenialOp::ReadAudit).await;
        return loc_error(StatusCode::FORBIDDEN, "forbidden", "owner access required");
    }
    let Some(service) = app.locations.as_ref() else {
        return loc_error(
            StatusCode::NOT_FOUND,
            "disabled",
            "locations are not configured on this gateway",
        );
    };
    let limit = match parse_audit_limit(uri.query()) {
        Ok(limit) => limit,
        Err(msg) => return loc_error(StatusCode::BAD_REQUEST, "bad_request", msg),
    };
    let events = match tokio::time::timeout(LOCATIONS_TIMEOUT, service.audit(limit)).await {
        Ok(Ok(events)) => events,
        Ok(Err(err)) => return map_service_error(err),
        Err(_) => {
            return loc_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "unavailable",
                "locations storage is unavailable",
            );
        }
    };
    let still_allowed = {
        let Ok(core) = app.core.lock() else {
            return loc_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "unavailable",
                "the core is unavailable",
            );
        };
        is_global_user_admin(&core, &principal, now())
    };
    if !still_allowed {
        record_denial(&app, principal, LocationDenialOp::ReadAudit).await;
        return loc_error(StatusCode::FORBIDDEN, "forbidden", "owner access required");
    }
    json_no_store(StatusCode::OK, json!({ "events": events }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grant_expiry_equality_is_denied() {
        let mut core = Core::in_memory();
        let user = Principal::User(42);
        let reader = Principal::User(43);
        core.grants_mut()
            .grant(user.clone(), Scope::All, Privilege::Admin, Some(1_000));
        core.grants_mut()
            .grant(reader.clone(), Scope::All, Privilege::View, Some(1_000));

        assert!(is_global_user_admin(&core, &user, 999));
        assert!(!is_global_user_admin(&core, &user, 1_000));
        assert!(!is_global_user_admin(&core, &user, 1_001));

        assert_eq!(
            location_access(&core, &user, 999),
            Some(LocationAccess::Admin)
        );
        assert_eq!(location_access(&core, &user, 1_000), None);
        assert_eq!(
            location_access(&core, &reader, 999),
            Some(LocationAccess::Reader)
        );
        assert_eq!(location_access(&core, &reader, 1_000), None);
    }
}
