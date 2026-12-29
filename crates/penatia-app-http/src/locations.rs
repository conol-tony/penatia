//! HTTP handlers and service trait for `/api/v1/locations`,
//! `/api/v1/locations/placements`, `/api/v1/locations/telemetry`,
//! `/api/v1/locations/audit`, and `/api/v1/devices/{id}/measurements`.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::pin::Pin;
use std::time::Duration;

use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use penatia_core::Core;
use penatia_core::grants::Scope;
use penatia_core::locations::{
    Catalog, LocationChange, MAX_PLACE_MANY, MAX_SAFE_INT, PlaceEntry, Placement, RoomId, SiteId,
};
use penatia_core::model::{
    CapabilityId, CapabilityRef, DeviceId, Fidelity, Principal, Privilege, SeriesId, UnixMillis,
};
use serde::de::{self, Deserializer, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Serialize};
use serde_json::{Value as Json_, json};

use crate::{App, authenticate_principal, is_global_user_admin, now};

/// Maximum time any location read or write may spend in the store (including pool acquisition).
pub const LOCATIONS_TIMEOUT: Duration = Duration::from_secs(4);
/// Maximum time a best-effort denial audit insert may take before returning 403 anyway.
pub const DENIAL_LOG_TIMEOUT: Duration = Duration::from_secs(1);
/// Maximum accepted POST body size for location operations.
const MAX_BODY_BYTES: usize = 16 * 1024;

const MEASUREMENTS_DEFAULT_SPAN_MS: i64 = 24 * 60 * 60 * 1000;

const MAX_CAPABILITIES: usize = 12;
const MAX_RATIOS: usize = 4;
const MAX_MOMENTS: usize = 32;
const DEFAULT_MAX_AGE_MS: i64 = 900_000;
const MAX_MAX_AGE_MS: i64 = 86_400_000;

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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MovedDevice {
    pub device_id: DeviceId,
    pub from: Placement,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlaceManyMutation {
    pub revision: i64,
    pub changed: bool,
    pub id: i64,
    pub moved: Vec<MovedDevice>,
    pub unchanged: Vec<DeviceId>,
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

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PlaceFilter {
    Site(SiteId),
    Room(SiteId, RoomId),
    Direct(SiteId),
    Unassigned,
}

impl PlaceFilter {
    #[must_use]
    pub fn canonical_string(self) -> String {
        match self {
            Self::Site(s) => format!("{}", s.0),
            Self::Room(s, r) => format!("{}/{}", s.0, r.0),
            Self::Direct(s) => format!("{}/direct", s.0),
            Self::Unassigned => "unassigned".to_owned(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PlacementCaller {
    Admin {
        visible_active_devices: BTreeSet<DeviceId>,
    },
    Reader {
        visible_active_devices: BTreeSet<DeviceId>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PlacementsTarget {
    Device(DeviceId),
    Place(PlaceFilter),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlacementsQuery {
    pub target: PlacementsTarget,
    pub from: Option<UnixMillis>,
    pub to: Option<UnixMillis>,
    pub now: UnixMillis,
    pub caller: PlacementCaller,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PlacementSpanKind {
    Placed,
    Unassigned,
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlacementSpan {
    pub device_id: DeviceId,
    pub retired: bool,
    pub kind: PlacementSpanKind,
    pub site_id: Option<SiteId>,
    pub room_id: Option<RoomId>,
    pub from: UnixMillis,
    pub to: Option<UnixMillis>,
    pub since_at_least: bool,
    pub from_revision: Option<Option<i64>>,
    pub to_revision: Option<Option<i64>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct PlaceOccupancy {
    pub ever_occupied: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlacementsResult {
    pub known_since: UnixMillis,
    pub from: UnixMillis,
    pub to: UnixMillis,
    pub spans: Vec<PlacementSpan>,
    pub place: Option<PlaceOccupancy>,
    pub truncated: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RatioSpec {
    pub numerator: CapabilityId,
    pub denominator: CapabilityId,
}

impl RatioSpec {
    #[must_use]
    pub fn label(&self) -> String {
        format!("{}:{}", self.numerator, self.denominator)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlaceBucketsQuery {
    pub place: PlaceFilter,
    pub capabilities: Vec<CapabilityId>,
    pub ratios: Vec<RatioSpec>,
    pub from: UnixMillis,
    pub to: UnixMillis,
    pub buckets: u32,
    pub after_device: Option<DeviceId>,
    pub caller: PlacementCaller,
    pub allowed_active_caps: BTreeMap<DeviceId, BTreeSet<(u16, String)>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct VisitBounds {
    pub from: UnixMillis,
    pub to: Option<UnixMillis>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct UnknownBounds {
    pub from: UnixMillis,
    pub to: UnixMillis,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TelemetrySeriesKind {
    Capability,
    Ratio,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PlaceBucketPoint {
    pub index: u32,
    pub avg: f64,
    pub min: f64,
    pub max: f64,
    pub n: i64,
    pub peak_at: UnixMillis,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PlaceTelemetrySeries {
    pub kind: TelemetrySeriesKind,
    pub endpoint: u16,
    pub capability: String,
    pub unit: Option<String>,
    pub samples: i64,
    pub last_at: Option<UnixMillis>,
    pub points: Vec<PlaceBucketPoint>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PlaceBucketDevice {
    pub device: DeviceId,
    pub current: bool,
    pub retired: bool,
    pub visits: Vec<VisitBounds>,
    pub unknown: Vec<UnknownBounds>,
    pub series: Vec<PlaceTelemetrySeries>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PlaceBucketsResult {
    pub place: String,
    pub from: UnixMillis,
    pub to: UnixMillis,
    pub bucket_ms: f64,
    pub devices: Vec<PlaceBucketDevice>,
    pub next_after_device: Option<DeviceId>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlacePointsQuery {
    pub place: PlaceFilter,
    pub capabilities: Vec<CapabilityId>,
    pub ratios: Vec<RatioSpec>,
    pub at: Vec<UnixMillis>,
    pub max_age_ms: i64,
    pub after_device: Option<DeviceId>,
    pub caller: PlacementCaller,
    pub allowed_active_caps: BTreeMap<DeviceId, BTreeSet<(u16, String)>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PointReadingReason {
    Ok,
    Outside,
    Missing,
    Unknown,
    Unsupported,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct PointReading {
    pub kind: TelemetrySeriesKind,
    pub endpoint: Option<u16>,
    pub capability: String,
    pub unit: Option<String>,
    pub value: Option<f64>,
    pub sample_at: Option<UnixMillis>,
    pub age_ms: Option<i64>,
    pub fresh: bool,
    pub reason: PointReadingReason,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PointMomentDevice {
    pub device: DeviceId,
    pub retired: bool,
    pub inside: Option<bool>,
    pub visit: Option<VisitBounds>,
    pub readings: Vec<PointReading>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PointMoment {
    pub at: UnixMillis,
    pub devices: Vec<PointMomentDevice>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PlacePointsResult {
    pub place: String,
    pub max_age_ms: i64,
    pub moments: Vec<PointMoment>,
    pub next_after_device: Option<DeviceId>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MeasurementStats {
    pub series: SeriesId,
    pub first_at: Option<UnixMillis>,
    pub last_at: Option<UnixMillis>,
    pub samples: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LocationAuditQuery {
    pub limit: u32,
    pub place: Option<PlaceFilter>,
    pub before: Option<i64>,
    pub after: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocationAuditPage {
    pub events: Vec<LocationAuditEvent>,
    pub next_before: Option<i64>,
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
    InvalidBatch(String),
    InvalidQuery(String),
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

    fn place_many(
        &self,
        principal: Principal,
        expected_revision: i64,
        placements: Vec<PlaceEntry>,
    ) -> Pin<Box<dyn Future<Output = Result<PlaceManyMutation, LocationServiceError>> + Send + '_>>;

    fn placements(
        &self,
        query: PlacementsQuery,
    ) -> Pin<Box<dyn Future<Output = Result<PlacementsResult, LocationServiceError>> + Send + '_>>;

    fn place_buckets(
        &self,
        query: PlaceBucketsQuery,
    ) -> Pin<Box<dyn Future<Output = Result<PlaceBucketsResult, LocationServiceError>> + Send + '_>>;

    fn place_points(
        &self,
        query: PlacePointsQuery,
    ) -> Pin<Box<dyn Future<Output = Result<PlacePointsResult, LocationServiceError>> + Send + '_>>;

    fn device_measurements(
        &self,
        device: DeviceId,
        series: Vec<SeriesId>,
        from: UnixMillis,
        to: UnixMillis,
    ) -> Pin<
        Box<dyn Future<Output = Result<Vec<MeasurementStats>, LocationServiceError>> + Send + '_>,
    >;

    fn audit(
        &self,
        limit: u32,
    ) -> Pin<
        Box<dyn Future<Output = Result<Vec<LocationAuditEvent>, LocationServiceError>> + Send + '_>,
    >;

    fn audit_filtered(
        &self,
        query: LocationAuditQuery,
    ) -> Pin<Box<dyn Future<Output = Result<LocationAuditPage, LocationServiceError>> + Send + '_>>;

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
        LocationServiceError::InvalidBatch(msg) | LocationServiceError::InvalidQuery(msg) => {
            loc_error(StatusCode::BAD_REQUEST, "bad_request", msg)
        }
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

// ---- Query parsing helpers -------------------------------------------------

fn percent_decode(raw: &str) -> Result<String, &'static str> {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return Err("malformed percent-encoding in query");
            }
            let hi = hex_nibble(bytes[i + 1]).ok_or("malformed percent-encoding in query")?;
            let lo = hex_nibble(bytes[i + 2]).ok_or("malformed percent-encoding in query")?;
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).map_err(|_| "invalid UTF-8 in query")
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn parse_query_pairs(query: Option<&str>) -> Result<Vec<(String, String)>, &'static str> {
    let Some(query) = query else {
        return Ok(Vec::new());
    };
    if query.is_empty() {
        return Err("invalid query parameter");
    }
    let mut pairs = Vec::new();
    let mut seen_keys = BTreeSet::new();
    for segment in query.split('&') {
        let Some((k, v)) = segment.split_once('=') else {
            return Err("invalid query parameter");
        };
        let key = percent_decode(k)?;
        let val = percent_decode(v)?;
        if !seen_keys.insert(key.clone()) {
            return Err("duplicate query parameter");
        }
        pairs.push((key, val));
    }
    Ok(pairs)
}

fn parse_safe_decimal(value: &str, min: i64, max: i64) -> Option<i64> {
    if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let parsed: i64 = value.parse().ok()?;
    (min..=max).contains(&parsed).then_some(parsed)
}

fn parse_place(raw: &str) -> Result<PlaceFilter, &'static str> {
    if raw == "unassigned" {
        return Ok(PlaceFilter::Unassigned);
    }
    if let Some((left, right)) = raw.split_once('/') {
        if right.contains('/') {
            return Err("invalid `place` address");
        }
        let site = parse_safe_decimal(left, 1, MAX_SAFE_INT)
            .map(SiteId)
            .ok_or("invalid site id in `place`")?;
        if right == "direct" {
            return Ok(PlaceFilter::Direct(site));
        }
        let room = parse_safe_decimal(right, 1, MAX_SAFE_INT)
            .map(RoomId)
            .ok_or("invalid room id in `place`")?;
        return Ok(PlaceFilter::Room(site, room));
    }
    let site = parse_safe_decimal(raw, 1, MAX_SAFE_INT)
        .map(SiteId)
        .ok_or("invalid `place` address")?;
    Ok(PlaceFilter::Site(site))
}

/// Original legacy `GET /api/v1/locations/audit` query parser, preserved verbatim
/// so every legacy error case produces the exact pre-existing message.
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ParsedAuditQuery {
    query: LocationAuditQuery,
    has_extended_key: bool,
}

fn parse_audit_query(query: Option<&str>) -> Result<ParsedAuditQuery, &'static str> {
    let Some(raw_query) = query else {
        return Ok(ParsedAuditQuery {
            query: LocationAuditQuery {
                limit: 50,
                place: None,
                before: None,
                after: None,
            },
            has_extended_key: false,
        });
    };

    // Detect whether any extended key (`place`, `before`, `after`) is present.
    // When none is present, delegate to the verbatim legacy `parse_audit_limit`
    // so `?foo=1`, `?limit=10&limit=20`, `?limit=0`, `?limit=101`, `?limit=abc`,
    // and `?` keep their exact legacy error texts.
    let uses_extended = raw_query.split('&').any(|seg| {
        seg.split_once('=').is_some_and(|(k, _)| {
            matches!(
                percent_decode(k).as_deref(),
                Ok("place" | "before" | "after")
            )
        })
    });
    if !uses_extended {
        let limit = parse_audit_limit(Some(raw_query))?;
        return Ok(ParsedAuditQuery {
            query: LocationAuditQuery {
                limit,
                place: None,
                before: None,
                after: None,
            },
            has_extended_key: false,
        });
    }

    let pairs = parse_query_pairs(Some(raw_query))?;
    let mut limit: u32 = 50;
    let mut place: Option<PlaceFilter> = None;
    let mut before: Option<i64> = None;
    let mut after: Option<i64> = None;

    for (key, value) in pairs {
        match key.as_str() {
            "limit" => {
                if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
                    return Err("`limit` must be a decimal integer between 1 and 100");
                }
                let parsed: u32 = value
                    .parse()
                    .map_err(|_| "`limit` must be a decimal integer between 1 and 100")?;
                if !(1..=100).contains(&parsed) {
                    return Err("`limit` must be between 1 and 100");
                }
                limit = parsed;
            }
            "place" => {
                place = Some(parse_place(&value)?);
            }
            "before" => {
                before = Some(
                    parse_safe_decimal(&value, 1, MAX_SAFE_INT)
                        .ok_or("`before` must be a positive decimal integer")?,
                );
            }
            "after" => {
                after = Some(
                    parse_safe_decimal(&value, 0, MAX_SAFE_INT)
                        .ok_or("`after` must be a non-negative decimal integer")?,
                );
            }
            _ => return Err("unknown audit query parameter"),
        }
    }

    Ok(ParsedAuditQuery {
        query: LocationAuditQuery {
            limit,
            place,
            before,
            after,
        },
        has_extended_key: true,
    })
}

struct ParsedPlacementsQuery {
    target: PlacementsTarget,
    from: Option<UnixMillis>,
    to: Option<UnixMillis>,
}

fn parse_placements_query(query: Option<&str>) -> Result<ParsedPlacementsQuery, &'static str> {
    let pairs = parse_query_pairs(query)?;
    let mut device_id: Option<DeviceId> = None;
    let mut place: Option<PlaceFilter> = None;
    let mut from: Option<UnixMillis> = None;
    let mut to: Option<UnixMillis> = None;

    for (key, value) in pairs {
        match key.as_str() {
            "device_id" => {
                let id = parse_safe_decimal(&value, 1, MAX_SAFE_INT)
                    .ok_or("`device_id` must be a positive decimal integer")?;
                device_id = Some(DeviceId(id));
            }
            "place" => {
                place = Some(parse_place(&value)?);
            }
            "from" => {
                from = Some(
                    crate::parse_time(&value)
                        .ok_or("`from` is not RFC 3339 or Unix milliseconds")?,
                );
            }
            "to" => {
                to = Some(
                    crate::parse_time(&value).ok_or("`to` is not RFC 3339 or Unix milliseconds")?,
                );
            }
            _ => return Err("unknown placements query parameter"),
        }
    }

    let target = match (device_id, place) {
        (Some(d), None) => PlacementsTarget::Device(d),
        (None, Some(p)) => PlacementsTarget::Place(p),
        (Some(_), Some(_)) => return Err("specify only one of `device_id` or `place`"),
        (None, None) => return Err("one of `device_id` or `place` is required"),
    };
    if let (Some(f), Some(t)) = (from, to)
        && f >= t
    {
        return Err("`from` must be before `to`");
    }

    Ok(ParsedPlacementsQuery { target, from, to })
}

enum ParsedPlaceTelemetry {
    Buckets {
        place: PlaceFilter,
        capabilities: Vec<CapabilityId>,
        ratios: Vec<RatioSpec>,
        window: crate::Window,
        after_device: Option<DeviceId>,
    },
    Points {
        place: PlaceFilter,
        capabilities: Vec<CapabilityId>,
        ratios: Vec<RatioSpec>,
        at: Vec<UnixMillis>,
        max_age_ms: i64,
        after_device: Option<DeviceId>,
    },
}

fn parse_place_telemetry_query(
    query: Option<&str>,
    now: UnixMillis,
) -> Result<ParsedPlaceTelemetry, &'static str> {
    let pairs = parse_query_pairs(query)?;
    let mut place: Option<PlaceFilter> = None;
    let mut capabilities: Vec<CapabilityId> = Vec::new();
    let mut ratios: Vec<RatioSpec> = Vec::new();
    let mut after_device: Option<DeviceId> = None;

    let mut from: Option<UnixMillis> = None;
    let mut to: Option<UnixMillis> = None;
    let mut buckets: Option<u32> = None;
    let mut has_bucket_key = false;

    let mut at_raw: Option<String> = None;
    let mut max_age_ms: Option<i64> = None;
    let mut has_point_key = false;

    for (key, value) in pairs {
        match key.as_str() {
            "place" => {
                place = Some(parse_place(&value)?);
            }
            "capabilities" => {
                if value.is_empty() {
                    return Err("`capabilities` must not be empty");
                }
                let mut count = 0usize;
                for part in value.split(',') {
                    count += 1;
                    if count > MAX_CAPABILITIES {
                        return Err("at most 12 capabilities may be requested");
                    }
                    let cap: CapabilityId = part.trim().parse().map_err(
                        |_| "`capabilities` holds something that is not a capability id",
                    )?;
                    if !capabilities.contains(&cap) {
                        capabilities.push(cap);
                    }
                }
            }
            "ratios" => {
                if value.is_empty() {
                    return Err("`ratios` must not be empty");
                }
                let mut count = 0usize;
                for part in value.split(',') {
                    count += 1;
                    if count > MAX_RATIOS {
                        return Err("at most 4 ratios may be requested");
                    }
                    let Some((num_raw, den_raw)) = part.trim().split_once(':') else {
                        return Err("each ratio must be `<numerator>:<denominator>`");
                    };
                    if den_raw.contains(':') {
                        return Err("each ratio must be `<numerator>:<denominator>`");
                    }
                    let numerator: CapabilityId = num_raw
                        .trim()
                        .parse()
                        .map_err(|_| "`ratios` holds an invalid numerator capability id")?;
                    let denominator: CapabilityId = den_raw
                        .trim()
                        .parse()
                        .map_err(|_| "`ratios` holds an invalid denominator capability id")?;
                    let spec = RatioSpec {
                        numerator,
                        denominator,
                    };
                    if !ratios.contains(&spec) {
                        ratios.push(spec);
                    }
                }
            }
            "after_device" => {
                let id = parse_safe_decimal(&value, 1, MAX_SAFE_INT)
                    .ok_or("`after_device` must be a positive decimal integer")?;
                after_device = Some(DeviceId(id));
            }
            "from" => {
                has_bucket_key = true;
                from = Some(
                    crate::parse_time(&value)
                        .ok_or("`from` is not RFC 3339 or Unix milliseconds")?,
                );
            }
            "to" => {
                has_bucket_key = true;
                to = Some(
                    crate::parse_time(&value).ok_or("`to` is not RFC 3339 or Unix milliseconds")?,
                );
            }
            "buckets" => {
                has_bucket_key = true;
                let parsed = parse_safe_decimal(&value, 0, i64::from(u32::MAX))
                    .ok_or("`buckets` must be a non-negative integer")?;
                buckets = Some(u32::try_from(parsed).unwrap());
            }
            "at" => {
                has_point_key = true;
                at_raw = Some(value);
            }
            "max_age_ms" => {
                has_point_key = true;
                let parsed = parse_safe_decimal(&value, 1, MAX_MAX_AGE_MS)
                    .ok_or("`max_age_ms` must be between 1 and 86400000")?;
                max_age_ms = Some(parsed);
            }
            _ => return Err("unknown telemetry query parameter"),
        }
    }

    let place = place.ok_or("`place` is required")?;
    if capabilities.is_empty() && ratios.is_empty() {
        return Err("at least one of `capabilities` or `ratios` is required");
    }
    if has_bucket_key && has_point_key {
        return Err(
            "bucket keys (`from`, `to`, `buckets`) cannot be mixed with point keys (`at`, `max_age_ms`)",
        );
    }

    if has_point_key {
        let Some(at_str) = at_raw else {
            return Err("`at` is required when `max_age_ms` is specified");
        };
        if at_str.is_empty() {
            return Err("`at` must contain 1–32 timestamps");
        }
        let mut at = Vec::new();
        for part in at_str.split(',') {
            if at.len() >= MAX_MOMENTS {
                return Err("at most 32 `at` instants may be requested");
            }
            let ts = crate::parse_time(part.trim())
                .ok_or("`at` holds a value that is not RFC 3339 or Unix milliseconds")?;
            if ts > now {
                return Err("`at` may not be in the future");
            }
            if let Some(&prev) = at.last()
                && ts <= prev
            {
                return Err("`at` instants must be strictly ascending");
            }
            at.push(ts);
        }
        Ok(ParsedPlaceTelemetry::Points {
            place,
            capabilities,
            ratios,
            at,
            max_age_ms: max_age_ms.unwrap_or(DEFAULT_MAX_AGE_MS),
            after_device,
        })
    } else {
        let window = crate::Window::plan(from, to, buckets, now)?;
        Ok(ParsedPlaceTelemetry::Buckets {
            place,
            capabilities,
            ratios,
            window,
            after_device,
        })
    }
}

fn parse_measurements_query(
    query: Option<&str>,
    now: UnixMillis,
) -> Result<(UnixMillis, UnixMillis), &'static str> {
    let pairs = parse_query_pairs(query)?;
    let mut from: Option<UnixMillis> = None;
    let mut to: Option<UnixMillis> = None;
    for (key, value) in pairs {
        match key.as_str() {
            "from" => {
                from = Some(
                    crate::parse_time(&value)
                        .ok_or("`from` is not RFC 3339 or Unix milliseconds")?,
                );
            }
            "to" => {
                to = Some(
                    crate::parse_time(&value).ok_or("`to` is not RFC 3339 or Unix milliseconds")?,
                );
            }
            _ => return Err("unknown measurements query parameter"),
        }
    }
    let to = to.unwrap_or(now);
    let from = from.unwrap_or(to.saturating_sub(MEASUREMENTS_DEFAULT_SPAN_MS));
    if from >= to {
        return Err("`from` must be before `to`");
    }
    if to.saturating_sub(from) > crate::MAX_SPAN_MS {
        return Err("the range is longer than 31 days");
    }
    Ok((from, to))
}

// ---- Strict JSON deserializers for POST /api/v1/locations ------------------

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

struct RawPlaceEntry(PlaceEntry);

impl<'de> Deserialize<'de> for RawPlaceEntry {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct EntryVisitor;
        impl<'de> Visitor<'de> for EntryVisitor {
            type Value = RawPlaceEntry;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a placement entry object")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut device_id: Option<i64> = None;
                let mut site_id: Option<Option<i64>> = None;
                let mut room_id: Option<Option<i64>> = None;

                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "device_id" => {
                            if device_id.is_some() {
                                return Err(de::Error::custom("duplicate key `device_id`"));
                            }
                            device_id = Some(map.next_value::<SafeInt<1>>()?.0);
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
                        other => {
                            return Err(de::Error::custom(format!("unknown key `{other}`")));
                        }
                    }
                }

                let device_id = DeviceId(
                    device_id.ok_or_else(|| de::Error::custom("missing key `device_id`"))?,
                );
                let site_id = site_id
                    .ok_or_else(|| de::Error::custom("missing key `site_id`"))?
                    .map(SiteId);
                let room_id = room_id
                    .ok_or_else(|| de::Error::custom("missing key `room_id`"))?
                    .map(RoomId);

                Ok(RawPlaceEntry(PlaceEntry {
                    device_id,
                    site_id,
                    room_id,
                }))
            }
        }
        deserializer.deserialize_map(EntryVisitor)
    }
}

struct RawPlaceEntries(Vec<PlaceEntry>);

impl<'de> Deserialize<'de> for RawPlaceEntries {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct SeqVisitor;
        impl<'de> Visitor<'de> for SeqVisitor {
            type Value = RawPlaceEntries;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("an array of 1–64 placement objects")
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let mut entries = Vec::new();
                while let Some(RawPlaceEntry(entry)) = seq.next_element::<RawPlaceEntry>()? {
                    if entries.len() >= MAX_PLACE_MANY {
                        return Err(de::Error::custom(
                            "`placements` must contain at most 64 entries",
                        ));
                    }
                    entries.push(entry);
                }
                if entries.is_empty() {
                    return Err(de::Error::custom(
                        "`placements` must contain between 1 and 64 entries",
                    ));
                }
                let mut seen = BTreeSet::new();
                for e in &entries {
                    if !seen.insert(e.device_id) {
                        return Err(de::Error::custom("duplicate `device_id` in `placements`"));
                    }
                }
                Ok(RawPlaceEntries(entries))
            }
        }
        deserializer.deserialize_seq(SeqVisitor)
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
                let mut placements: Option<Vec<PlaceEntry>> = None;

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
                        "placements" => {
                            if placements.is_some() {
                                return Err(de::Error::custom("duplicate key `placements`"));
                            }
                            placements = Some(map.next_value::<RawPlaceEntries>()?.0);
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
                        forbid(placements.is_some(), "placements")?;
                        let name = name.ok_or_else(|| de::Error::custom("missing key `name`"))?;
                        LocationChange::CreateSite { name }
                    }
                    "rename_site" => {
                        forbid(room_id.is_some(), "room_id")?;
                        forbid(device_id.is_some(), "device_id")?;
                        forbid(placements.is_some(), "placements")?;
                        let sid = SiteId(require_id(site_id, "site_id")?);
                        let name = name.ok_or_else(|| de::Error::custom("missing key `name`"))?;
                        LocationChange::RenameSite { site_id: sid, name }
                    }
                    "delete_site" => {
                        forbid(name.is_some(), "name")?;
                        forbid(room_id.is_some(), "room_id")?;
                        forbid(device_id.is_some(), "device_id")?;
                        forbid(placements.is_some(), "placements")?;
                        let sid = SiteId(require_id(site_id, "site_id")?);
                        LocationChange::DeleteSite { site_id: sid }
                    }
                    "create_room" => {
                        forbid(room_id.is_some(), "room_id")?;
                        forbid(device_id.is_some(), "device_id")?;
                        forbid(placements.is_some(), "placements")?;
                        let sid = SiteId(require_id(site_id, "site_id")?);
                        let name = name.ok_or_else(|| de::Error::custom("missing key `name`"))?;
                        LocationChange::CreateRoom { site_id: sid, name }
                    }
                    "rename_room" => {
                        forbid(site_id.is_some(), "site_id")?;
                        forbid(device_id.is_some(), "device_id")?;
                        forbid(placements.is_some(), "placements")?;
                        let rid = RoomId(require_id(room_id, "room_id")?);
                        let name = name.ok_or_else(|| de::Error::custom("missing key `name`"))?;
                        LocationChange::RenameRoom { room_id: rid, name }
                    }
                    "delete_room" => {
                        forbid(name.is_some(), "name")?;
                        forbid(site_id.is_some(), "site_id")?;
                        forbid(device_id.is_some(), "device_id")?;
                        forbid(placements.is_some(), "placements")?;
                        let rid = RoomId(require_id(room_id, "room_id")?);
                        LocationChange::DeleteRoom { room_id: rid }
                    }
                    "place" => {
                        forbid(name.is_some(), "name")?;
                        forbid(placements.is_some(), "placements")?;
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
                    "place_many" => {
                        forbid(name.is_some(), "name")?;
                        forbid(site_id.is_some(), "site_id")?;
                        forbid(room_id.is_some(), "room_id")?;
                        forbid(device_id.is_some(), "device_id")?;
                        let placements = placements
                            .ok_or_else(|| de::Error::custom("missing key `placements`"))?;
                        LocationChange::PlaceMany { placements }
                    }
                    _ => return Err(de::Error::custom(format!("unknown op `{op}`"))),
                };

                Ok(RawChangeRequest { revision, change })
            }
        }
        deserializer.deserialize_map(ReqVisitor)
    }
}

type AllowedCapsMap = BTreeMap<DeviceId, BTreeSet<(u16, String)>>;

/// Collect visible active device IDs and readable `(endpoint, capability_id)` pairs from `Core`.
fn collect_visible_and_readable(
    core: &Core,
    principal: &Principal,
    ts: UnixMillis,
) -> (BTreeSet<DeviceId>, AllowedCapsMap) {
    let mut visible = BTreeSet::new();
    let mut allowed = BTreeMap::new();
    for dev in core.visible_devices(principal, ts) {
        visible.insert(dev.id);
        let mut caps = BTreeSet::new();
        for ep in &dev.endpoints {
            for cap in &ep.capabilities {
                if !cap.schema.access.readable {
                    continue;
                }
                let target = CapabilityRef {
                    device: dev.id,
                    endpoint: ep.number,
                    capability: cap.schema.id.clone(),
                };
                if core.read(principal, &target, ts).is_ok() {
                    caps.insert((ep.number, cap.schema.id.to_string()));
                }
            }
        }
        allowed.insert(dev.id, caps);
    }
    (visible, allowed)
}

fn span_to_json(span: &PlacementSpan, include_revisions: bool) -> Json_ {
    let mut obj = serde_json::Map::new();
    obj.insert("device_id".into(), json!(span.device_id.0));
    obj.insert("retired".into(), json!(span.retired));
    obj.insert("kind".into(), json!(span.kind));
    obj.insert("site_id".into(), json!(span.site_id.map(|s| s.0)));
    obj.insert("room_id".into(), json!(span.room_id.map(|r| r.0)));
    obj.insert("from".into(), json!(span.from));
    obj.insert("to".into(), json!(span.to));
    obj.insert("since_at_least".into(), json!(span.since_at_least));
    if include_revisions && span.kind == PlacementSpanKind::Placed {
        if let Some(fr) = span.from_revision {
            obj.insert("from_revision".into(), json!(fr));
        }
        if let Some(tr) = span.to_revision {
            obj.insert("to_revision".into(), json!(tr));
        }
    }
    Json_::Object(obj)
}

// ---- Handlers --------------------------------------------------------------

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

    // C4: bulk placement (`place_many`).
    if let LocationChange::PlaceMany { placements } = req.change {
        let all_visible = {
            let Ok(core) = app.core.lock() else {
                return loc_error(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "unavailable",
                    "the core is unavailable",
                );
            };
            let visible: BTreeSet<DeviceId> = core
                .visible_devices(&principal, now())
                .into_iter()
                .map(|d| d.id)
                .collect();
            placements.iter().all(|e| visible.contains(&e.device_id))
        };
        if !all_visible {
            return loc_error(StatusCode::NOT_FOUND, "not_found", "device not found");
        }
        return match tokio::time::timeout(
            LOCATIONS_TIMEOUT,
            service.place_many(principal, req.revision, placements),
        )
        .await
        {
            Ok(Ok(outcome)) => {
                let moved: Vec<Json_> = outcome
                    .moved
                    .into_iter()
                    .map(|m| {
                        json!({
                            "device_id": m.device_id.0,
                            "from": {
                                "site_id": m.from.site_id().map(|s| s.0),
                                "room_id": m.from.room_id().map(|r| r.0),
                            },
                        })
                    })
                    .collect();
                let unchanged: Vec<i64> = outcome.unchanged.into_iter().map(|d| d.0).collect();
                json_no_store(
                    StatusCode::OK,
                    json!({
                        "revision": outcome.revision,
                        "changed": outcome.changed,
                        "id": outcome.id,
                        "moved": moved,
                        "unchanged": unchanged,
                    }),
                )
            }
            Ok(Err(err)) => map_service_error(err),
            Err(_) => loc_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "unavailable",
                "locations storage is unavailable",
            ),
        };
    }

    // For single placement, require a currently visible device before touching storage.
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

/// Returns true if `after` lost any readable `(device, endpoint, capability)` that was in `before`.
fn allowed_caps_shrank(
    before: &BTreeMap<DeviceId, BTreeSet<(u16, String)>>,
    after: &BTreeMap<DeviceId, BTreeSet<(u16, String)>>,
) -> bool {
    before.iter().any(|(dev, caps_before)| {
        let Some(caps_after) = after.get(dev) else {
            return !caps_before.is_empty();
        };
        !caps_before.is_subset(caps_after)
    })
}

/// `GET /api/v1/locations/placements` (C1)
pub(crate) async fn get_placements(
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
    let ts_req = now();
    let (mut access_before, mut visible_before) = {
        let Ok(core) = app.core.lock() else {
            return loc_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "unavailable",
                "the core is unavailable",
            );
        };
        let Some(access) = location_access(&core, &principal, ts_req) else {
            return loc_error(
                StatusCode::FORBIDDEN,
                "forbidden",
                "global user access required",
            );
        };
        let visible: BTreeSet<DeviceId> = core
            .visible_devices(&principal, ts_req)
            .into_iter()
            .map(|d| d.id)
            .collect();
        (access, visible)
    };
    let Some(service) = app.locations.as_ref() else {
        return loc_error(
            StatusCode::NOT_FOUND,
            "disabled",
            "locations are not configured on this gateway",
        );
    };
    let parsed = match parse_placements_query(uri.query()) {
        Ok(q) => q,
        Err(msg) => return loc_error(StatusCode::BAD_REQUEST, "bad_request", msg),
    };

    // Bounded retry (at most 2 attempts) within one shared timeout budget: if role or
    // visible device set shrinks while the store read is in flight, discard the stale
    // projection and recompute under the narrowed projection so hidden places return 404
    // and hidden visits redact to unknown.
    let deadline = tokio::time::Instant::now() + LOCATIONS_TIMEOUT;
    for attempt in 0..2 {
        if let PlacementsTarget::Device(did) = parsed.target
            && access_before == LocationAccess::Reader
            && !visible_before.contains(&did)
        {
            return loc_error(StatusCode::NOT_FOUND, "not_found", "device not found");
        }

        let caller = match access_before {
            LocationAccess::Admin => PlacementCaller::Admin {
                visible_active_devices: visible_before.clone(),
            },
            LocationAccess::Reader => PlacementCaller::Reader {
                visible_active_devices: visible_before.clone(),
            },
        };
        let query = PlacementsQuery {
            target: parsed.target.clone(),
            from: parsed.from,
            to: parsed.to,
            now: ts_req,
            caller,
        };

        let result = match tokio::time::timeout_at(deadline, service.placements(query)).await
        {
            Ok(Ok(res)) => res,
            Ok(Err(err)) => return map_service_error(err),
            Err(_) => {
                return loc_error(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "unavailable",
                    "locations storage is unavailable",
                );
            }
        };

        // Recheck access and visible_devices after the read.
        let (access_after, visible_after) = {
            let Ok(core) = app.core.lock() else {
                return loc_error(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "unavailable",
                    "the core is unavailable",
                );
            };
            let ts_after = now();
            let Some(access) = location_access(&core, &principal, ts_after) else {
                return loc_error(
                    StatusCode::FORBIDDEN,
                    "forbidden",
                    "global user access required",
                );
            };
            let visible: BTreeSet<DeviceId> = core
                .visible_devices(&principal, ts_after)
                .into_iter()
                .map(|d| d.id)
                .collect();
            (access, visible)
        };

        let role_shrank =
            access_before == LocationAccess::Admin && access_after != LocationAccess::Admin;
        let vis_shrank = !visible_before.is_subset(&visible_after);
        if role_shrank || vis_shrank {
            if attempt == 0 {
                access_before = access_after;
                visible_before = visible_after;
                continue;
            }
            return loc_error(
                StatusCode::FORBIDDEN,
                "forbidden",
                "global user access required",
            );
        }

        let is_admin = access_after == LocationAccess::Admin;
        if let PlacementsTarget::Device(did) = parsed.target
            && !is_admin
            && !visible_after.contains(&did)
        {
            return loc_error(StatusCode::NOT_FOUND, "not_found", "device not found");
        }

        let spans: Vec<Json_> = result
            .spans
            .iter()
            .filter(|s| {
                if s.retired {
                    is_admin
                } else {
                    visible_after.contains(&s.device_id)
                }
            })
            .map(|s| span_to_json(s, is_admin))
            .collect();
        let place = if is_admin { result.place } else { None };

        return json_no_store(
            StatusCode::OK,
            json!({
                "known_since": result.known_since,
                "from": result.from,
                "to": result.to,
                "spans": spans,
                "place": place,
                "truncated": result.truncated,
            }),
        );
    }

    loc_error(
        StatusCode::FORBIDDEN,
        "forbidden",
        "global user access required",
    )
}

/// `GET /api/v1/locations/telemetry` (C2: bucket mode and point mode)
pub(crate) async fn get_place_telemetry(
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
    let ts_req = now();
    let (mut access_before, mut visible_before, mut allowed_before) = {
        let Ok(core) = app.core.lock() else {
            return loc_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "unavailable",
                "the core is unavailable",
            );
        };
        let Some(access) = location_access(&core, &principal, ts_req) else {
            return loc_error(
                StatusCode::FORBIDDEN,
                "forbidden",
                "global user access required",
            );
        };
        let (vis, caps) = collect_visible_and_readable(&core, &principal, ts_req);
        (access, vis, caps)
    };
    let Some(service) = app.locations.as_ref() else {
        return loc_error(
            StatusCode::NOT_FOUND,
            "disabled",
            "locations are not configured on this gateway",
        );
    };

    let parsed = match parse_place_telemetry_query(uri.query(), ts_req) {
        Ok(p) => p,
        Err(msg) => return loc_error(StatusCode::BAD_REQUEST, "bad_request", msg),
    };

    // Bounded retry (at most 2 attempts) within one shared timeout budget: if role,
    // visible devices, or readable capabilities shrink while the store read is in flight,
    // discard and recompute under the narrowed projection so hidden places return 404,
    // hidden spans redact to unknown, cursors stay accurate, and endpoint-less placeholders
    // never leak for revoked capabilities.
    let deadline = tokio::time::Instant::now() + LOCATIONS_TIMEOUT;
    for attempt in 0..2 {
        let caller = match access_before {
            LocationAccess::Admin => PlacementCaller::Admin {
                visible_active_devices: visible_before.clone(),
            },
            LocationAccess::Reader => PlacementCaller::Reader {
                visible_active_devices: visible_before.clone(),
            },
        };

        match &parsed {
            ParsedPlaceTelemetry::Buckets {
                place,
                capabilities,
                ratios,
                window,
                after_device,
            } => {
                let query = PlaceBucketsQuery {
                    place: *place,
                    capabilities: capabilities.clone(),
                    ratios: ratios.clone(),
                    from: window.from,
                    to: window.to,
                    buckets: window.buckets,
                    after_device: *after_device,
                    caller,
                    allowed_active_caps: allowed_before.clone(),
                };
                let result =
                    match tokio::time::timeout_at(deadline, service.place_buckets(query)).await
                    {
                        Ok(Ok(res)) => res,
                        Ok(Err(err)) => return map_service_error(err),
                        Err(_) => {
                            return loc_error(
                                StatusCode::SERVICE_UNAVAILABLE,
                                "unavailable",
                                "locations storage is unavailable",
                            );
                        }
                    };

                // Recheck access, visible devices, and readable capabilities after the read.
                let (access_after, visible_after, allowed_after) = {
                    let Ok(core) = app.core.lock() else {
                        return loc_error(
                            StatusCode::SERVICE_UNAVAILABLE,
                            "unavailable",
                            "the core is unavailable",
                        );
                    };
                    let ts_after = now();
                    let Some(access) = location_access(&core, &principal, ts_after) else {
                        return loc_error(
                            StatusCode::FORBIDDEN,
                            "forbidden",
                            "global user access required",
                        );
                    };
                    let (vis, caps) = collect_visible_and_readable(&core, &principal, ts_after);
                    (access, vis, caps)
                };
                let role_shrank =
                    access_before == LocationAccess::Admin && access_after != LocationAccess::Admin;
                let vis_shrank = !visible_before.is_subset(&visible_after);
                let caps_shrank = allowed_caps_shrank(&allowed_before, &allowed_after);
                if role_shrank || vis_shrank || caps_shrank {
                    if attempt == 0 {
                        access_before = access_after;
                        visible_before = visible_after;
                        allowed_before = allowed_after;
                        continue;
                    }
                    return loc_error(
                        StatusCode::FORBIDDEN,
                        "forbidden",
                        "global user access required",
                    );
                }
                let is_admin = access_after == LocationAccess::Admin;

                let devices: Vec<Json_> = result
                    .devices
                    .into_iter()
                    .filter(|d| {
                        if d.retired {
                            is_admin
                        } else {
                            visible_after.contains(&d.device)
                        }
                    })
                    .map(|d| {
                        let dev_allowed = allowed_after.get(&d.device);
                        let series: Vec<Json_> = d
                            .series
                            .into_iter()
                            .filter(|s| {
                                if d.retired {
                                    return true;
                                }
                                let Some(caps) = dev_allowed else {
                                    return false;
                                };
                                match s.kind {
                                    TelemetrySeriesKind::Capability => {
                                        caps.contains(&(s.endpoint, s.capability.clone()))
                                    }
                                    TelemetrySeriesKind::Ratio => {
                                        s.capability.split_once(':').is_some_and(|(n, dn)| {
                                            caps.contains(&(s.endpoint, n.to_owned()))
                                                && caps.contains(&(s.endpoint, dn.to_owned()))
                                        })
                                    }
                                }
                            })
                            .map(|s| {
                                let points: Vec<Json_> = s
                                    .points
                                    .iter()
                                    .map(|p| json!([p.index, p.avg, p.min, p.max, p.n]))
                                    .collect();
                                let peak_at: Vec<UnixMillis> =
                                    s.points.iter().map(|p| p.peak_at).collect();
                                json!({
                                    "kind": s.kind,
                                    "endpoint": s.endpoint,
                                    "capability": s.capability,
                                    "unit": s.unit,
                                    "samples": s.samples,
                                    "last_at": s.last_at,
                                    "points": points,
                                    "peak_at": peak_at,
                                })
                            })
                            .collect();
                        json!({
                            "device": d.device.0,
                            "current": d.current,
                            "retired": d.retired,
                            "visits": d.visits,
                            "unknown": d.unknown,
                            "series": series,
                        })
                    })
                    .collect();

                return json_no_store(
                    StatusCode::OK,
                    json!({
                        "mode": "buckets",
                        "format": "compact-v1",
                        "place": result.place,
                        "from": result.from,
                        "to": result.to,
                        "bucket_ms": result.bucket_ms,
                        "devices": devices,
                        "next_after_device": result.next_after_device.map(|d| d.0),
                    }),
                );
            }
            ParsedPlaceTelemetry::Points {
                place,
                capabilities,
                ratios,
                at,
                max_age_ms,
                after_device,
            } => {
                let query = PlacePointsQuery {
                    place: *place,
                    capabilities: capabilities.clone(),
                    ratios: ratios.clone(),
                    at: at.clone(),
                    max_age_ms: *max_age_ms,
                    after_device: *after_device,
                    caller,
                    allowed_active_caps: allowed_before.clone(),
                };
                let result = match tokio::time::timeout_at(
                    deadline,
                    service.place_points(query),
                )
                .await
                {
                    Ok(Ok(res)) => res,
                    Ok(Err(err)) => return map_service_error(err),
                    Err(_) => {
                        return loc_error(
                            StatusCode::SERVICE_UNAVAILABLE,
                            "unavailable",
                            "locations storage is unavailable",
                        );
                    }
                };

                // Recheck access, visible devices, and readable capabilities after the read.
                let (access_after, visible_after, allowed_after) = {
                    let Ok(core) = app.core.lock() else {
                        return loc_error(
                            StatusCode::SERVICE_UNAVAILABLE,
                            "unavailable",
                            "the core is unavailable",
                        );
                    };
                    let ts_after = now();
                    let Some(access) = location_access(&core, &principal, ts_after) else {
                        return loc_error(
                            StatusCode::FORBIDDEN,
                            "forbidden",
                            "global user access required",
                        );
                    };
                    let (vis, caps) = collect_visible_and_readable(&core, &principal, ts_after);
                    (access, vis, caps)
                };
                let role_shrank =
                    access_before == LocationAccess::Admin && access_after != LocationAccess::Admin;
                let vis_shrank = !visible_before.is_subset(&visible_after);
                let caps_shrank = allowed_caps_shrank(&allowed_before, &allowed_after);
                if role_shrank || vis_shrank || caps_shrank {
                    if attempt == 0 {
                        access_before = access_after;
                        visible_before = visible_after;
                        allowed_before = allowed_after;
                        continue;
                    }
                    return loc_error(
                        StatusCode::FORBIDDEN,
                        "forbidden",
                        "global user access required",
                    );
                }
                let is_admin = access_after == LocationAccess::Admin;

                let moments: Vec<Json_> = result
                    .moments
                    .into_iter()
                    .map(|m| {
                        let devices: Vec<Json_> = m
                            .devices
                            .into_iter()
                            .filter(|d| {
                                if d.retired {
                                    is_admin
                                } else {
                                    visible_after.contains(&d.device)
                                }
                            })
                            .map(|d| {
                                let dev_allowed = allowed_after.get(&d.device);
                                let readings: Vec<PointReading> = d
                                    .readings
                                    .into_iter()
                                    .filter(|r| {
                                        if d.retired {
                                            return true;
                                        }
                                        let Some(ep) = r.endpoint else {
                                            return true;
                                        };
                                        let Some(caps) = dev_allowed else {
                                            return false;
                                        };
                                        match r.kind {
                                            TelemetrySeriesKind::Capability => {
                                                caps.contains(&(ep, r.capability.clone()))
                                            }
                                            TelemetrySeriesKind::Ratio => r
                                                .capability
                                                .split_once(':')
                                                .is_some_and(|(n, dn)| {
                                                    caps.contains(&(ep, n.to_owned()))
                                                        && caps.contains(&(ep, dn.to_owned()))
                                                }),
                                        }
                                    })
                                    .collect();
                                json!({
                                    "device": d.device.0,
                                    "retired": d.retired,
                                    "inside": d.inside,
                                    "visit": d.visit,
                                    "readings": readings,
                                })
                            })
                            .collect();
                        json!({
                            "at": m.at,
                            "devices": devices,
                        })
                    })
                    .collect();

                return json_no_store(
                    StatusCode::OK,
                    json!({
                        "mode": "points",
                        "place": result.place,
                        "max_age_ms": result.max_age_ms,
                        "moments": moments,
                        "next_after_device": result.next_after_device.map(|d| d.0),
                    }),
                );
            }
        }
    }

    loc_error(
        StatusCode::FORBIDDEN,
        "forbidden",
        "global user access required",
    )
}

/// `GET /api/v1/devices/{id}/measurements` (C3)
pub(crate) async fn get_device_measurements(
    State(app): State<App>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    uri: Uri,
) -> Response {
    let Some(principal) = authenticate_principal(&app, &headers) else {
        return loc_error(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "a bearer token is required",
        );
    };
    let ts_before = now();
    let (from, to) = match parse_measurements_query(uri.query(), ts_before) {
        Ok(w) => w,
        Err(msg) => return loc_error(StatusCode::BAD_REQUEST, "bad_request", msg),
    };

    struct CapDesc {
        endpoint: u16,
        series: SeriesId,
        capability: String,
        label: Option<String>,
        unit: Option<String>,
        value_type: penatia_core::model::ValueType,
        fidelity: Fidelity,
        reported_at: Option<UnixMillis>,
    }

    let caps: Vec<CapDesc> = {
        let Ok(core) = app.core.lock() else {
            return loc_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "unavailable",
                "the core is unavailable",
            );
        };
        let Some(device) = core
            .visible_devices(&principal, ts_before)
            .into_iter()
            .find(|d| d.id == DeviceId(id))
        else {
            return loc_error(StatusCode::NOT_FOUND, "not_found", "no such device");
        };
        let cat_entries = app.catalog.get(&device.plugin).or_else(|| {
            device
                .plugin
                .split_once('@')
                .and_then(|(base, _)| app.catalog.get(base))
        });

        let mut list = Vec::new();
        for ep in &device.endpoints {
            for cap in &ep.capabilities {
                if !cap.schema.access.readable {
                    continue;
                }
                let target = CapabilityRef {
                    device: device.id,
                    endpoint: ep.number,
                    capability: cap.schema.id.clone(),
                };
                let Ok(state) = core.read(&principal, &target, ts_before) else {
                    continue;
                };
                let cap_str = cap.schema.id.to_string();
                let label = cat_entries
                    .and_then(|entries| entries.get(&cap_str))
                    .map(|info| info.label.clone());
                list.push(CapDesc {
                    endpoint: ep.number,
                    series: cap.series,
                    capability: cap_str,
                    label,
                    unit: cap.schema.unit.clone(),
                    value_type: cap.schema.value_type,
                    fidelity: cap.schema.fidelity,
                    reported_at: state.reported.as_ref().map(|r| r.at),
                });
            }
        }
        list
    };

    let reported_series: Vec<SeriesId> = caps
        .iter()
        .filter(|c| c.fidelity == Fidelity::Reported)
        .map(|c| c.series)
        .collect();

    let stats_map: BTreeMap<SeriesId, MeasurementStats> = if reported_series.is_empty() {
        BTreeMap::new()
    } else {
        let Some(service) = app.locations.as_ref() else {
            return loc_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "unavailable",
                "locations storage is unavailable",
            );
        };
        match tokio::time::timeout(
            LOCATIONS_TIMEOUT,
            service.device_measurements(DeviceId(id), reported_series.clone(), from, to),
        )
        .await
        {
            Ok(Ok(stats)) => {
                let map: BTreeMap<SeriesId, MeasurementStats> =
                    stats.into_iter().map(|s| (s.series, s)).collect();
                if reported_series.iter().any(|s| !map.contains_key(s)) {
                    return loc_error(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "unavailable",
                        "locations storage is unavailable",
                    );
                }
                map
            }
            Ok(Err(err)) => return map_service_error(err),
            Err(_) => {
                return loc_error(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "unavailable",
                    "locations storage is unavailable",
                );
            }
        }
    };

    // Recheck device visibility and readable capabilities after the read.
    let allowed_after: BTreeSet<(u16, String)> = {
        let Ok(core) = app.core.lock() else {
            return loc_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "unavailable",
                "the core is unavailable",
            );
        };
        let ts_after = now();
        let Some(device) = core
            .visible_devices(&principal, ts_after)
            .into_iter()
            .find(|d| d.id == DeviceId(id))
        else {
            return loc_error(StatusCode::NOT_FOUND, "not_found", "no such device");
        };
        let mut set = BTreeSet::new();
        for ep in &device.endpoints {
            for cap in &ep.capabilities {
                if !cap.schema.access.readable {
                    continue;
                }
                let target = CapabilityRef {
                    device: device.id,
                    endpoint: ep.number,
                    capability: cap.schema.id.clone(),
                };
                if core.read(&principal, &target, ts_after).is_ok() {
                    set.insert((ep.number, cap.schema.id.to_string()));
                }
            }
        }
        set
    };

    let measurements: Vec<Json_> = caps
        .into_iter()
        .filter(|c| allowed_after.contains(&(c.endpoint, c.capability.clone())))
        .map(|c| {
            let (first_at, last_at, samples) = if c.fidelity == Fidelity::Reported {
                stats_map
                    .get(&c.series)
                    .map_or((None, None, 0), |s| (s.first_at, s.last_at, s.samples))
            } else {
                (None, None, 0)
            };
            json!({
                "endpoint": c.endpoint,
                "capability": c.capability,
                "label": c.label,
                "unit": c.unit,
                "type": c.value_type,
                "fidelity": c.fidelity,
                "reported_at": c.reported_at,
                "first_at": first_at,
                "last_at": last_at,
                "samples": samples,
            })
        })
        .collect();

    json_no_store(
        StatusCode::OK,
        json!({
            "device": id,
            "from": from,
            "to": to,
            "measurements": measurements,
        }),
    )
}

/// `GET /api/v1/locations/audit` (C5)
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
    let parsed = match parse_audit_query(uri.query()) {
        Ok(q) => q,
        Err(msg) => return loc_error(StatusCode::BAD_REQUEST, "bad_request", msg),
    };

    let (events, next_before) = if parsed.has_extended_key {
        match tokio::time::timeout(LOCATIONS_TIMEOUT, service.audit_filtered(parsed.query)).await {
            Ok(Ok(page)) => (page.events, page.next_before),
            Ok(Err(err)) => return map_service_error(err),
            Err(_) => {
                return loc_error(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "unavailable",
                    "locations storage is unavailable",
                );
            }
        }
    } else {
        match tokio::time::timeout(LOCATIONS_TIMEOUT, service.audit(parsed.query.limit)).await {
            Ok(Ok(events)) => (events, None),
            Ok(Err(err)) => return map_service_error(err),
            Err(_) => {
                return loc_error(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "unavailable",
                    "locations storage is unavailable",
                );
            }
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

    if parsed.has_extended_key {
        json_no_store(
            StatusCode::OK,
            json!({
                "events": events,
                "next_before": next_before,
            }),
        )
    } else {
        json_no_store(StatusCode::OK, json!({ "events": events }))
    }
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

    #[test]
    fn parse_audit_query_preserves_legacy_behavior_and_accepts_filters() {
        let q = parse_audit_query(None).unwrap();
        assert_eq!(q.query.limit, 50);
        assert!(!q.has_extended_key);

        let q = parse_audit_query(Some("limit=5")).unwrap();
        assert_eq!(q.query.limit, 5);
        assert!(!q.has_extended_key);

        assert!(parse_audit_query(Some("")).is_err());
        assert!(parse_audit_query(Some("limit=0")).is_err());
        assert!(parse_audit_query(Some("limit=101")).is_err());
        assert!(parse_audit_query(Some("foo=1")).is_err());

        let q = parse_audit_query(Some("place=1%2F2&after=0&limit=20")).unwrap();
        assert!(q.has_extended_key);
        assert_eq!(q.query.place, Some(PlaceFilter::Room(SiteId(1), RoomId(2))));
        assert_eq!(q.query.after, Some(0));
        assert_eq!(q.query.limit, 20);

        let q = parse_audit_query(Some("place=unassigned&before=10")).unwrap();
        assert!(q.has_extended_key);
        assert_eq!(q.query.place, Some(PlaceFilter::Unassigned));
        assert_eq!(q.query.before, Some(10));
    }

    #[test]
    fn parse_place_telemetry_rejects_mixed_modes_and_non_ascending_at() {
        let now = 1_798_420_320_000;
        assert!(
            parse_place_telemetry_query(
                Some("place=1&capabilities=x.host.cpu-percent&from=1798416720000&at=1798420320000"),
                now,
            )
            .is_err()
        );
        assert!(
            parse_place_telemetry_query(
                Some("place=1&capabilities=x.host.cpu-percent&at=1798420320000,1798420320000"),
                now,
            )
            .is_err()
        );
        assert!(
            parse_place_telemetry_query(
                Some("place=1&capabilities=x.host.cpu-percent&at=1798420320001"),
                now,
            )
            .is_err()
        );
        let ok = parse_place_telemetry_query(
            Some("place=1%2F2&ratios=x.host.disk-used%3Ax.host.disk-total&at=1798416720000,1798420320000"),
            now,
        )
        .unwrap();
        assert!(matches!(ok, ParsedPlaceTelemetry::Points { .. }));
    }
}
